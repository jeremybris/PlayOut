// Port of src/main/emulation/esde-import.test.ts

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Local, TimeZone, Utc};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{EmulatorCommand, Game, GameMetadata, MediaKind, SystemDefinition};
use serde_json::{json, Value};

use super::esde_import::{
    emulator_id_for_label, esde_date, esde_timestamp, import_from_esde, metadata_from_entry,
    parse_esde_settings, parse_gamelist, relative_rom_path, EsdeGamelist, EsdeGamelistEntry,
    EsdeImportOptions, EsdeImportResult, EsdeSettings, ESDE_MEDIA_TYPES,
};
use super::systems::load_system_catalog;
use super::types::EsdeImportUpdate;
use crate::host::testing::TempDir;
use crate::logger::{create_logger, Logger};

const GAMELIST: &str = "<?xml version=\"1.0\"?>
<alternativeEmulator>
\t<label>Snes9x 2010</label>
</alternativeEmulator>
<gameList>
\t<game>
\t\t<path>./Super Mario World (USA).sfc</path>
\t\t<name>Super Mario World</name>
\t\t<sortname>Super Mario World 1</sortname>
\t\t<desc>Mario's quest to save Princess Toadstool &amp; Dinosaur Land.
Second paragraph.</desc>
\t\t<rating>0.9</rating>
\t\t<releasedate>19901121T000000</releasedate>
\t\t<developer>Nintendo EAD</developer>
\t\t<publisher>Nintendo</publisher>
\t\t<genre>Platform / Action</genre>
\t\t<players>1-2</players>
\t\t<favorite>true</favorite>
\t\t<playcount>7</playcount>
\t\t<playtime>3600</playtime>
\t\t<lastplayed>20260115T213045</lastplayed>
\t\t<altemulator>Mesen-S</altemulator>
\t</game>
\t<game>
\t\t<path>./Hacks/Kaizo Mario (Hack).sfc</path>
\t\t<name>Kaizo Mario World</name>
\t\t<hidden>true</hidden>
\t\t<releasedate>19700101T000000</releasedate>
\t\t<developer>unknown</developer>
\t\t<rating>0</rating>
\t</game>
\t<game>
\t\t<path>D:\\Other ROMs\\snes\\Elsewhere.sfc</path>
\t\t<name>Elsewhere</name>
\t</game>
\t<game>
\t\t<name>No path, ignored</name>
\t</game>
\t<folder>
\t\t<path>./Hacks</path>
\t\t<name>ROM Hacks</name>
\t\t<desc>Fan-made levels.</desc>
\t</folder>
</gameList>
";

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn join(base: &Path, parts: &[&str]) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in parts {
        out.push(part);
    }
    out
}

fn rom_game(id: &str, external_id: &str, rom_path: &str, extra: Option<Value>) -> Game {
    let system_id = external_id.split('/').next().unwrap_or("");
    let mut game = json!({
        "id": id,
        "source": "rom",
        "externalId": external_id,
        "platformId": system_id,
        "title": "x",
        "sortTitle": "x",
        "installed": true,
        "romPath": rom_path,
        "launch": { "kind": "emulator", "systemId": system_id, "romPath": rom_path },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let Some(extra) = extra {
        game["extra"] = extra;
    }
    serde_json::from_value(game).expect("a valid game record")
}

fn gamelist() -> EsdeGamelist {
    parse_gamelist(GAMELIST).expect("the gamelist parses")
}

// --- the recording logger: the warnings of this test's thread ----------------------------------------------------

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.push_str(&format!("{value:?}"));
        }
    }
}

