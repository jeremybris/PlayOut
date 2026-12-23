// Port of src/main/scrapers/local-art/esde-media.test.ts.
use std::path::Path;

use playout_shared::types::{ArtKind, SourceId};

use super::esde_media::{
    create_esde_media_source, parse_gamelist_media, rom_key, EsdeMediaOptions, EsdeMediaSource,
};
use super::test_support::{assert_path, assert_size, game, settings, temp_dir, write_tree};
use crate::logger::Logger;
use crate::scrapers::test_helpers::{jpeg_bytes, png_bytes};
use crate::scrapers::types::{ArtIds, ArtSourceId, LocalArtSource};

const GAMELIST: &str = r#"<?xml version="1.0"?>
<gameList>
  <game>
    <path>./Chrono Trigger (USA).sfc</path>
    <name>Chrono Trigger</name>
    <image>./media/chrono-image.png</image>
    <thumbnail>./media/chrono-thumb.jpg</thumbnail>
    <marquee>./media/chrono-marquee.png</marquee>
  </game>
  <game><path>./NoMedia.sfc</path><name>No media</name></game>
</gameList>"#;

fn fixture(home: &Path) {
    let snes = "downloaded_media/snes";
    let media = "gamelists/snes/media";
    write_tree(
        home,
        [
            (
                format!("{snes}/covers/Chrono Trigger (USA).png"),
                png_bytes(600, 900, Some(false)),
            ),
            (
                format!("{snes}/marquees/Chrono Trigger (USA).png"),
                png_bytes(640, 360, Some(true)),
            ),
            (
                format!("{snes}/screenshots/Chrono Trigger (USA).png"),
                png_bytes(1280, 720, Some(false)),
            ),
            (
                format!("{snes}/fanart/Chrono Trigger (USA).jpg"),
                jpeg_bytes(1920, 620),
            ),
            (
                format!("{snes}/3dboxes/Mario.png"),
                png_bytes(600, 900, Some(false)),
            ),
            (format!("{snes}/covers/notes.txt"), b"skip".to_vec()),
            (
                "gamelists/snes/gamelist.xml".to_string(),
                GAMELIST.as_bytes().to_vec(),
            ),
            (
                format!("{media}/chrono-image.png"),
                png_bytes(1920, 1080, Some(false)),
            ),
            (format!("{media}/chrono-thumb.jpg"), jpeg_bytes(300, 450)),
            (
                format!("{media}/chrono-marquee.png"),
                png_bytes(640, 360, Some(true)),
            ),
        ],
    );
}

fn source(home: &Path) -> EsdeMediaSource {
    create_esde_media_source(Some(EsdeMediaOptions {
        esde_home: Some(home.to_path_buf()),
        log: Some(Logger::silent()),
    }))
}

fn rom(system: &str, name: &str) -> ArtIds {
    ArtIds {
        rom_system_id: Some(system.into()),
        rom_name: Some(name.into()),
        ..Default::default()
    }
}

#[test]
fn keys_by_the_lower_cased_base_name_without_extension() {
    assert_eq!(
        rom_key("C:\\ROMs\\snes\\Chrono Trigger (USA).sfc"),
        "chrono trigger (usa)"
    );
    assert_eq!(rom_key("./Game.v1.2.zip"), "game.v1.2");
    assert_eq!(rom_key(".hidden"), ".hidden");
}

#[test]
fn resolves_gamelist_media_paths_relative_to_the_gamelist_folder() {
    let dir = if cfg!(windows) {
        "C:\\ES-DE\\gamelists\\snes"
    } else {
        "/ES-DE/gamelists/snes"
    };
    let media = parse_gamelist_media(GAMELIST, Path::new(dir));
    let sep = std::path::MAIN_SEPARATOR;
    let found: Vec<(&str, String)> = media["chrono trigger (usa)"]
        .iter()
        .map(|(tag, path)| (tag.as_str(), path.to_string_lossy().into_owned()))
        .collect();
    assert_eq!(
        found,
        [
            ("image", format!("{dir}{sep}media{sep}chrono-image.png")),
            ("thumbnail", format!("{dir}{sep}media{sep}chrono-thumb.jpg")),
            ("marquee", format!("{dir}{sep}media{sep}chrono-marquee.png")),
        ]
    );
    assert!(!media.contains_key("nomedia"));
    assert!(parse_gamelist_media("<not xml", Path::new("x")).is_empty());
}

