// The loader's state is per test thread (platform_ids.rs), so the TS `afterEach` that pointed it back at the bundled
// table is not needed.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use playout_shared::types::Game;
use serde::Deserialize;
use serde_json::{json, Value};

use super::candidate_match::ConsoleYears;
use super::platform_ids::{
    configure_platform_ids, known_platform_keys, platform_id_for, platform_key_for_game,
    platform_name_for, platform_years_for, search_name_for, PlatformScraper,
};

const IGDB: PlatformScraper = PlatformScraper::Igdb;
const SCREENSCRAPER: PlatformScraper = PlatformScraper::Screenscraper;
const THEGAMESDB: PlatformScraper = PlatformScraper::Thegamesdb;

fn research(file: &str) -> String {
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../upstream/docs/research")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// A game with the given fields over a minimal one.
fn game(over: Value) -> Game {
    let mut value = json!({
        "id": "g",
        "source": "manual",
        "externalId": "g",
        "platformId": "pc",
        "title": "g",
        "sortTitle": "g",
        "installed": false,
        "launch": { "kind": "uri", "uri": "about:blank" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-11-02T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    for (key, v) in over.as_object().unwrap() {
        value[key] = v.clone();
    }
    serde_json::from_value(value).unwrap()
}

// --- platformIdFor ---

#[test]
fn finds_the_bundled_data_file_relative_to_the_module() {
    assert_eq!(platform_id_for(IGDB, "snes"), Some(19));
    assert_eq!(platform_id_for(SCREENSCRAPER, "snes"), Some(4));
    assert_eq!(platform_id_for(THEGAMESDB, "snes"), Some(6));
    assert_eq!(platform_id_for(IGDB, "pc"), Some(6));
    assert_eq!(platform_id_for(SCREENSCRAPER, "pc"), Some(138));
    assert_eq!(platform_id_for(THEGAMESDB, "pc"), Some(1));
}

#[test]
fn agrees_with_the_research_table_for_every_key_it_lists() {
    #[derive(Deserialize)]
    struct Ids {
        igdb: i64,
        screenscraper: i64,
        thegamesdb: i64,
    }
    let research: IndexMap<String, Ids> =
        serde_json::from_str(&research("platform-ids.json")).unwrap();
    assert!(research.len() >= 42);
    for (key, ids) in &research {
        assert_eq!(platform_id_for(IGDB, key), Some(ids.igdb), "igdb {key}");
        assert_eq!(
            platform_id_for(SCREENSCRAPER, key),
            Some(ids.screenscraper),
            "screenscraper {key}"
        );
        assert_eq!(
            platform_id_for(THEGAMESDB, key),
            Some(ids.thegamesdb),
            "thegamesdb {key}"
        );
    }
}

#[test]
fn covers_every_es_de_scraper_platform_and_resolves_es_de_folder_aliases() {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Entry {
        screenscraper_id: Option<i64>,
        thegamesdb_id: Option<i64>,
        systems: Vec<String>,
    }
    let esde: IndexMap<String, Entry> =
        serde_json::from_str(&research("esde-scraper-platforms.json")).unwrap();
    let keys: HashSet<String> = known_platform_keys().into_iter().collect();
    for (key, entry) in &esde {
        assert!(keys.contains(key), "missing key {key}");
        // 'pc' is PlayOut's Windows platform (138), not ES-DE's DOS-era "IBM PC" folder (135).
        if let Some(id) = entry.screenscraper_id.filter(|id| *id != 0 && key != "pc") {
            assert_eq!(platform_id_for(SCREENSCRAPER, key), Some(id), "{key}");
        }
        if let Some(id) = entry.thegamesdb_id.filter(|id| *id != 0) {
            assert_eq!(platform_id_for(THEGAMESDB, key), Some(id), "{key}");
        }
        for system in &entry.systems {
            assert!(keys.contains(system), "missing system alias {system}");
        }
    }
    assert_eq!(platform_id_for(IGDB, "sfc"), Some(19));
    assert_eq!(platform_id_for(SCREENSCRAPER, "megadrivejp"), Some(1));
    assert_eq!(platform_id_for(THEGAMESDB, "mame"), Some(23));
    assert_eq!(platform_id_for(IGDB, "3ds"), Some(37));
    assert_eq!(platform_name_for("n64").as_deref(), Some("Nintendo 64"));
}

#[test]
fn is_case_insensitive_and_returns_undefined_for_unknown_or_unmapped_keys() {
    assert_eq!(platform_id_for(IGDB, " SNES "), Some(19));
    assert_eq!(platform_id_for(IGDB, "not-a-platform"), None);
    assert_eq!(platform_id_for(THEGAMESDB, "adam"), None);
    assert_eq!(platform_id_for(SCREENSCRAPER, "flash"), None);
}

#[test]
fn reads_a_configured_directory_and_falls_back_to_the_bundled_table_when_it_has_no_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("platform-ids.json"),
        json!({ "Custom": { "igdb": 1234, "screenscraper": null, "thegamesdb": "x" } }).to_string(),
    )
    .unwrap();
    configure_platform_ids(dir.path());
    assert_eq!(platform_id_for(IGDB, "custom"), Some(1234));
    assert_eq!(platform_id_for(SCREENSCRAPER, "custom"), None);
    assert_eq!(platform_id_for(THEGAMESDB, "custom"), None);
    assert_eq!(platform_id_for(IGDB, "snes"), None);
    configure_platform_ids(dir.path().join("missing"));
    assert_eq!(platform_id_for(IGDB, "custom"), None);
    assert_eq!(platform_id_for(IGDB, "snes"), Some(19));
}

// --- platformKeyForGame ---

#[test]
fn uses_pc_for_store_and_manual_games_the_recorded_platform_key_or_the_system_id_for_roms() {
    let key = |over: Value| platform_key_for_game(&game(over));
    assert_eq!(
        key(json!({ "source": "steam", "platformId": "steam" })),
        "pc"
    );
    assert_eq!(key(json!({ "source": "manual", "platformId": "pc" })), "pc");
    assert_eq!(key(json!({ "source": "rom", "platformId": "sfc" })), "sfc");
    assert_eq!(
        key(json!({ "source": "rom", "platformId": "sfc", "extra": { "platformKey": "SNES" } })),
        "snes"
    );
    assert_eq!(
        key(json!({ "source": "rom", "platformId": "", "extra": {} })),
        "pc"
    );
}

// --- searchNameFor ---

#[test]
fn prefers_an_explicit_query_then_the_title_override_and_strips_rom_tags() {
    let titled = |title: &str| game(json!({ "title": title }));
    let smw = titled("Super Mario World (USA) [!]");
    assert_eq!(search_name_for(&smw, Some("  zelda ")), "zelda");
    assert_eq!(search_name_for(&smw, None), "Super Mario World");
    assert_eq!(
        search_name_for(&titled("Legend of Zelda, The (Europe)"), None),
        "The Legend of Zelda"
    );
    let portal = game(json!({ "title": "Portal 2", "user": { "titleOverride": "Portal II" } }));
    assert_eq!(search_name_for(&portal, None), "Portal II");
    assert_eq!(
        search_name_for(&titled("Half-Life™ 2"), None),
        "Half-Life 2"
    );
    assert_eq!(search_name_for(&titled("(USA)"), None), "(USA)");
}

// --- platformYearsFor ---

#[test]
fn gives_the_years_of_a_console_open_ended_for_one_that_still_has_new_games_none_for_a_computer() {
    let years = |from: i64, to: Option<i64>| Some(ConsoleYears { from, to });
    assert_eq!(platform_years_for("ps2"), years(2000, Some(2013)));
    assert_eq!(platform_years_for("PS3"), years(2006, Some(2017)));
    assert_eq!(platform_years_for("xbox360"), years(2005, Some(2018)));
    assert_eq!(platform_years_for("switch"), years(2017, None));
    assert_eq!(platform_years_for("gb"), years(1989, Some(2001)));
    assert_eq!(
        platform_years_for("megadrivejp"),
        platform_years_for("genesis")
    );
    for key in ["pc", "dos", "arcade", "unknownsys"] {
        assert_eq!(platform_years_for(key), None, "{key}");
    }
}