struct Warnings(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut message = MessageOf(String::new());
        event.record(&mut message);
        self.0.lock().push(message.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

// --- parseGamelist ---------------------------------------------------------------------------------------------

#[test]
fn reads_games_folders_and_the_non_standard_alternative_emulator_root() {
    let list = gamelist();
    assert_eq!(list.alternative_emulator.as_deref(), Some("Snes9x 2010"));
    assert_eq!(list.games.len(), 3);
    assert_eq!(
        list.folders,
        vec![EsdeGamelistEntry {
            path: "./Hacks".to_string(),
            name: Some("ROM Hacks".to_string()),
            desc: Some("Fan-made levels.".to_string()),
            ..EsdeGamelistEntry::default()
        }]
    );
    assert_eq!(
        list.games[0],
        EsdeGamelistEntry {
            path: "./Super Mario World (USA).sfc".to_string(),
            name: Some("Super Mario World".to_string()),
            sortname: Some("Super Mario World 1".to_string()),
            desc: Some(
                "Mario's quest to save Princess Toadstool & Dinosaur Land.\nSecond paragraph."
                    .to_string()
            ),
            rating: Some(0.9),
            releasedate: Some("19901121T000000".to_string()),
            developer: Some("Nintendo EAD".to_string()),
            publisher: Some("Nintendo".to_string()),
            genre: Some("Platform / Action".to_string()),
            players: Some("1-2".to_string()),
            favorite: Some(true),
            playcount: Some(7),
            playtime: Some(3600),
            lastplayed: Some("20260115T213045".to_string()),
            altemulator: Some("Mesen-S".to_string()),
            ..EsdeGamelistEntry::default()
        }
    );
    assert_eq!(list.games[1].path, "./Hacks/Kaizo Mario (Hack).sfc");
    assert_eq!(list.games[1].hidden, Some(true));
    assert_eq!(list.games[1].rating, Some(0.0));
    assert_eq!(list.games[1].developer.as_deref(), Some("unknown"));
    assert_eq!(list.games[2].path, "D:\\Other ROMs\\snes\\Elsewhere.sfc");
}

#[test]
fn tolerates_a_single_game_a_bom_and_an_empty_list() {
    let one = parse_gamelist(
        "\u{FEFF}<?xml version=\"1.0\"?><gameList><game><path>./a.sfc</path><name>A</name></game></gameList>",
    )
    .unwrap();
    assert_eq!(
        one.games,
        vec![EsdeGamelistEntry {
            path: "./a.sfc".to_string(),
            name: Some("A".to_string()),
            ..EsdeGamelistEntry::default()
        }]
    );
    assert_eq!(one.alternative_emulator, None);
    assert_eq!(
        parse_gamelist("<gameList></gameList>").unwrap(),
        EsdeGamelist {
            games: vec![],
            folders: vec![],
            alternative_emulator: None
        }
    );
    assert_eq!(
        parse_gamelist(
            "<gameList><alternativeEmulator><label>X</label></alternativeEmulator></gameList>"
        )
        .unwrap()
        .alternative_emulator
        .as_deref(),
        Some("X")
    );
}

/// Not in the TS tests: what fast-xml-parser did with a closing tag too many and with endless nesting.
#[test]
fn reads_a_gamelist_with_a_closing_tag_too_many_and_refuses_endless_nesting() {
    let list = "<gameList><game><path>./a.sfc</path></game></gameList>";
    let read = parse_gamelist(&format!("{list}</gameList>\n")).unwrap();
    assert_eq!(read.games.len(), 1);
    assert_eq!(read.games[0].path, "./a.sfc");
    assert!(parse_gamelist(&format!("{list}</gameList><more/>")).is_err());
    assert!(parse_gamelist(&"<a>".repeat(200_000)).is_err());
}

/// Not in the TS tests: what fast-xml-parser did with line ends and with text in several pieces.
#[test]
fn reads_line_ends_and_pieces_of_text_as_fast_xml_parser_did() {
    let list = parse_gamelist(
        "<gameList>\r\n<game>\r\n<path>./a.sfc</path>\r\n<desc>One.\r\nTwo.\rThree.</desc>\r\n\
         <name>A <!-- c --> B<![CDATA[ & C]]></name>\r\n</game>\r\n</gameList>",
    )
    .unwrap();
    assert_eq!(list.games[0].desc.as_deref(), Some("One.\nTwo.\nThree."));
    assert_eq!(list.games[0].name.as_deref(), Some("AB & C"));
}

// --- value conversions -----------------------------------------------------------------------------------------

#[test]
fn converts_es_de_dates_and_timestamps() {
    assert_eq!(
        esde_date(Some("19901121T000000")).as_deref(),
        Some("1990-11-21")
    );
    assert_eq!(esde_date(Some("20011118")).as_deref(), Some("2001-11-18"));
    assert_eq!(esde_date(Some("19700101T000000")), None);
    assert_eq!(esde_date(Some("not a date")), None);
    assert_eq!(esde_date(None), None);
    // new Date(2026, 0, 15, 21, 30, 45).toISOString()
    let expected = Local
        .with_ymd_and_hms(2026, 1, 15, 21, 30, 45)
        .single()
        .expect("a local time that exists once")
        .with_timezone(&Utc)
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    assert_eq!(esde_timestamp(Some("20260115T213045")), Some(expected));
    assert_eq!(esde_timestamp(Some("0")), None);
    assert_eq!(esde_timestamp(Some("19700101T000000")), None);
}

#[test]
fn maps_gamelist_fields_to_game_metadata_rating_0_1_to_0_100_lists_split_unknown_dropped() {
    let metadata = metadata_from_entry(&gamelist().games[0], "snes");
    assert_eq!(
        metadata,
        GameMetadata {
            description: Some(
                "Mario's quest to save Princess Toadstool & Dinosaur Land.\nSecond paragraph."
                    .to_string()
            ),
            release_date: Some("1990-11-21".to_string()),
            developers: Some(vec!["Nintendo EAD".to_string()]),
            publishers: Some(vec!["Nintendo".to_string()]),
            genres: Some(vec!["Platform".to_string(), "Action".to_string()]),
            players: Some("1-2".to_string()),
            rating: Some(90.0),
            sources: Some(IndexMap::from([(
                "esde".to_string(),
                "snes:./Super Mario World (USA).sfc".to_string()
            )])),
            ..GameMetadata::default()
        }
    );
    assert_eq!(
        metadata_from_entry(&gamelist().games[1], "snes"),
        GameMetadata::default()
    );
    let rated = |rating: f64| EsdeGamelistEntry {
        path: "./x".to_string(),
        rating: Some(rating),
        ..EsdeGamelistEntry::default()
    };
    assert_eq!(metadata_from_entry(&rated(0.05), "snes").rating, Some(5.0));
    assert_eq!(metadata_from_entry(&rated(1.0), "snes").rating, Some(100.0));
}

#[test]
fn reads_es_settings_xml_strings_and_rom_paths() {
    assert_eq!(
        parse_esde_settings(
            "<?xml version=\"1.0\"?>\n<string name=\"ROMDirectory\" value=\"D:\\Games &amp; ROMs\" />\n<bool name=\"ShowHiddenGames\" value=\"true\" />\n<string name=\"MediaDirectory\" value=\"\" />"
        ),
        EsdeSettings {
            media_directory: None,
            rom_directory: Some("D:\\Games & ROMs".to_string())
        }
    );
    assert_eq!(
        relative_rom_path(&rom_game(
            "a",
            "snes/Sub/Game.sfc",
            "C:\\r\\snes\\Sub\\Game.sfc",
            None
        )),
        "Sub/Game.sfc"
    );
}

#[test]
fn looks_media_up_in_the_documented_es_de_folders_in_order() {
    let expected: &[(MediaKind, &[&str])] = &[
        (MediaKind::Cover, &["covers", "3dboxes"]),
        (MediaKind::Logo, &["marquees"]),
        (MediaKind::Hero, &["fanart", "screenshots", "titlescreens"]),
        (MediaKind::Video, &["videos"]),
    ];
    assert_eq!(ESDE_MEDIA_TYPES, expected);
}

// --- importFromEsde --------------------------------------------------------------------------------------------

struct Fixture {
    tmp: TempDir,
    esde_home: PathBuf,
    roms_root: PathBuf,
    warnings: Arc<Mutex<Vec<String>>>,
    // The test's runtime runs on this thread alone, so the importer's lines come here.
    _capture: tracing::subscriber::DefaultGuard,
}

fn write(file: &Path, content: &str) -> String {
    std::fs::create_dir_all(file.parent().expect("a parent folder")).expect("folder made");
    std::fs::write(file, content).expect("file written");
    s(file)
}

/// `write(file)`: the content does not matter.
fn put(file: &Path) -> String {
    write(file, "x")
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new("esde");
        let esde_home = tmp.path().join("ES-DE");
        let roms_root = tmp.path().join("ROMs");
        write(
            &join(&esde_home, &["gamelists", "snes", "gamelist.xml"]),
            GAMELIST,
        );
        write(
            &join(&esde_home, &["gamelists", "psx", "gamelist.xml"]),
            "<?xml version=\"1.0\"?><gameList><game><path>./Final Fantasy VII (USA).m3u</path><name>Final Fantasy VII</name><rating>1</rating></game></gameList>",
        );
        write(
            &join(&esde_home, &["gamelists", "broken", "gamelist.xml"]),
            "<gameList><game><path>./x.bin</path></game",
        );
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let capture = tracing::subscriber::set_default(Warnings(warnings.clone()));
        Fixture {
            tmp,
            esde_home,
            roms_root,
            warnings,
            _capture: capture,
        }
    }

    fn dir(&self) -> &Path {
        self.tmp.path()
    }

    fn rom(&self, id: &str, external_id: &str, rom_parts: &[&str], extra: Option<Value>) -> Game {
        rom_game(
            id,
            external_id,
            &s(&join(&self.roms_root, rom_parts)),
            extra,
        )
    }

    fn options(
        &self,
        games: Vec<Game>,
        systems: Option<Vec<SystemDefinition>>,
        esde_home: &Path,
        log: Logger,
    ) -> EsdeImportOptions {
        EsdeImportOptions {
            games,
            systems,
            esde_home: Some(s(esde_home)),
            roms_root: Some(s(&self.roms_root)),
            log,
        }
    }

    fn warned(&self, test: impl Fn(&str) -> bool) -> bool {
        self.warnings.lock().iter().any(|w| test(w))
    }
}

fn update_of<'a>(result: &'a EsdeImportResult, game_id: &str) -> &'a EsdeImportUpdate {
    result
        .updates
        .iter()
        .find(|u| u.game_id == game_id)
        .unwrap_or_else(|| panic!("no update for {game_id}"))
}

