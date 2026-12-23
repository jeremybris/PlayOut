use std::sync::Arc;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use playout_shared::recomp::RecompTitle;
use playout_shared::types::{Game, RemoteLibrary};
use serde_json::{json, Value};

use super::remote_library::*;
use crate::recomp::match_::{build_title_index, match_game_to_title, MatchableGame};
use crate::recomp::titles::title_key_of;

const HOUR: f64 = 3_600_000.0;

/// `{ ...value, ...overrides }`; an `undefined` in the TypeScript's overrides is a key left out (or `without`).
fn with(mut value: Value, overrides: Value) -> Value {
    for (key, v) in overrides.as_object().unwrap() {
        value[key] = v.clone();
    }
    value
}

fn without(mut value: Value, key: &str) -> Value {
    value.as_object_mut().unwrap().remove(key);
    value
}

/// A library game of the fields a test names (at least id, source and title).
fn game(partial: Value) -> Game {
    let id = partial["id"].as_str().unwrap();
    let source = partial["source"].as_str().unwrap();
    let base = json!({
        "externalId": id.split_once(':').map_or("", |(_, rest)| rest),
        "platformId": if source == "rom" { "snes" } else { source },
        "sortTitle": partial["title"].as_str().unwrap().to_lowercase(),
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    serde_json::from_value(with(base, partial)).unwrap()
}

/// `{ ...game, ...overrides }`.
fn changed(game: &Game, overrides: Value) -> Game {
    serde_json::from_value(with(value(game), overrides)).unwrap()
}

/// What crosses the wire: JSON.
fn value<T: serde::Serialize>(of: T) -> Value {
    serde_json::to_value(of).unwrap()
}

const NOW: &str = "2026-11-07T12:00:00.000Z";

fn now() -> DateTime<Utc> {
    NOW.parse().unwrap()
}

fn offer_of(games: &[Game]) -> Vec<Value> {
    host_offer(games, None).iter().map(value).collect()
}

fn host(host_id: &str, host_name: &str, games: Vec<Value>) -> HostOfferInput {
    HostOfferInput {
        host_id: host_id.to_string(),
        host_name: host_name.to_string(),
        games,
        ..Default::default()
    }
}

/// A test's `game as unknown as HostGame`.
fn as_host_game(game: &Game) -> HostGame {
    serde_json::from_value(with(value(game), json!({ "mediaKinds": [] }))).unwrap()
}

fn ids(games: &[Game]) -> Vec<&str> {
    games.iter().map(|g| g.id.as_str()).collect()
}

/// `expect(actual).toMatchObject(expected)`.
#[track_caller]
fn assert_matches(actual: &Value, expected: &Value) {
    match expected.as_object().filter(|o| !o.is_empty()) {
        Some(fields) => {
            for (key, expected) in fields {
                let actual = actual
                    .get(key)
                    .unwrap_or_else(|| panic!("no {key} in {actual}"));
                assert_matches(actual, expected);
            }
        }
        None => assert_eq!(actual, expected),
    }
}

// --- titleKey ---

#[test]
fn ignores_case_punctuation_articles_tags_and_trademark_signs() {
    assert_eq!(
        title_key("The Witcher® 3: Wild Hunt"),
        title_key("Witcher 3 - Wild Hunt")
    );
    assert_eq!(
        title_key("Legend of Zelda, The - A Link to the Past (USA)"),
        title_key("The Legend of Zelda: A Link to the Past")
    );
    assert_eq!(title_key("Spider-Man"), title_key("Spiderman"));
}

#[test]
fn reads_ampersand_as_and_and_roman_numerals_ii_xx_as_numbers() {
    assert_eq!(title_key("Ratchet & Clank"), title_key("Ratchet and Clank"));
    assert_eq!(title_key("Final Fantasy VII"), title_key("Final Fantasy 7"));
    assert_eq!(
        title_key("Grand Theft Auto V"),
        title_key("Grand Theft Auto 5")
    );
}

#[test]
fn keeps_x_a_letter_so_mega_man_x_is_not_mega_man_10() {
    assert_ne!(title_key("Mega Man X"), title_key("Mega Man 10"));
}

#[test]
fn is_empty_for_a_title_of_only_punctuation() {
    assert_eq!(title_key("!!! ()"), "");
}

// --- hostOffer ---

fn steam() -> Game {
    game(json!({
        "id": "steam:620",
        "source": "steam",
        "title": "Portal 2",
        "installDir": "C:\\Steam\\Portal 2",
        "exePath": "C:\\Steam\\Portal 2\\portal2.exe",
        "tracking": { "mode": "installDir", "installDir": "C:\\Steam\\Portal 2" },
        "extra": { "steamAppId": 620, "sizeOnDisk": 1 },
        "media": {
            "cover": "media://cache/steam%3A620/cover.jpg",
            "screenshots": ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"]
        },
        "installSize": { "bytes": 12_000_000_000_i64, "how": "store", "measuredAt": "2026-01-01" },
        "user": {
            "titleOverride": " Portal Two ",
            "notes": "secret",
            "extraArgs": "-novid",
            "customMedia": { "hero": "D:\\h.png" }
        }
    }))
}

fn rom() -> Game {
    game(json!({
        "id": "rom:snes:abc",
        "source": "rom",
        "title": "Super Metroid",
        "externalId": "snes/Super Metroid (USA).sfc",
        "romPath": "D:\\ROMs\\snes\\Super Metroid (USA).sfc",
        "launch": {
            "kind": "emulator",
            "systemId": "snes",
            "romPath": "D:\\ROMs\\snes\\Super Metroid (USA).sfc"
        },
        "tracking": { "mode": "spawned" },
        "extra": { "fileSize": 3_145_728 }
    }))
}

#[test]
fn offers_every_installed_shown_game_store_games_games_added_by_their_exe_and_roms() {
    let manual = game(json!({ "id": "manual:c:/a.exe", "source": "manual", "title": "Manual" }));
    let offer = host_offer(
        &[
            steam(),
            rom(),
            game(
                json!({ "id": "gog:1", "source": "gog", "title": "Owned only", "installed": false, "owned": true }),
            ),
            game(json!({ "id": "epic:x", "source": "epic", "title": "Hidden", "hidden": true })),
            manual.clone(),
            game(
                json!({ "id": "rom:snes:zzz", "source": "rom", "title": "Gone ROM", "installed": false }),
            ),
            // Its disc image went to the Recycle Bin for its recompilation: still offered (it syncs), with no file.
            game(json!({
                "id": "rom:ps2:okami",
                "source": "rom",
                "title": "Okami",
                "romRemoved": { "at": "", "recompId": "github:a/b", "romPath": "D:\\ROMs\\ps2\\Okami.iso" }
            })),
        ],
        None,
    );
    let offered: Vec<&str> = offer.iter().map(|g| g.id.as_str()).collect();
    assert_eq!(
        offered,
        [
            "steam:620",
            "rom:snes:abc",
            offered_id(&manual).as_str(),
            "rom:ps2:okami"
        ]
    );
    let kept = value(offer.last().unwrap());
    assert_matches(&kept, &json!({ "noRomFile": true, "systemId": "ps2" }));
    // Its old path never leaves this PC, and it has no download size.
    assert_eq!(kept.get("romRemoved"), None);
    assert_eq!(kept.get("sizeBytes"), None);
    assert_eq!(value(&offer[1]).get("noRomFile"), None);
    // A client shows it (paired with its own copy, or as a host-only card) that streams and never downloads.
    let remote = build_remote_library(
        &[],
        &[host("h", "Host", offer.iter().map(value).collect())],
        None,
    );
    let card = |host_game_id: &str| {
        remote
            .games
            .iter()
            .filter_map(|g| g.remote.as_ref())
            .find(|r| r.host_game_id == host_game_id)
            .unwrap()
    };
    assert!(card("rom:ps2:okami").streamable);
    assert!(!card("rom:ps2:okami").downloadable);
    assert!(card("rom:snes:abc").downloadable);
}

#[test]
fn never_offers_launch_options_exe_paths_and_the_user_launch_state_stay_on_this_pc() {
    let mut user = value(steam().user);
    user["launch"] = json!({ "defaultId": "xbox:NoAntiCheat", "steamDialog": true });
    let halo = changed(
        &steam(),
        json!({
            "launchName": "Halo",
            "launchOptions": [{
                "id": "xbox:NoAntiCheat",
                "name": "No AC",
                "spec": { "kind": "uwp", "aumid": "P!NoAntiCheat" },
                "isPlay": true,
                "source": "store",
                "exePath": "C:\\XboxGames\\Halo\\x.exe"
            }],
            "user": user
        }),
    );
    let offered = offer_of(&[halo]).remove(0);
    assert_eq!(offered.get("launchOptions"), None);
    assert_eq!(offered.get("launchName"), None);
    assert_eq!(offered["user"].get("launch"), None);
    assert!(!offered.to_string().contains("NoAntiCheat"));
}

#[test]
fn strips_everything_local_to_the_host_and_keeps_the_user_title() {
    let offered = offer_of(&[steam()]).remove(0);
    for key in [
        "installDir",
        "exePath",
        "romPath",
        "launch",
        "tracking",
        "extra",
        "media",
        "installSize",
    ] {
        assert_eq!(offered.get(key), None, "{key}");
    }
    assert_eq!(offered["user"], json!({ "titleOverride": "Portal Two" }));
    let mut kinds = vec!["cover".to_string(), "hero".to_string()];
    kinds.extend((0..10).map(|i| format!("screenshot{i}")));
    assert_eq!(offered["mediaKinds"], json!(kinds));
    assert_eq!(offered["sizeBytes"], json!(12_000_000_000_i64));
    assert_eq!(offered.get("systemId"), None);
}

#[test]
fn gives_roms_their_system_and_prefers_the_measured_rom_set_size() {
    assert_matches(
        &offer_of(&[rom()])[0],
        &json!({ "systemId": "snes", "sizeBytes": 3_145_728 }),
    );
    let measured = HostOfferOptions {
        rom_set_size: Some(Arc::new(|_: &Game| Some(700_000_000))),
        ..Default::default()
    };
    assert_eq!(
        host_offer(&[rom()], measured)[0].size_bytes,
        Some(700_000_000)
    );
    let no_launch = changed(
        &rom(),
        json!({ "launch": { "kind": "uri", "uri": "" }, "id": "rom:psx:q" }),
    );
    assert_eq!(
        host_offer(&[no_launch], None)[0].system_id.as_deref(),
        Some("psx")
    );
}

#[test]
fn offers_a_dumped_ps4_games_folder_size_never_its_eboot_bins() {
    // An absolute path of the platform the test runs on (path.dirname / resolve are the platform's).
    let (folder, sep) = if cfg!(windows) {
        ("D:\\ROMs\\ps4\\GRAVITY RUSH 2 - [EU]", "\\")
    } else {
        ("/ROMs/ps4/GRAVITY RUSH 2 - [EU]", "/")
    };
    let eboot = format!("{folder}{sep}eboot.bin");
    let ps4 = game(json!({
        "id": "rom:ps4:gr2",
        "source": "rom",
        "platformId": "ps4",
        "title": "Gravity Rush 2",
        "externalId": "ps4/GRAVITY RUSH 2 - [EU]/eboot.bin",
        "romPath": eboot,
        "launch": { "kind": "emulator", "systemId": "ps4", "romPath": eboot },
        "tracking": { "mode": "spawned" },
        "extra": { "fileSize": 27_777_640, "gameFolder": folder }
    }));
    let size = |game: Game| host_offer(&[game], None)[0].size_bytes;
    // Not measured yet: no size rather than the eboot.bin's 26 MB.
    assert_eq!(size(ps4.clone()), None);
    let install_size = json!({
        "bytes": 12_000_000_000_i64,
        "how": "folder",
        "path": folder,
        "measuredAt": "2026-11-16T00:00:00.000Z"
    });
    let measured = |overrides: Value| {
        changed(
            &ps4,
            json!({ "installSize": with(install_size.clone(), overrides) }),
        )
    };
    assert_eq!(size(measured(json!({}))), Some(12_000_000_000));
    // The same folder written another way still counts.
    let another_way = format!("{}{sep}", folder.to_lowercase());
    assert_eq!(
        size(measured(json!({ "path": another_way }))),
        Some(12_000_000_000)
    );
    // A measurement of its eboot.bin from before the folder was measured is no size of the game.
    let stale = changed(
        &ps4,
        json!({ "installSize": {
            "bytes": 27_777_640,
            "how": "file",
            "path": eboot,
            "measuredAt": "2026-11-01T00:00:00.000Z"
        } }),
    );
    assert_eq!(size(stale.clone()), None);
    // The user's own size still goes first.
    assert_eq!(
        size(changed(
            &stale,
            json!({ "user": { "installSize": 9_000_000_000_i64 } })
        )),
        Some(9_000_000_000)
    );
    // An unmeasurable folder offers no size either.
    assert_eq!(
        size(measured(json!({ "bytes": 0, "unmeasurable": true }))),
        None
    );
    // Other ROMs keep their file size.
    assert_eq!(size(rom()), Some(3_145_728));
}

#[test]
fn does_not_share_objects_with_the_library_records() {
    let steam = steam();
    let mut offered = host_offer(std::slice::from_ref(&steam), None).remove(0);
    offered.metadata.genres = Some(vec!["changed".to_string()]);
    assert_eq!(steam.metadata.genres, None);
}

// --- sanitizeHostGame ---

#[test]
fn drops_entries_without_an_id_title_or_known_source() {
    assert_eq!(sanitize_host_game(&Value::Null), None);
    assert_eq!(
        sanitize_host_game(
            &json!({ "id": "a", "title": "A", "platformId": "pc", "externalId": "a", "source": "itch" })
        ),
        None
    );
    assert_eq!(
        sanitize_host_game(
            &json!({ "id": "a", "platformId": "pc", "externalId": "a", "source": "steam" })
        ),
        None
    );
}

#[test]
fn drops_ids_with_control_characters_or_an_absurd_length() {
    let received = |id: &str| {
        sanitize_host_game(
            &json!({ "title": "A", "platformId": "pc", "externalId": "a", "source": "steam", "id": id }),
        )
    };
    assert_eq!(received("steam:1\n2"), None);
    assert_eq!(received("steam:\u{7f}"), None);
    assert_eq!(received(&format!("steam:{}", "9".repeat(600))), None);
    assert_eq!(received("steam:1").unwrap().id, "steam:1");
}

#[test]
fn keeps_only_well_typed_metadata_and_known_media_kinds() {
    let g = sanitize_host_game(&json!({
        "id": "steam:1",
        "source": "steam",
        "externalId": "1",
        "platformId": "steam",
        "title": "One",
        "metadata": {
            "genres": "Action",
            "tags": ["a", 3],
            "rating": "high",
            "links": { "store": "javascript:x" }
        },
        "mediaKinds": ["cover", "cover", "../etc", "video", "screenshot3"]
    }))
    .unwrap();
    assert_eq!(value(&g.metadata), json!({ "tags": ["a"] }));
    assert_eq!(g.media_kinds, ["cover", "screenshot3"]);
}

#[test]
fn titles_an_older_hosts_trimmed_xbox_image_by_the_game_so_recompilations_match_it_here() {
    let g = sanitize_host_game(&json!({
        "id": "rom:xbox:1",
        "source": "rom",
        "externalId": "xbox/007 - From Russia with Love (USA).xiso.iso",
        "platformId": "xbox",
        "title": "007 - From Russia with Love.xiso",
        "sortTitle": "007 from russia with love xiso"
    }))
    .unwrap();
    assert_eq!(g.title, "007 - From Russia with Love");
    assert_eq!(g.sort_title, "007 from russia with love");
    let key = title_key_of("xbox", "007: From Russia with Love");
    let catalog: IndexMap<String, RecompTitle> = IndexMap::from([(
        key.clone(),
        serde_json::from_value(json!({
            "key": key,
            "game": "007: From Russia with Love",
            "systemId": "xbox",
            "console": "xbox",
            "entries": ["id:bond"]
        }))
        .unwrap(),
    )]);
    let matchable = MatchableGame {
        source: g.source,
        platform_id: &g.platform_id,
        title: &g.title,
        user: None,
        rom_path: None,
        extra: None,
    };
    let index = build_title_index(&catalog);
    assert_eq!(
        match_game_to_title(&matchable, &catalog, &index)
            .unwrap()
            .game,
        "007: From Russia with Love"
    );
    // A clean title keeps the host's sort title; a PC game's name is never touched.
    let clean = sanitize_host_game(&json!({
        "id": "rom:xbox:2",
        "source": "rom",
        "externalId": "xbox/Halo.iso",
        "platformId": "xbox",
        "title": "Halo",
        "sortTitle": "halo 1"
    }));
    assert_eq!(clean.unwrap().sort_title, "halo 1");
    let tool = sanitize_host_game(&json!({
        "id": "steam:1",
        "source": "steam",
        "externalId": "1",
        "platformId": "steam",
        "title": "Tool.xiso"
    }));
    assert_eq!(tool.unwrap().title, "Tool.xiso");
}

// --- buildRemoteLibrary ---

#[test]
fn turns_host_only_games_into_remote_games_with_remote_media() {
    let portal = game(json!({
        "id": "steam:620",
        "source": "steam",
        "title": "Portal 2",
        "media": { "cover": "x", "logo": "y", "screenshots": ["s"] },
        "favorite": true,
        "playtimeMinutes": 600
    }));
    let lib = build_remote_library(
        &[],
        &[host("h1", "Living Room PC", offer_of(&[portal]))],
        now(),
    );
    assert_eq!(lib.updated_at, NOW);
    assert!(lib.also_on_host.is_empty());
    assert_eq!(lib.games.len(), 1);
    let remote = value(&lib.games[0]);
    assert_matches(
        &remote,
        &json!({
            "id": "remote:h1:steam:620",
            "source": "steam",
            "platformId": "steam",
            "installed": false,
            "owned": false,
            // The host's favourite (the favourites sync); its play time stays the host's.
            "favorite": true,
            "playtimeMinutes": 0,
            "launch": { "kind": "uri", "uri": "" },
            "tracking": { "mode": "none" },
            "user": {},
            "remote": {
                "hostId": "h1",
                "hostName": "Living Room PC",
                "hostGameId": "steam:620",
                "streamable": true,
                "downloadable": false
            }
        }),
    );
    assert_eq!(
        remote["media"],
        json!({
            "cover": "media://remote/h1/steam%3A620/cover",
            "logo": "media://remote/h1/steam%3A620/logo",
            "screenshots": ["media://remote/h1/steam%3A620/screenshot0"]
        })
    );
}

#[test]
fn keeps_the_client_copy_of_a_game_with_the_same_id() {
    let mine = [game(
        json!({ "id": "steam:620", "source": "steam", "title": "Portal 2" }),
    )];
    let lib = build_remote_library(&mine, &[host("h1", "Den", offer_of(&mine))], now());
    assert_eq!(lib.games, []);
    assert_eq!(
        value(&lib.also_on_host["steam:620"]),
        json!([{
            "hostId": "h1",
            "hostName": "Den",
            "hostGameId": "steam:620",
            "streamable": true,
            "downloadable": false
        }])
    );
}

#[test]
fn matches_pc_games_across_stores_by_title_when_release_years_agree() {
    let client = [
        game(json!({
            "id": "gog:1",
            "source": "gog",
            "title": "The Witcher 3: Wild Hunt",
            "metadata": { "releaseDate": "2015-05-19" }
        })),
        game(json!({ "id": "epic:w3", "source": "epic", "title": "Witcher 3 Wild Hunt" })),
        game(json!({
            "id": "gog:doom", "source": "gog", "title": "DOOM", "metadata": { "releaseDate": "1993" }
        })),
    ];
    let host_games = [
        game(json!({
            "id": "steam:292030",
            "source": "steam",
            "title": "The Witcher® 3: Wild Hunt",
            "metadata": { "releaseDate": "2016" }
        })),
        game(json!({
            "id": "steam:2", "source": "steam", "title": "Doom", "metadata": { "releaseDate": "2016" }
        })),
    ];
    let lib = build_remote_library(&client, &[host("h", "H", offer_of(&host_games))], now());
    assert_eq!(lib.also_on_host["gog:1"][0].host_game_id, "steam:292030");
    assert_eq!(lib.also_on_host["epic:w3"][0].host_game_id, "steam:292030");
    // Doom (1993) and Doom (2016) are different games.
    assert_eq!(ids(&lib.games), ["remote:h:steam:2"]);
}

#[test]
fn never_matches_two_products_from_one_store_by_title_even_without_years() {
    let mine = game(json!({ "id": "steam:379720", "source": "steam", "title": "DOOM" }));
    let host_games = [
        game(json!({ "id": "steam:2280", "source": "steam", "title": "Doom" })),
        game(json!({ "id": "steam:9", "source": "steam", "title": "Doom" })),
    ];
    let lib = build_remote_library(&[mine], &[host("h", "H", offer_of(&host_games))], now());
    assert!(lib.also_on_host.is_empty());
    // Nor do two such products on one host fold into one card.
    assert_eq!(ids(&lib.games), ["remote:h:steam:2280", "remote:h:steam:9"]);
}

#[test]
fn skips_hosts_whose_id_would_not_parse_back_out_of_a_remote_id() {
    let offer = offer_of(&[game(
        json!({ "id": "steam:1", "source": "steam", "title": "One" }),
    )]);
    let lib = build_remote_library(
        &[],
        &[
            host("a:b", "A", offer.clone()),
            host("", "B", offer.clone()),
            host("ok-1.x_y", "C", offer),
        ],
        now(),
    );
    assert_eq!(ids(&lib.games), ["remote:ok-1.x_y:steam:1"]);
}

#[test]
fn matches_by_the_user_title_too() {
    let mine = game(json!({
        "id": "xbox:abc",
        "source": "xbox",
        "title": "HaloMCC",
        "user": { "titleOverride": "Halo MCC" }
    }));
    let theirs = game(json!({ "id": "steam:976730", "source": "steam", "title": "Halo MCC" }));
    let lib = build_remote_library(&[mine], &[host("h", "H", offer_of(&[theirs]))], now());
    assert_eq!(lib.games, []);
    assert_eq!(lib.also_on_host.keys().collect::<Vec<_>>(), ["xbox:abc"]);
}

#[test]
fn never_matches_a_pc_game_with_a_rom_of_the_same_title() {
    let mine = game(json!({ "id": "rom:snes:1", "source": "rom", "title": "Doom" }));
    let theirs = game(json!({ "id": "steam:2280", "source": "steam", "title": "Doom" }));
    let lib = build_remote_library(&[mine], &[host("h", "H", offer_of(&[theirs]))], now());
    assert_eq!(lib.games.len(), 1);
}

#[test]
fn matches_roms_on_the_same_system_by_path_or_file_name_and_offers_the_rest_for_download() {
    let mine = [
        game(json!({
            "id": "rom:snes:aaa",
            "source": "rom",
            "title": "Super Metroid",
            "externalId": "SNES/super metroid (usa).sfc"
        })),
        game(json!({
            "id": "rom:snes:bbb", "source": "rom", "title": "Chrono Trigger", "externalId": "snes/CT.sfc"
        })),
        game(json!({
            "id": "rom:genesis:c",
            "source": "rom",
            "title": "Sonic",
            "platformId": "genesis",
            "externalId": "genesis/s.md"
        })),
    ];
    let host_games = [
        game(json!({
            "id": "rom:snes:h1",
            "source": "rom",
            "title": "Super Metroid (Japan)",
            "externalId": "snes/Super Metroid (USA).sfc"
        })),
        game(json!({
            "id": "rom:snes:h2",
            "source": "rom",
            "title": "Chrono Trigger",
            "externalId": "snes/Chrono Trigger (USA).sfc"
        })),
        game(json!({
            "id": "rom:snes:h3", "source": "rom", "title": "Sonic", "externalId": "snes/Sonic.sfc"
        })),
    ];
    let options = HostOfferOptions {
        rom_set_size: Some(Arc::new(|_: &Game| Some(4_000_000))),
        ..Default::default()
    };
    let offer: Vec<Value> = host_offer(&host_games, options).iter().map(value).collect();
    let lib = build_remote_library(&mine, &[host("h", "H", offer)], now());
    assert_eq!(
        lib.also_on_host["rom:snes:aaa"][0].host_game_id,
        "rom:snes:h1"
    );
    // The same title in another file ("CT.sfc" here, "Chrono Trigger (USA).sfc" there) is not taken for this PC's.
    assert_eq!(lib.also_on_host.get("rom:snes:bbb"), None);
    assert_eq!(lib.also_on_host.get("rom:genesis:c"), None);
    assert_eq!(
        ids(&lib.games),
        ["remote:h:rom:snes:h2", "remote:h:rom:snes:h3"]
    );
    assert_matches(
        &value(&lib.games[1]),
        &json!({
            "id": "remote:h:rom:snes:h3",
            "platformId": "snes",
            "externalId": "snes/Sonic.sfc",
            "remote": { "downloadable": true, "streamable": true, "sizeBytes": 4_000_000 }
        }),
    );
}

#[test]
fn offers_a_game_added_by_its_exe_without_its_path() {
    let exe = game(json!({
        "id": "manual:c:/users/jeremy/games/foo/foo.exe",
        "source": "manual",
        "title": "Foo",
        "externalId": "c:\\users\\jeremy\\games\\foo\\foo.exe"
    }));
    let offered = host_offer(std::slice::from_ref(&exe), None).remove(0);
    let sent = value(&offered).to_string().to_lowercase();
    for part in ["users", "jeremy", "foo.exe"] {
        assert!(!sent.contains(part), "{part} in {sent}");
    }
    assert_eq!(offered.id, offered_id(&exe));
    assert!(offered.id.starts_with("manual:"));
}

#[test]
fn names_a_game_folder_by_its_folder_every_ps4_dump_is_eboot_bin_and_a_disc_set_by_its_game() {
    for (external_id, stem) in [
        (
            "ps4/Bloodborne [CUSA00900]/eboot.bin",
            "bloodborne [cusa00900]",
        ),
        (
            "ps4/Days Gone [CUSA08966]/eboot.bin",
            "days gone [cusa08966]",
        ),
        (
            "psx/Final Fantasy VII (USA) (Disc 1).cue",
            "final fantasy vii (usa)",
        ),
        ("psx/Final Fantasy VII (USA).m3u", "final fantasy vii (usa)"),
        ("snes/Chrono Trigger (USA).sfc", "chrono trigger (usa)"),
        // A ROM sorted into a sub-folder keeps its own name, even a generic one; a dump's eboot.bin still takes its
        // folder's.
        ("ps2/Favorites 1/Game.iso", "game"),
        ("ps2/Favorites 1/Main.iso", "main"),
        ("ps4/Favorites/Bloodborne/EBOOT.BIN", "bloodborne"),
        // Folder-per-game launchers are still named by their folder.
        ("dos/Doom/GAME.BAT", "doom"),
        ("pc/Favorites/Half-Life/start.lnk", "half-life"),
        ("xbox/Halo/default.xbe", "halo"),
    ] {
        assert_eq!(rom_stem(external_id), stem, "{external_id}");
    }
    // A trimmed Xbox image is its full dump's game.
    assert_eq!(
        rom_stem("xbox/Halo (USA).xiso.iso"),
        rom_stem("xbox/Halo (USA).iso")
    );
}

#[test]
fn shows_each_of_a_hosts_regional_releases_of_a_rom_and_one_rom_in_two_formats_once() {
    let rom = |id: &str, external_id: &str| {
        game(json!({
            "id": id, "source": "rom", "title": "Chrono Trigger", "externalId": external_id
        }))
    };
    let offer = offer_of(&[
        rom("rom:snes:us", "snes/Chrono Trigger (USA).sfc"),
        rom("rom:snes:jp", "snes/Chrono Trigger (Japan).sfc"),
        rom("rom:snes:us2", "snes/Chrono Trigger (USA).smc"),
    ]);
    let lib = build_remote_library(&[], &[host("h", "H", offer)], now());
    assert_eq!(
        ids(&lib.games),
        ["remote:h:rom:snes:us", "remote:h:rom:snes:jp"]
    );
}

#[test]
fn shows_a_game_two_hosts_have_once_from_the_first_host_by_name_and_lists_both_hosts() {
    let portal = game(json!({ "id": "steam:620", "source": "steam", "title": "Portal 2" }));
    let portal_gog = game(json!({ "id": "gog:p2", "source": "gog", "title": "Portal 2" }));
    let lib = build_remote_library(
        &[],
        &[
            host("z", "Office", offer_of(std::slice::from_ref(&portal_gog))),
            host("a", "den", offer_of(&[portal, portal_gog])),
        ],
        now(),
    );
    assert_eq!(ids(&lib.games), ["remote:a:steam:620"]);
    // The den lists two copies: the host is listed once.
    let listed: Vec<(&str, &str)> = lib.also_on_host["remote:a:steam:620"]
        .iter()
        .map(|i| (i.host_id.as_str(), i.host_game_id.as_str()))
        .collect();
    assert_eq!(listed, [("a", "steam:620"), ("z", "gog:p2")]);
}

// Not in the TS tests: `localeCompare` itself is what they relied on. The order is what Node gives.
#[test]
fn orders_the_hosts_by_name_as_locale_compare_does() {
    let offer = offer_of(&[game(
        json!({ "id": "steam:1", "source": "steam", "title": "One" }),
    )]);
    // Case and accents do not count: "Straße" and "strasse", "Éric" and "eric" go by their ids.
    let names = [
        ("k", "Zed"),
        ("j", "Straße"),
        ("i", "strasse"),
        ("g", "eric"),
        ("h", "Éric"),
        ("f", "den-2"),
        ("e", "Den_1"),
        ("d", "den 3"),
        ("c", "ábc"),
        ("b", "2nd PC"),
        ("a", "10th PC"),
    ];
    let hosts: Vec<HostOfferInput> = names
        .iter()
        .map(|(id, name)| host(id, name, offer.clone()))
        .collect();
    let lib = build_remote_library(&[], &hosts, now());
    assert_eq!(ids(&lib.games), ["remote:a:steam:1"]);
    let listed: Vec<&str> = lib.also_on_host["remote:a:steam:1"]
        .iter()
        .map(|i| i.host_id.as_str())
        .collect();
    assert_eq!(
        listed,
        ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k"]
    );
}

#[test]
fn lists_a_host_once_for_a_local_game_it_has_twice_and_skips_repeated_entries_and_hosts() {
    let mine = game(json!({ "id": "steam:620", "source": "steam", "title": "Portal 2" }));
    let offer = offer_of(&[
        mine.clone(),
        game(json!({ "id": "gog:p2", "source": "gog", "title": "Portal 2" })),
        mine.clone(),
    ]);
    let h = host("h", "H", offer);
    let lib = build_remote_library(&[mine], &[h.clone(), h], now());
    assert_eq!(lib.also_on_host["steam:620"].len(), 1);
}

#[test]
fn ignores_broken_host_entries() {
    let one = offer_of(&[game(
        json!({ "id": "steam:1", "source": "steam", "title": "One" }),
    )])
    .remove(0);
    let games = vec![Value::Null, json!(42), json!({ "id": "x" }), one];
    let lib = build_remote_library(&[], &[host("h", "H", games)], now());
    assert_eq!(ids(&lib.games), ["remote:h:steam:1"]);
}

// --- ids and urls ---

#[test]
fn round_trips_remote_ids_whose_host_game_id_has_colons() {
    let parsed = |host_id: &str, host_game_id: &str| {
        Some(RemoteGameId {
            host_id: host_id.to_string(),
            host_game_id: host_game_id.to_string(),
        })
    };
    assert_eq!(
        parse_remote_game_id("remote:h1:rom:snes:abc"),
        parsed("h1", "rom:snes:abc")
    );
    assert_eq!(parse_remote_game_id("steam:620"), None);
    assert_eq!(parse_remote_game_id("remote:h1:a\nb"), parsed("h1", "a\nb"));
}

#[test]
fn encodes_the_host_game_id_in_media_urls() {
    assert_eq!(
        remote_media_url("h1", "rom:snes:a/b", "cover", None),
        "media://remote/h1/rom%3Asnes%3Aa%2Fb/cover"
    );
}

#[test]
fn carries_the_revision_of_the_hosts_images_so_an_image_the_host_replaced_has_another_url_here() {
    // The host's SSX on the PlayStation 3: first with the cover of the game of 2000, then matched again.
    let ssx = |cover_written_at: i64| {
        let game = game(json!({
            "id": "rom:ps3:ssx",
            "source": "rom",
            "title": "SSX",
            "platformId": "ps3",
            "media": {
                "cover": format!("media://cache/rom_ps3_ssx/cover.png?v={cover_written_at}"),
                "hero": "media://cache/rom_ps3_ssx/hero.jpg",
                "screenshots": ["media://cache/rom_ps3_ssx/screenshot-0.jpg?v=1700000000001"]
            },
            "user": { "customMedia": { "logo": "media://cache/rom_ps3_ssx/custom-logo.png?v=5" } }
        }));
        offer_of(&[game]).remove(0)
    };
    let before = ssx(1_700_000_000_000);
    assert_eq!(
        before["mediaRevs"],
        json!({ "cover": "1700000000000", "logo": "5", "screenshot0": "1700000000001" })
    );
    let media = |offer: Value| -> Value {
        value(&build_remote_library(&[], &[host("h1", "Host", vec![offer])], None).games[0].media)
    };
    assert_eq!(
        media(before.clone()),
        json!({
            "cover": "media://remote/h1/rom%3Aps3%3Assx/cover?v=1700000000000",
            "hero": "media://remote/h1/rom%3Aps3%3Assx/hero",
            "logo": "media://remote/h1/rom%3Aps3%3Assx/logo?v=5",
            "screenshots": ["media://remote/h1/rom%3Aps3%3Assx/screenshot0?v=1700000000001"]
        })
    );
    assert_eq!(
        media(ssx(1_800_000_000_000))["cover"],
        "media://remote/h1/rom%3Aps3%3Assx/cover?v=1800000000000"
    );
    // An older host sends none: the urls are as they were.
    let older = without(before.clone(), "mediaRevs");
    assert_eq!(
        media(older)["cover"],
        "media://remote/h1/rom%3Aps3%3Assx/cover"
    );
    // Only a plain revision of a kind the host offers is taken from the network.
    let hostile = sanitize_host_game(&with(
        before,
        json!({ "mediaRevs": {
            "cover": "1&x=../..", "hero": 12, "logo": "7", "icon": "9", "screenshot0": "a".repeat(25)
        } }),
    ))
    .unwrap();
    assert_eq!(value(hostile.media_revs), json!({ "logo": "7" }));
}

#[test]
fn tells_a_cached_file_of_the_revision_asked_for_from_an_earlier_one_served_in_its_place() {
    let dir = "C:\\data\\media-cache\\h1\\";
    let file = |name: &str| format!("{dir}{name}");
    let new = Some("1800000000000");
    assert!(is_media_revision(
        &file("abc-cover.v1800000000000.png"),
        new
    ));
    assert!(is_media_revision(
        "/data/media-cache/h1/abc-cover.v18.jpg",
        Some("18")
    ));
    // An earlier revision's file, or the unversioned one of an older host, standing in for the new one.
    assert!(!is_media_revision(
        &file("abc-cover.v1700000000000.png"),
        new
    ));
    assert!(!is_media_revision(&file("abc-cover.png"), new));
    assert!(!is_media_revision(
        "/data/h1/abc-cover.v180.png",
        Some("18")
    ));
    // No revision asked for (an older host), or not a usable one: the file there is the one.
    assert!(is_media_revision(&file("abc-cover.png"), None));
    assert!(is_media_revision(&file("abc-cover.png"), Some("../x")));
}

// --- metadata shared with clients ---

#[test]
fn shares_what_describes_the_game_never_what_is_about_the_host() {
    let sent = offer_of(&[game(json!({
        "id": "steam:620",
        "source": "steam",
        "title": "Portal 2",
        "metadata": {
            "description": "Portals.",
            "hltb": { "main": 8, "extra": 14, "completionist": 22 },
            "localPlayers": { "max": 2, "coop": true },
            "reviewScore": { "source": "steam", "score": 98, "label": "Overwhelmingly Positive" },
            "steamTags": { "tags": ["Puzzle", "Co-op"] },
            "achievements": { "unlocked": 50, "total": 51, "updatedAt": "x" },
            "currentPlayers": { "count": 3000, "updatedAt": "x" },
            "nameMatchRules": 2,
            "rematch": "igdb",
            "rematchTried": { "at": "x", "count": 1 },
            "steamScreenshots": {
                "items": [{
                    "thumbnail": "https://shared.steamstatic.com/a.jpg",
                    "full": "https://shared.steamstatic.com/b.jpg",
                    "local": "media://cache/x/y.jpg"
                }],
                "updatedAt": "x"
            }
        }
    }))])
    .remove(0);
    let metadata = &sent["metadata"];
    assert_eq!(metadata.get("achievements"), None);
    assert_eq!(metadata.get("currentPlayers"), None);
    assert_eq!(metadata.get("nameMatchRules"), None);
    // This PC's pending re-match is not the client's: there it would force a scrape of the client's own copy.
    assert_eq!(metadata.get("rematch"), None);
    assert_eq!(metadata.get("rematchTried"), None);
    assert_eq!(
        metadata["steamScreenshots"]["items"][0],
        json!({
            "thumbnail": "https://shared.steamstatic.com/a.jpg",
            "full": "https://shared.steamstatic.com/b.jpg"
        })
    );
    // The client keeps it all, checked field by field.
    let kept = sanitize_host_game(&sent).unwrap().metadata;
    assert_matches(
        &value(&kept),
        &json!({
            "description": "Portals.",
            "hltb": { "main": 8, "extra": 14, "completionist": 22 },
            "localPlayers": { "max": 2, "coop": true },
            "reviewScore": { "source": "steam", "score": 98, "label": "Overwhelmingly Positive" },
            "steamTags": { "tags": ["Puzzle", "Co-op"] }
        }),
    );
    assert_eq!(kept.steam_screenshots.unwrap().items.len(), 1);
}

#[test]
fn keeps_a_game_mag_ratings_scores_source_the_card_shows_final_score_not_its_marker() {
    let kept = sanitize_host_game(&json!({
        "id": "rom:snes:smw",
        "source": "rom",
        "title": "Super Mario World",
        "platformId": "snes",
        "externalId": "snes/smw.sfc",
        "metadata": {
            "reviewScore": { "source": "gmr", "score": 96, "count": 18, "gmrAt": "2026-10-01T00:00:00.000Z" }
        }
    }))
    .unwrap()
    .metadata
    .review_score
    .unwrap();
    assert_matches(
        &value(&kept),
        &json!({ "source": "gmr", "score": 96, "count": 18 }),
    );
    assert_eq!(kept.gmr_at, None);
}

#[test]
fn drops_what_a_broken_or_hostile_host_sends_in_the_wrong_shape() {
    let kept = sanitize_host_game(&json!({
        "id": "steam:1",
        "source": "steam",
        "title": "X",
        "platformId": "steam",
        "externalId": "1",
        "metadata": {
            "hltb": { "main": "eight", "extra": -3 },
            "reviewScore": { "score": "great" },
            "steamScreenshots": { "items": [{ "thumbnail": "javascript:alert(1)", "full": "https://a" }] },
            "steamTags": { "tags": "Puzzle" }
        }
    }))
    .unwrap()
    .metadata;
    assert_eq!(kept.hltb, None);
    assert_eq!(kept.review_score, None);
    assert_eq!(kept.steam_screenshots, None);
    assert_eq!(kept.steam_tags, None);
}

// --- the host's Workshop answer ---

/// A host's `steamTags` as this PC keeps them (null: none).
fn received_tags(steam_tags: Value) -> Value {
    let game = sanitize_host_game(&json!({
        "id": "steam:1",
        "source": "steam",
        "title": "X",
        "platformId": "steam",
        "externalId": "1",
        "metadata": { "steamTags": steam_tags }
    }));
    value(game.unwrap().metadata.steam_tags)
}

#[test]
fn comes_with_the_tags_and_alone_when_the_host_has_no_tags() {
    for kept in [
        json!({ "tags": ["A"], "workshop": true }),
        json!({ "tags": [], "workshop": false }),
        json!({ "tags": ["A"] }),
    ] {
        assert_eq!(received_tags(kept.clone()), kept);
    }
    assert_eq!(
        received_tags(json!({ "tags": [], "workshop": "yes" })),
        Value::Null
    );
}

#[test]
fn lays_this_pcs_own_answer_over_a_host_only_card_only_when_the_host_sent_none() {
    let card = |metadata: Value| {
        game(json!({
            "id": "remote:h:steam:1",
            "source": "steam",
            "title": "X",
            "metadata": metadata,
            "remote": {
                "hostId": "h", "hostName": "H", "hostGameId": "steam:1", "streamable": true, "downloadable": false
            }
        }))
    };
    let tags_with = |card: Game, workshop: bool| {
        value(
            with_remote_workshop(card, Some(workshop))
                .metadata
                .steam_tags,
        )
    };
    assert_eq!(
        tags_with(card(json!({})), true),
        json!({ "tags": [], "workshop": true })
    );
    assert_eq!(
        tags_with(card(json!({ "steamTags": { "tags": ["A"] } })), true),
        json!({ "tags": ["A"], "workshop": true })
    );
    // The host's own answer wins.
    assert_eq!(
        tags_with(
            card(json!({ "steamTags": { "tags": [], "workshop": false } })),
            true
        )["workshop"],
        false
    );
    let unasked = card(json!({}));
    assert_eq!(with_remote_workshop(unasked.clone(), None), unasked);
    // Not a host's card: untouched.
    let local = Game {
        remote: None,
        ..unasked
    };
    assert_eq!(with_remote_workshop(local.clone(), Some(true)), local);
}

// --- the host's controls ---

fn received_controls(controls: Value) -> Value {
    received_tags(json!({ "tags": ["A"], "controls": controls }))["controls"].clone()
}

#[test]
fn keeps_touch_when_the_host_says_it_is_supported() {
    let controls = json!({ "controller": "full", "vr": null, "touch": "supported" });
    assert_eq!(received_controls(controls.clone()), controls);
}

#[test]
fn drops_an_unknown_or_missing_touch_value() {
    // (Equal: there is no `touch` key at all.)
    let kept = json!({ "controller": "full", "vr": null });
    assert_eq!(
        received_controls(json!({ "controller": "full", "vr": null, "touch": "bogus" })),
        kept
    );
    assert_eq!(received_controls(kept.clone()), kept);
}

#[test]
fn keeps_full_mouse_and_keyboard_support_and_drops_an_unknown_keyboard_value() {
    let controls = json!({ "controller": "full", "vr": "supported", "keyboard": "full" });
    assert_eq!(received_controls(controls.clone()), controls);
    assert_eq!(
        received_controls(json!({ "controller": "full", "vr": null, "keyboard": true })),
        json!({ "controller": "full", "vr": null })
    );
}

// --- the host's achievement counts ---

fn counted() -> Game {
    game(json!({
        "id": "steam:620",
        "source": "steam",
        "title": "Portal 2",
        "metadata": {
            "releaseDate": "2011-04-19",
            "achievements": { "unlocked": 12, "total": 51, "updatedAt": "2026-11-01T00:00:00.000Z" }
        }
    }))
}

#[test]
fn achievement_counts_are_offered_beside_the_metadata_never_in_it() {
    let entry = offer_of(&[counted()]).remove(0);
    assert_eq!(
        entry["achievements"],
        json!({ "unlocked": 12, "total": 51 })
    );
    assert_eq!(entry["metadata"].get("achievements"), None);
    // A game without achievements (or none counted yet) offers none.
    let plain = game(json!({ "id": "steam:1", "source": "steam", "title": "Plain" }));
    assert_eq!(offer_of(&[plain])[0].get("achievements"), None);
}

#[test]
fn achievement_counts_are_checked_when_received() {
    let entry = offer_of(&[counted()]).remove(0);
    let received = |achievements: Value| {
        let raw = with(entry.clone(), json!({ "achievements": achievements }));
        value(sanitize_host_game(&raw).unwrap().achievements)
    };
    assert_eq!(
        received(json!({ "unlocked": 12, "total": 51 })),
        json!({ "unlocked": 12, "total": 51 })
    );
    for bad in [
        json!({ "unlocked": 52, "total": 51 }),
        json!({ "unlocked": 0, "total": 0 }),
        json!({ "unlocked": -1, "total": 5 }),
        json!({ "unlocked": 1.5, "total": 5 }),
        json!({ "unlocked": "1", "total": 5 }),
        json!({ "unlocked": 1, "total": 1e9 }),
        json!("12/51"),
    ] {
        assert_eq!(received(bad.clone()), Value::Null, "{bad}");
    }
}

#[test]
fn achievement_counts_show_on_a_host_only_games_card_as_its_own_counts() {
    let lib = build_remote_library(
        &[],
        &[host("h1", "Living Room PC", offer_of(&[counted()]))],
        now(),
    );
    assert_eq!(
        value(&lib.games[0].metadata.achievements),
        json!({ "unlocked": 12, "total": 51, "updatedAt": NOW })
    );
}

#[test]
fn achievement_counts_never_reach_this_pcs_own_copy_of_the_game() {
    let mine = game(json!({ "id": "steam:620", "source": "steam", "title": "Portal 2" }));
    let lib = build_remote_library(
        &[mine],
        &[host("h1", "Living Room PC", offer_of(&[counted()]))],
        now(),
    );
    assert_eq!(lib.games, []);
    assert_eq!(lib.also_on_host["steam:620"].len(), 1);
    assert!(!value(&lib).to_string().contains("\"achievements\""));
}

// --- a recompilation's own card ---

#[test]
fn a_recompilations_own_card_is_offered_with_no_file_though_it_is_not_installed() {
    let offer = offer_of(&[game(json!({
        "id": "rom:n64:own",
        "source": "rom",
        "title": "Majora's Mask",
        "platformId": "n64",
        "installed": false,
        "launch": { "kind": "emulator", "systemId": "n64", "romPath": "" },
        "extra": { "recompOnly": "n64:majoras mask" }
    }))]);
    assert_eq!(offer.len(), 1);
    assert_matches(
        &offer[0],
        &json!({ "id": "rom:n64:own", "noRomFile": true }),
    );
    assert_eq!(offer[0].get("extra"), None);
    assert_eq!(offer[0].get("sizeBytes"), None);
}

// --- a recompilation card and a ROM of the same game ---

#[test]
fn a_recompilation_card_and_a_rom_fold_together_by_system_and_title_either_way_round() {
    let card = game(json!({
        "id": "rom:n64:own",
        "source": "rom",
        "title": "Majora's Mask",
        "platformId": "n64",
        "externalId": "Recompilations/n64:majoras mask",
        "installed": false
    }));
    let rom_of = game(json!({
        "id": "rom:n64:abc",
        "source": "rom",
        "title": "Majora's Mask",
        "platformId": "n64",
        "externalId": "n64/Majora's Mask (USA).z64"
    }));
    assert!(is_recomp_card(&card));
    assert!(!is_recomp_card(&rom_of));
    let matched = |mine: &Game, theirs: &Game| -> Option<Vec<String>> {
        local_matches(std::slice::from_ref(mine), &[as_host_game(theirs)])
            .get(&theirs.id)
            .map(|copies| copies.iter().map(|g| g.id.clone()).collect())
    };
    assert_eq!(matched(&rom_of, &card), Some(vec![rom_of.id.clone()]));
    assert_eq!(matched(&card, &rom_of), Some(vec![card.id.clone()]));
    // Another system's game of that title is another game.
    let other = changed(&rom_of, json!({ "id": "rom:snes:x", "platformId": "snes" }));
    assert_eq!(matched(&other, &card), None);
}

// --- when a host's game was last played ---

const PLAYED: &str = "2026-11-06T20:00:00.000Z";

fn hades(overrides: Value) -> Game {
    game(with(
        json!({ "id": "steam:1145360", "source": "steam", "title": "Hades", "lastPlayed": PLAYED }),
        overrides,
    ))
}

fn never_played() -> Game {
    Game {
        last_played: None,
        ..hades(json!({}))
    }
}

/// A host that sent its clock with its offer (an updated PlayOut), the two clocks agreeing.
fn host_of(games: Vec<Value>) -> HostOfferInput {
    HostOfferInput {
        skew_ms: Some(0.0),
        ..host("host-1", "Living Room", games)
    }
}

fn card_of(host: HostOfferInput) -> Game {
    build_remote_library(&[], &[host], now()).games.remove(0)
}

#[test]
fn last_played_shows_on_the_host_only_games_card_its_play_time_and_play_count_stay_the_hosts() {
    let offer = offer_of(&[hades(json!({ "playtimeMinutes": 90, "playCount": 4 }))]);
    assert_eq!(offer[0]["lastPlayed"], PLAYED);
    let card = card_of(host_of(offer));
    assert_eq!(card.last_played.as_deref(), Some(PLAYED));
    assert_eq!((card.playtime_minutes, card.play_count), (0, 0));
}

#[test]
fn last_played_stays_empty_for_a_game_the_host_never_played_and_for_a_host_that_sends_none() {
    let never = offer_of(&[never_played()]);
    // The offer then has no such field at all, as one from an older or switched-off host.
    assert_eq!(never[0].get("lastPlayed"), None);
    assert_eq!(sanitize_host_game(&never[0]).unwrap().last_played, None);
    assert_eq!(card_of(host_of(never)).last_played, None);
}

#[test]
fn last_played_is_checked_when_received_no_date_an_absurd_length_or_the_wrong_type_is_dropped() {
    let base = offer_of(&[hades(json!({}))]).remove(0);
    let received = |last_played: Value| {
        let raw = with(base.clone(), json!({ "lastPlayed": last_played }));
        sanitize_host_game(&raw).unwrap().last_played
    };
    assert_eq!(received(json!(PLAYED)).as_deref(), Some(PLAYED));
    for bad in [
        json!("soon"),
        json!(""),
        json!(12345),
        Value::Null,
        json!({ "at": PLAYED }),
        json!(format!("{PLAYED}{}", " ".repeat(40))),
    ] {
        assert_eq!(received(bad.clone()), None, "{bad}");
    }
}

#[test]
fn last_played_is_put_on_this_pcs_clock_and_dropped_when_more_than_a_day_ahead_of_it() {
    let now_ms = now().timestamp_millis();
    let here = |iso: &str, skew_ms: Option<f64>| last_played_here(Some(iso), now_ms, skew_ms);
    // The host's clock runs an hour ahead: what it calls 20:00 was 19:00 here.
    assert_eq!(
        here(PLAYED, Some(HOUR)).as_deref(),
        Some("2026-11-06T19:00:00.000Z")
    );
    // Below a second the difference is the request's own timing.
    assert_eq!(here(PLAYED, Some(400.0)).as_deref(), Some(PLAYED));
    assert_eq!(here(PLAYED, Some(f64::NAN)).as_deref(), Some(PLAYED));
    assert_eq!(last_played_here(None, now_ms, None), None);
    assert_eq!(here("2026-11-09T12:00:00.000Z", None), None);
    // Ahead of this PC's clock by less than that day (a wrong time zone, a date that was never on the host's clock):
    // taken as now, so it never outranks a game played on this PC after it.
    let soon = "2026-11-07T15:00:00.000Z";
    assert_eq!(here(soon, None).as_deref(), Some(NOW));
    assert_eq!(here(soon, Some(-HOUR)).as_deref(), Some(NOW));
    assert_eq!(here(NOW, None).as_deref(), Some(NOW));
    let ahead_card = card_of(host_of(offer_of(&[hades(json!({ "lastPlayed": soon }))])));
    assert_eq!(ahead_card.last_played.as_deref(), Some(NOW));
    // A day ahead on the host's clock, but that clock is two days ahead: yesterday here.
    assert_eq!(
        here("2026-11-08T12:00:00.000Z", Some(48.0 * HOUR)).as_deref(),
        Some("2026-11-06T12:00:00.000Z")
    );
    let an_hour_ahead = HostOfferInput {
        skew_ms: Some(HOUR),
        ..host_of(offer_of(&[hades(json!({}))]))
    };
    assert_eq!(
        card_of(an_hour_ahead).last_played.as_deref(),
        Some("2026-11-06T19:00:00.000Z")
    );
    let ahead = offer_of(&[hades(json!({ "lastPlayed": "2027-01-01T00:00:00.000Z" }))]);
    assert_eq!(card_of(host_of(ahead)).last_played, None);
}

#[test]
fn last_played_is_not_shown_from_a_host_that_sent_no_clock_an_older_playout_cannot_withhold_it() {
    let older = HostOfferInput {
        skew_ms: None,
        ..host_of(offer_of(&[hades(json!({}))]))
    };
    assert_eq!(card_of(older.clone()).last_played, None);
    // One card for two hosts: only the updated host's date counts, whichever comes first.
    let earlier = "2026-11-01T08:00:00.000Z";
    let updated = HostOfferInput {
        host_id: "host-2".to_string(),
        host_name: "Office".to_string(),
        ..host_of(offer_of(&[hades(json!({ "lastPlayed": earlier }))]))
    };
    for hosts in [
        [older.clone(), updated.clone()],
        [updated.clone(), older.clone()],
    ] {
        let lib = build_remote_library(&[], &hosts, now());
        assert_eq!(lib.games.len(), 1);
        assert_eq!(lib.games[0].last_played.as_deref(), Some(earlier));
    }
}

#[test]
fn last_played_is_the_latest_of_every_host_that_has_the_game_one_card() {
    let later = "2026-11-07T08:00:00.000Z";
    let named = |id: &str, name: &str, game: Game| HostOfferInput {
        host_id: id.to_string(),
        host_name: name.to_string(),
        ..host_of(offer_of(&[game]))
    };
    let lib = build_remote_library(
        &[],
        &[
            named("host-1", "Living Room", hades(json!({}))),
            named("host-2", "Office", hades(json!({ "lastPlayed": later }))),
            named("host-3", "Zed", never_played()),
        ],
        now(),
    );
    assert_eq!(ids(&lib.games), ["remote:host-1:steam:1145360"]);
    assert_eq!(lib.games[0].last_played.as_deref(), Some(later));
}

#[test]
fn last_played_never_changes_this_pcs_own_copy_the_play_time_sync_brings_its_sessions() {
    let mine = [Game {
        installed: false,
        owned: Some(true),
        ..never_played()
    }];
    let lib: RemoteLibrary =
        build_remote_library(&mine, &[host_of(offer_of(&[hades(json!({}))]))], now());
    assert_eq!(lib.games, []);
    assert_eq!(lib.also_on_host[&mine[0].id].len(), 1);
    assert_eq!(mine[0].last_played, None);
}

// --- the host's RetroAchievements hashes ---

const HASH: &str = "0123456789abcdef0123456789abcdef";

fn smw() -> Game {
    game(json!({
        "id": "rom:snes:smw",
        "source": "rom",
        "title": "Super Mario World",
        "externalId": "snes/Super Mario World (USA).sfc",
        "romPath": "D:\\ROMs\\snes\\Super Mario World (USA).sfc"
    }))
}

fn hashed(hash: Option<String>) -> Value {
    let options = HostOfferOptions {
        ra_hash: Some(Arc::new(move |_: &Game| hash.clone())),
        ..Default::default()
    };
    value(host_offer(&[smw()], options).remove(0))
}

#[test]
fn ra_hashes_are_offered_for_rom_files_the_host_hashed_and_reach_the_clients_host_only_game() {
    let entry = hashed(Some(HASH.to_uppercase()));
    assert_eq!(entry["raHash"], HASH);
    let lib = build_remote_library(&[], &[host("h1", "Den", vec![entry])], now());
    let remote = lib.games[0].remote.as_ref().unwrap();
    assert_eq!(remote.ra_hash.as_deref(), Some(HASH));
    // Nothing known (or no callback): none offered.
    assert_eq!(hashed(None).get("raHash"), None);
    assert_eq!(offer_of(&[smw()])[0].get("raHash"), None);
}

#[test]
fn ra_hashes_are_checked_when_received() {
    let entry = hashed(Some(HASH.to_string()));
    let received = |entry: &Value, ra_hash: Value| {
        let raw = with(entry.clone(), json!({ "raHash": ra_hash }));
        sanitize_host_game(&raw).unwrap().ra_hash
    };
    assert_eq!(received(&entry, json!(HASH)).as_deref(), Some(HASH));
    assert_eq!(received(&entry, json!("not-a-hash")), None);
    assert_eq!(received(&entry, json!(format!("{HASH}0"))), None);
    assert_eq!(received(&entry, json!(42)), None);
    // Only ROMs carry one.
    let portal = game(json!({ "id": "steam:620", "source": "steam", "title": "Portal 2" }));
    assert_eq!(received(&offer_of(&[portal])[0], json!(HASH)), None);
}

// --- this PC's RetroAchievements answer for a host's ROM ---

fn host_rom(metadata: Value) -> Game {
    game(json!({
        "id": "remote:h1:rom:snes:smw",
        "source": "rom",
        "title": "Super Mario World",
        "metadata": with(
            json!({
                "achievements": { "unlocked": 1, "total": 96, "updatedAt": "" },
                "sources": { "igdb": "1" }
            }),
            metadata
        ),
        "remote": {
            "hostId": "h1",
            "hostName": "Den",
            "hostGameId": "rom:snes:smw",
            "streamable": true,
            "downloadable": true
        }
    }))
}

#[test]
fn replaces_the_hosts_counts_or_takes_them_off_for_a_rom_without_achievements() {
    // The answers as the TypeScript shapes them.
    let answer = |raw: Value| -> Option<RemoteRetroAnswer> { serde_json::from_value(raw).unwrap() };
    let counts = json!({ "raId": 228, "unlocked": 40, "total": 96, "updatedAt": "x" });
    let mine = with_remote_retro(host_rom(json!({})), answer(counts.clone()));
    assert_eq!(value(answer(counts.clone())), counts);
    assert_eq!(
        value(&mine.metadata.achievements),
        json!({ "unlocked": 40, "total": 96, "updatedAt": "x" })
    );
    assert_eq!(
        value(&mine.metadata.sources),
        json!({ "igdb": "1", "retroachievements": "228" })
    );
    let none = with_remote_retro(host_rom(json!({})), answer(json!({ "none": true })));
    assert_eq!(none.metadata.achievements, None);
    assert_eq!(none.metadata.sources.unwrap()["retroachievements"], "none");
}

#[test]
fn leaves_the_hosts_counts_without_an_answer_and_on_its_recompilations_counts() {
    let plain = host_rom(json!({}));
    assert_eq!(with_remote_retro(plain.clone(), None), plain);
    let recomp = host_rom(json!({ "sources": { "recomp-achievements": "github:x/y" } }));
    assert_eq!(
        with_remote_retro(recomp.clone(), Some(RemoteRetroAnswer::None { none: true })),
        recomp
    );
}