// Not in the TS file: what fast-xml-parser made of a damaged gamelist.
#[test]
fn reads_a_gamelist_with_a_closing_tag_too_many_and_refuses_endless_nesting() {
    let dir = Path::new("x");
    let list = "<gameList><game><path>./Banjo &amp; Kazooie.z64</path><image>./a &amp; b.png</image></game></gameList>";
    let media = parse_gamelist_media(&format!("{list}</gameList>\n"), dir);
    assert_eq!(media["banjo & kazooie"]["image"], dir.join("a & b.png"));
    assert!(parse_gamelist_media(&format!("{list}</gameList><more/>"), dir).is_empty());
    assert!(parse_gamelist_media(&"<a>".repeat(200_000), dir).is_empty());
}

#[tokio::test]
async fn is_unavailable_when_no_es_de_home_exists() {
    let home = temp_dir("playout-esde-");
    let s = source(&home.path().join("nope"));
    assert!(!s.is_available(&settings()).await.unwrap());
}

#[tokio::test]
async fn finds_covers_marquees_fanart_and_screenshots_by_system_and_rom_name() {
    let home = temp_dir("playout-esde-");
    fixture(home.path());
    let s = source(home.path());
    assert!(s.is_available(&settings()).await.unwrap());
    let found = s
        .lookup(
            &game(SourceId::Rom, "snes/Chrono Trigger (USA).sfc"),
            &rom("snes", "Chrono Trigger (USA)"),
            &[
                ArtKind::Cover,
                ArtKind::Logo,
                ArtKind::Hero,
                ArtKind::Screenshot,
                ArtKind::Icon,
            ],
        )
        .await
        .unwrap();
    let snes = home.path().join("downloaded_media").join("snes");
    assert!(found[&ArtKind::Cover][0].source == ArtSourceId::EsdeMedia);
    assert_path!(
        found,
        ArtKind::Cover,
        snes.join("covers").join("Chrono Trigger (USA).png")
    );
    assert_size!(found, ArtKind::Cover, 600);
    assert_path!(
        found,
        ArtKind::Logo,
        snes.join("marquees").join("Chrono Trigger (USA).png")
    );
    assert_size!(found, ArtKind::Hero, 1920, 620);
    assert_size!(found, ArtKind::Screenshot, 1280, 720);
    assert!(!found.contains_key(&ArtKind::Icon));
}

#[tokio::test]
async fn finds_the_media_of_a_rom_in_a_sub_folder_in_the_mirrored_sub_folder_else_at_the_top_level()
{
    let home = temp_dir("playout-esde-");
    write_tree(
        home.path(),
        [
            (
                "downloaded_media/ps2/covers/Favorites 1/Okami (USA).png",
                png_bytes(600, 900, Some(false)),
            ),
            (
                "downloaded_media/ps2/screenshots/Okami (USA).png",
                png_bytes(1280, 720, Some(false)),
            ),
        ],
    );
    let s = source(home.path());
    s.index(&settings()).await.unwrap();
    let ids = ArtIds {
        rom_rel_dir: Some("Favorites 1".into()),
        ..rom("ps2", "Okami (USA)")
    };
    let found = s
        .lookup(
            &game(SourceId::Rom, "ps2/Favorites 1/Okami (USA).iso"),
            &ids,
            &[ArtKind::Cover, ArtKind::Screenshot],
        )
        .await
        .unwrap();
    let ps2 = home.path().join("downloaded_media").join("ps2");
    assert_path!(
        found,
        ArtKind::Cover,
        ps2.join("covers")
            .join("Favorites 1")
            .join("Okami (USA).png")
    );
    assert_path!(
        found,
        ArtKind::Screenshot,
        ps2.join("screenshots").join("Okami (USA).png")
    );
}