fn media(entries: &[(MediaKind, &str)]) -> IndexMap<MediaKind, String> {
    entries
        .iter()
        .map(|(kind, path)| (*kind, path.to_string()))
        .collect()
}

#[tokio::test]
async fn returns_nothing_when_no_es_de_installation_exists_at_the_configured_home() {
    let f = Fixture::new();
    let result =
        import_from_esde(f.options(vec![], None, &f.dir().join("nowhere"), Logger::silent())).await;
    assert_eq!(
        result,
        EsdeImportResult {
            updates: vec![],
            esde_home: None,
            preferred_emulators: IndexMap::new()
        }
    );
}

#[tokio::test]
async fn imports_the_system_wide_alternative_emulator_as_the_preferred_command_skipping_unknown_labels(
) {
    let f = Fixture::new();
    let command = |id: &str, label: &str, command: &str| EmulatorCommand {
        id: id.to_string(),
        label: label.to_string(),
        command: command.to_string(),
        ..EmulatorCommand::default()
    };
    let snes = SystemDefinition {
        id: "snes".to_string(),
        name: "Nintendo SNES".to_string(),
        aliases: None,
        extensions: vec![".sfc".to_string()],
        platform_key: "snes".to_string(),
        manufacturer: None,
        release_year: None,
        emulators: vec![
            command("snes9x-current", "Snes9x - Current", "x %ROM%"),
            command("snes9x-2010", "Snes9x 2010", "y %ROM%"),
            command("mesen-s", "Mesen-S", "z %ROM%"),
        ],
        dir_extensions: None,
    };
    let like_snes = |id: &str, name: &str| SystemDefinition {
        id: id.to_string(),
        name: name.to_string(),
        platform_key: id.to_string(),
        ..snes.clone()
    };
    let psx = like_snes("psx", "Sony PlayStation");
    let nes = like_snes("nes", "Nintendo NES");
    write(
        &join(&f.esde_home, &["gamelists", "nes", "gamelist.xml"]),
        "<?xml version=\"1.0\"?><alternativeEmulator><label>Not A Real Emulator</label></alternativeEmulator><gameList><game><path>./Mario.nes</path></game></gameList>",
    );
    write(
        &join(&f.esde_home, &["gamelists", "gb", "gamelist.xml"]),
        "<?xml version=\"1.0\"?><alternativeEmulator><label>&lt;INVALID&gt;Snes9x 2010</label></alternativeEmulator><gameList><game><path>./Tetris.gb</path></game></gameList>",
    );
    let gb = like_snes("gb", "Game Boy");
    let games = vec![
        f.rom(
            "rom:snes:1",
            "snes/Super Mario World (USA).sfc",
            &["snes", "Super Mario World (USA).sfc"],
            None,
        ),
        f.rom(
            "rom:psx:1",
            "psx/Final Fantasy VII (USA).m3u",
            &["psx", "FF7.m3u"],
            None,
        ),
        f.rom("rom:nes:1", "nes/Mario.nes", &["nes", "Mario.nes"], None),
        f.rom("rom:gb:1", "gb/Tetris.gb", &["gb", "Tetris.gb"], None),
    ];
    let result = import_from_esde(f.options(
        games,
        Some(vec![snes.clone(), psx, nes, gb]),
        &f.esde_home,
        create_logger("esde-test"),
    ))
    .await;
    // snes: label matches a command; psx: no <alternativeEmulator>; nes: unknown label; gb: <INVALID> marker.
    assert_eq!(
        result.preferred_emulators,
        IndexMap::from([("snes".to_string(), "snes9x-2010".to_string())])
    );
    assert!(f.warned(|w| w.starts_with("nes:") && w.contains("Not A Real Emulator")));
    assert!(f.warned(|w| w.starts_with("gb:") && w.contains("<INVALID>")));
    // The per-game <altemulator> still wins for its own entry.
    assert_eq!(
        update_of(&result, "rom:snes:1").emulator_id.as_deref(),
        Some("mesen-s")
    );
}

#[tokio::test]
async fn matches_games_by_relative_path_and_collects_media_per_type_with_fallbacks() {
    let f = Fixture::new();
    let media_dir = f.esde_home.join("downloaded_media");
    let cover = put(&join(
        &media_dir,
        &["snes", "covers", "Super Mario World (USA).png"],
    ));
    let logo = put(&join(
        &media_dir,
        &["snes", "marquees", "Super Mario World (USA).png"],
    ));
    let screenshot = put(&join(
        &media_dir,
        &["snes", "screenshots", "Super Mario World (USA).jpg"],
    ));
    put(&join(
        &media_dir,
        &["snes", "titlescreens", "Super Mario World (USA).png"],
    ));
    let video = put(&join(
        &media_dir,
        &["snes", "videos", "Super Mario World (USA).mp4"],
    ));
    let box3d = put(&join(
        &media_dir,
        &["snes", "3dboxes", "Hacks", "Kaizo Mario (Hack).png"],
    ));
    let fanart = put(&join(
        &media_dir,
        &["snes", "fanart", "Hacks", "Kaizo Mario (Hack).webp"],
    ));
    let ff7_cover = put(&join(
        &media_dir,
        &["psx", "covers", "Final Fantasy VII (USA).png"],
    ));
    let sotc_cover = put(&join(
        &media_dir,
        &["ps3", "covers", "Shadow of the Colossus.ps3.png"],
    ));

    let mut steam = rom_game("steam:1", "1", "C:\\x", None);
    steam.source = playout_shared::types::SourceId::Steam;
    steam.platform_id = "steam".to_string();
    let games = vec![
        f.rom(
            "rom:snes:1",
            "snes/Super Mario World (USA).sfc",
            &["snes", "Super Mario World (USA).sfc"],
            None,
        ),
        f.rom(
            "rom:snes:2",
            "snes/Hacks/Kaizo Mario (Hack).sfc",
            &["snes", "Hacks", "Kaizo Mario (Hack).sfc"],
            None,
        ),
        f.rom(
            "rom:snes:3",
            "snes/Unknown Game.sfc",
            &["snes", "Unknown Game.sfc"],
            None,
        ),
        f.rom(
            "rom:psx:1",
            "psx/Final Fantasy VII (USA).m3u",
            &["psx", "Final Fantasy VII (USA).m3u"],
            None,
        ),
        f.rom(
            "rom:ps3:1",
            "ps3/Shadow of the Colossus.ps3",
            &["ps3", "Shadow of the Colossus.ps3"],
            Some(json!({ "directory": true })),
        ),
        f.rom("rom:broken:1", "broken/x.bin", &["broken", "x.bin"], None),
        steam,
    ];
    let result =
        import_from_esde(f.options(games, None, &f.esde_home, create_logger("esde-test"))).await;
    assert_eq!(result.esde_home, Some(s(&f.esde_home)));
    let mut ids: Vec<&str> = result.updates.iter().map(|u| u.game_id.as_str()).collect();
    ids.sort();
    assert_eq!(
        ids,
        vec!["rom:ps3:1", "rom:psx:1", "rom:snes:1", "rom:snes:2"]
    );

    let mario = update_of(&result, "rom:snes:1");
    assert_eq!(mario.title.as_deref(), Some("Super Mario World"));
    assert_eq!(mario.metadata.rating, Some(90.0));
    assert_eq!(
        mario.metadata.genres,
        Some(vec!["Platform".to_string(), "Action".to_string()])
    );
    assert_eq!(
        mario.local_media,
        media(&[
            (MediaKind::Cover, &cover),
            (MediaKind::Logo, &logo),
            (MediaKind::Hero, &screenshot),
            (MediaKind::Video, &video)
        ])
    );

    let kaizo = update_of(&result, "rom:snes:2");
    assert_eq!(kaizo.title.as_deref(), Some("Kaizo Mario World"));
    assert_eq!(kaizo.metadata, GameMetadata::default());
    assert_eq!(
        kaizo.local_media,
        media(&[(MediaKind::Cover, &box3d), (MediaKind::Hero, &fanart)])
    );

    let ff7 = update_of(&result, "rom:psx:1");
    assert_eq!(
        *ff7,
        EsdeImportUpdate {
            game_id: "rom:psx:1".to_string(),
            title: Some("Final Fantasy VII".to_string()),
            metadata: GameMetadata {
                rating: Some(100.0),
                sources: Some(IndexMap::from([(
                    "esde".to_string(),
                    "psx:./Final Fantasy VII (USA).m3u".to_string()
                )])),
                ..GameMetadata::default()
            },
            local_media: media(&[(MediaKind::Cover, &ff7_cover)]),
            ..EsdeImportUpdate::default()
        }
    );

    // Directory games keep their pseudo-extension in the media stem, as ES-DE does.
    assert_eq!(
        *update_of(&result, "rom:ps3:1"),
        EsdeImportUpdate {
            game_id: "rom:ps3:1".to_string(),
            metadata: GameMetadata::default(),
            local_media: media(&[(MediaKind::Cover, &sotc_cover)]),
            ..EsdeImportUpdate::default()
        }
    );
    assert!(f.warned(|w| w.contains("broken") && w.contains("could not parse")));
}