#[tokio::test]
async fn falls_back_to_the_gamelist_thumbnail_marquee_and_to_3dboxes() {
    let home = temp_dir("playout-esde-");
    fixture(home.path());
    let snes = home.path().join("downloaded_media").join("snes");
    std::fs::remove_dir_all(snes.join("covers")).unwrap();
    std::fs::remove_dir_all(snes.join("marquees")).unwrap();
    let s = source(home.path());
    s.index(&settings()).await.unwrap();
    let chrono = s
        .lookup(
            &game(SourceId::Rom, "x"),
            &rom("snes", "Chrono Trigger (USA)"),
            &[ArtKind::Cover, ArtKind::Logo],
        )
        .await
        .unwrap();
    let media = home.path().join("gamelists").join("snes").join("media");
    assert_path!(chrono, ArtKind::Cover, media.join("chrono-thumb.jpg"));
    assert_size!(chrono, ArtKind::Cover, 300);
    assert_path!(chrono, ArtKind::Logo, media.join("chrono-marquee.png"));
    let mario = s
        .lookup(
            &game(SourceId::Rom, "y"),
            &rom("snes", "Mario"),
            &[ArtKind::Cover],
        )
        .await
        .unwrap();
    assert_path!(
        mario,
        ArtKind::Cover,
        snes.join("3dboxes").join("Mario.png")
    );
}

#[tokio::test]
async fn honours_the_media_directory_of_es_settings_xml_and_settings_library_esde_home() {
    let home = temp_dir("playout-esde-");
    write_tree(
        home.path(),
        [
            ("ES-DE/gamelists/.keep", Vec::new()),
            (
                "ES-DE/settings/es_settings.xml",
                br#"<?xml version="1.0"?><string name="MediaDirectory" value="~/custom-media" />"#
                    .to_vec(),
            ),
            (
                "custom-media/snes/covers/Mario.png",
                png_bytes(600, 900, Some(false)),
            ),
        ],
    );
    let mut settings = settings();
    settings.library.esde_home = Some(home.path().join("ES-DE").to_string_lossy().into_owned());
    let s = create_esde_media_source(Some(EsdeMediaOptions {
        esde_home: None,
        log: Some(Logger::silent()),
    }));
    assert!(s.is_available(&settings).await.unwrap());
    let found = s
        .lookup(
            &game(SourceId::Rom, "z"),
            &rom("snes", "Mario"),
            &[ArtKind::Cover],
        )
        .await
        .unwrap();
    assert_path!(
        found,
        ArtKind::Cover,
        home.path()
            .join("custom-media")
            .join("snes")
            .join("covers")
            .join("Mario.png")
    );
}

#[tokio::test]
async fn matches_rom_names_that_contain_a_dot_the_extension_was_already_stripped_by_art_ids() {
    let home = temp_dir("playout-esde-");
    write_tree(
        home.path(),
        [
            (
                "downloaded_media/nes/covers/Super Mario Bros. (World).png",
                png_bytes(600, 900, Some(false)),
            ),
            (
                "downloaded_media/nes/marquees/Dr. Mario (Japan, USA).png",
                png_bytes(640, 360, Some(true)),
            ),
        ],
    );
    let s = source(home.path());
    s.index(&settings()).await.unwrap();
    let nes = home.path().join("downloaded_media").join("nes");
    // What `art_ids_of` produces for `D:\ROMs\nes\Super Mario Bros. (World).nes`.
    let mario = s
        .lookup(
            &game(SourceId::Rom, "nes/Super Mario Bros. (World).nes"),
            &rom("nes", "Super Mario Bros. (World)"),
            &[ArtKind::Cover],
        )
        .await
        .unwrap();
    assert_path!(
        mario,
        ArtKind::Cover,
        nes.join("covers").join("Super Mario Bros. (World).png")
    );
    let dr = s
        .lookup(
            &game(SourceId::Rom, "nes/Dr. Mario (Japan, USA).nes"),
            &rom("nes", "Dr. Mario (Japan, USA)"),
            &[ArtKind::Logo],
        )
        .await
        .unwrap();
    assert_path!(
        dr,
        ArtKind::Logo,
        nes.join("marquees").join("Dr. Mario (Japan, USA).png")
    );
}

#[tokio::test]
async fn ignores_games_without_a_rom_identity() {
    let home = temp_dir("playout-esde-");
    fixture(home.path());
    let s = source(home.path());
    s.index(&settings()).await.unwrap();
    let ids = ArtIds {
        steam_app_id: Some(1),
        ..Default::default()
    };
    assert!(s
        .lookup(&game(SourceId::Steam, "1"), &ids, &[ArtKind::Cover])
        .await
        .unwrap()
        .is_empty());
}