#[tokio::test]
async fn honours_media_directory_from_es_settings_xml_and_accepts_the_parent_of_the_es_de_folder_as_home(
) {
    let f = Fixture::new();
    let custom_media = f.dir().join("Custom Media");
    let cover = put(&join(
        &custom_media,
        &["snes", "covers", "Super Mario World (USA).png"],
    ));
    write(
        &join(&f.esde_home, &["settings", "es_settings.xml"]),
        &format!(
            "<?xml version=\"1.0\"?>\n<string name=\"MediaDirectory\" value=\"{}\" />\n",
            s(&custom_media)
        ),
    );
    let games = vec![f.rom(
        "rom:snes:1",
        "snes/Super Mario World (USA).sfc",
        &["snes", "Super Mario World (USA).sfc"],
        None,
    )];
    let result = import_from_esde(f.options(games, None, f.dir(), Logger::silent())).await;
    assert_eq!(result.esde_home, Some(s(&f.esde_home)));
    assert_eq!(
        result.updates.first().map(|u| u.local_media.clone()),
        Some(media(&[(MediaKind::Cover, &cover)]))
    );
}

/// Not in the TS tests: Node's `join` keeps a folder that starts with a slash below the media folder.
#[tokio::test]
async fn looks_below_the_media_folder_for_a_rom_path_with_doubled_slashes() {
    let f = Fixture::new();
    let cover = put(&join(
        &f.esde_home,
        &["downloaded_media", "snes", "covers", "Sub", "Game.png"],
    ));
    let games = vec![f.rom(
        "rom:snes:1",
        "snes//Sub/Game.sfc",
        &["snes", "Sub", "Game.sfc"],
        None,
    )];
    let result = import_from_esde(f.options(games, None, &f.esde_home, Logger::silent())).await;
    assert_eq!(
        result.updates.first().map(|u| u.local_media.clone()),
        Some(media(&[(MediaKind::Cover, &cover)]))
    );
}

// --- emulatorIdForLabel ----------------------------------------------------------------------------------------

fn systems_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("systems")
        .join("systems.json")
}

#[test]
fn gives_play_outs_merged_rpcs3_command_for_each_es_de_rpcs3_label_it_replaced() {
    let all: Value = serde_json::from_str(
        &std::fs::read_to_string(systems_file()).expect("systems.json is readable"),
    )
    .expect("systems.json is JSON");
    let list: Vec<SystemDefinition> = serde_json::from_value(if all.is_array() {
        all
    } else {
        all["systems"].clone()
    })
    .expect("system definitions");
    let ps3 = list.iter().find(|x| x.id == "ps3").expect("ps3");
    assert_eq!(
        ps3.emulators
            .iter()
            .map(|e| e.label.as_str())
            .collect::<Vec<_>>(),
        vec!["RPCS3 (Standalone)"]
    );
    for label in [
        "RPCS3 Directory (Standalone)",
        "RPCS3 Game Serial (Standalone)",
        "RPCS3 ISO (Standalone)",
        "rpcs3-iso-standalone",
        "RPCS3 (Standalone)",
    ] {
        assert_eq!(
            emulator_id_for_label(ps3, label).as_deref(),
            Some("rpcs3-standalone"),
            "{label}"
        );
    }
    assert_eq!(
        emulator_id_for_label(ps3, "RPCS3 Shortcut (Standalone)"),
        None
    );

    let arcade = list
        .iter()
        .find(|x| x.id == "consolearcade")
        .expect("consolearcade");
    let ids: Vec<&str> = arcade.emulators.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with("rpcs3"))
            .copied()
            .collect::<Vec<_>>(),
        vec!["rpcs3-standalone"]
    );
    let index_of = |wanted: &str| ids.iter().position(|id| *id == wanted);
    assert_eq!(
        index_of("rpcs3-standalone"),
        index_of("play-disc-standalone").map(|i| i + 1)
    );
    assert_eq!(
        emulator_id_for_label(arcade, "RPCS3 Game Serial (Standalone)").as_deref(),
        Some("rpcs3-standalone")
    );
    // Other systems keep ES-DE's commands as they were.
    assert_eq!(
        emulator_id_for_label(arcade, "Flycast (Standalone)").as_deref(),
        Some("flycast-standalone")
    );
}

#[test]
fn matches_es_des_labels_not_the_names_play_out_shows_dolphin_is_the_retro_arch_core_in_es_de() {
    let catalog = load_system_catalog(systems_file()).expect("the bundled systems.json loads");
    let gc = catalog.find_system("gc").expect("gc");
    let shown = |id: Option<String>| -> Option<String> {
        gc.emulators
            .iter()
            .find(|e| Some(&e.id) == id.as_ref())
            .map(|e| e.label.clone())
    };
    assert_eq!(
        shown(emulator_id_for_label(gc, "Dolphin")).as_deref(),
        Some("Dolphin (RetroArch)")
    );
    assert_eq!(
        shown(emulator_id_for_label(gc, "Dolphin (Standalone)")).as_deref(),
        Some("Dolphin")
    );
}
