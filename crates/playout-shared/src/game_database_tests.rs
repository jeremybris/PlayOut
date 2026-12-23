use regex::Regex;
use serde_json::{json, Value};

use crate::game_database::{
    encode_game_db_csv, fnv1a, game_db_metadata_of, game_db_row_of, game_db_row_problem,
    game_db_shard_path, parse_game_db_csv, GameDbRow, GAME_DB_COLUMNS, GAME_DB_RAW_BASE,
    GAME_DB_REPO, GAME_DB_REPO_URL,
};
use crate::types::Game;

fn row() -> GameDbRow {
    GameDbRow {
        key: "steam-427520".to_string(),
        title: "Factorio".to_string(),
        platform: "pc".to_string(),
        release_date: "2020-08-14".to_string(),
        genres: vec!["Simulation".to_string(), "Strategy".to_string()],
        tags: vec!["Automation".to_string(), "Base Building".to_string()],
        developers: vec!["Wube Software LTD.".to_string()],
        publishers: vec!["Wube Software LTD.".to_string()],
        local_players: None,
        steam_app_id: Some(427520.0),
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

/// The row's problem matches the pattern (the TS `toMatch`).
fn assert_problem(row: GameDbRow, pattern: &str) {
    let problem = game_db_row_problem(&row);
    assert!(
        problem
            .as_deref()
            .is_some_and(|p| Regex::new(pattern).expect("a pattern").is_match(p)),
        "{pattern}: {problem:?}"
    );
}

// where the game database lives

#[test]
fn is_the_database_branch_of_the_metadata_repository_never_its_main() {
    assert_eq!(GAME_DB_REPO.owner, "jeremybris");
    assert_eq!(GAME_DB_REPO.repo, "PlayOut-metadata");
    assert_eq!(GAME_DB_REPO.branch, "database");
    assert_eq!(
        GAME_DB_RAW_BASE,
        "https://raw.githubusercontent.com/jeremybris/PlayOut-metadata/database/"
    );
    assert_eq!(
        GAME_DB_REPO_URL,
        "https://github.com/jeremybris/PlayOut-metadata/tree/database"
    );
    // The two URLs are written out in Rust: they still follow GAME_DB_REPO.
    assert_eq!(
        GAME_DB_REPO_URL,
        format!(
            "https://github.com/{}/{}/tree/{}",
            GAME_DB_REPO.owner, GAME_DB_REPO.repo, GAME_DB_REPO.branch
        )
    );
    assert_eq!(
        GAME_DB_RAW_BASE,
        format!(
            "https://raw.githubusercontent.com/{}/{}/{}/",
            GAME_DB_REPO.owner, GAME_DB_REPO.repo, GAME_DB_REPO.branch
        )
    );
}

// game database CSV

#[test]
fn writes_the_header_and_rows_sorted_by_key_and_reads_them_back_unchanged() {
    let rows = vec![
        GameDbRow {
            key: "steam-620".to_string(),
            title: "Portal 2".to_string(),
            local_players: Some(2.0),
            steam_app_id: Some(620.0),
            ..row()
        },
        row(),
        // Commas, quotes and accents survive.
        GameDbRow {
            key: "gog-1207658924".to_string(),
            title: "Heroes of Might & Magic 3: \"Complete\", HD".to_string(),
            steam_app_id: None,
            ..row()
        },
    ];
    let csv = encode_game_db_csv(&rows);
    let lines: Vec<&str> = csv.split('\n').collect();
    assert_eq!(lines[0], GAME_DB_COLUMNS.join(","));
    assert!(lines[1]
        .starts_with("gog-1207658924,\"Heroes of Might & Magic 3: \"\"Complete\"\", HD\",pc"));
    assert_eq!(
        lines[2],
        "steam-427520,Factorio,pc,2020-08-14,Simulation|Strategy,Automation|Base Building,Wube Software LTD.,Wube Software LTD.,,427520"
    );
    // As JSON (the relay's payload) its numbers are whole, as JSON.stringify writes them.
    assert_eq!(
        serde_json::to_string(&rows[0]).expect("a row as JSON"),
        concat!(
            r#"{"key":"steam-620","title":"Portal 2","platform":"pc","releaseDate":"2020-08-14","#,
            r#""genres":["Simulation","Strategy"],"tags":["Automation","Base Building"],"#,
            r#""developers":["Wube Software LTD."],"publishers":["Wube Software LTD."],"#,
            r#""localPlayers":2,"steamAppId":620}"#
        )
    );
    let back = parse_game_db_csv(&csv);
    assert_eq!(
        back.keys().map(String::as_str).collect::<Vec<&str>>(),
        ["gog-1207658924", "steam-427520", "steam-620"]
    );
    for r in &rows {
        assert_eq!(back.get(&r.key), Some(r));
    }
}

#[test]
fn reads_columns_by_the_header_and_skips_rows_it_cannot_use() {
    let text = concat!(
        "\u{FEFF}title,key,platform,release_date,genres\r\n",
        "SSX 3,ps2-slus20772,ps2,2003-10-20,Sports\r\n",
        // Invalid: no facts, a formula, a bad date, a bad key.
        "Empty,ps2-empty,ps2,,\r\n",
        "=HYPERLINK(\"x\"),ps2-bad,ps2,2003,Sports\r\n",
        "Bad date,ps2-date,ps2,2003-13,Sports\r\n",
        "Bad key,PS2 SLUS,ps2,2003,Sports\r\n",
    );
    let rows = parse_game_db_csv(text);
    assert_eq!(
        rows.keys().map(String::as_str).collect::<Vec<&str>>(),
        ["ps2-slus20772"]
    );
    let ssx = rows.get("ps2-slus20772").expect("the row");
    assert_eq!(ssx.title, "SSX 3");
    assert_eq!(ssx.genres, ["Sports"]);
    assert!(ssx.tags.is_empty());
    assert_eq!(ssx.local_players, None);
    assert_eq!(ssx.steam_app_id, None);
}

#[test]
fn refuses_text_that_would_run_as_a_spreadsheet_formula_control_characters_and_the_list_separator()
{
    let titled = |title: &str| GameDbRow {
        title: title.to_string(),
        ..row()
    };
    assert_eq!(game_db_row_problem(&row()), None);
    assert_problem(titled("=cmd(\"/c calc\")"), "formula");
    assert_problem(titled("+1"), "formula");
    assert_problem(titled("@SUM(A1)"), "formula");
    assert_problem(titled("-1+1"), "formula");
    assert_eq!(game_db_row_problem(&titled("-ERROR-")), None);
    assert_problem(
        GameDbRow {
            developers: strings(&["A\nB"]),
            ..row()
        },
        "control",
    );
    assert_problem(
        GameDbRow {
            genres: strings(&["Action|RPG"]),
            ..row()
        },
        "contains",
    );
    assert_problem(
        GameDbRow {
            genres: strings(&["Action", "action"]),
            ..row()
        },
        "twice",
    );
    assert_problem(
        GameDbRow {
            local_players: Some(0.0),
            ..row()
        },
        "local players",
    );
    assert_problem(
        GameDbRow {
            local_players: Some(65.0),
            ..row()
        },
        "local players",
    );
    assert_problem(
        GameDbRow {
            release_date: String::new(),
            genres: Vec::new(),
            tags: Vec::new(),
            developers: Vec::new(),
            publishers: Vec::new(),
            ..row()
        },
        "no facts",
    );
}

#[test]
fn puts_a_key_in_a_fixed_shard_under_its_prefix() {
    assert_eq!(fnv1a(""), 0x811c9dc5);
    assert_eq!(fnv1a("a"), 0xe40c292c);
    let shard = Regex::new(r"^data/steam/(0\d|1[0-5])\.csv$").expect("a pattern");
    assert!(shard.is_match(&game_db_shard_path("steam-427520")));
    assert_eq!(
        game_db_shard_path("steam-427520"),
        game_db_shard_path("steam-427520")
    );
    assert!(game_db_shard_path("ps2-slus20772").starts_with("data/ps2/"));
    assert!(game_db_shard_path("rom-xbox-halo").starts_with("data/rom/"));
}

// games and rows

fn game(patch: Value) -> Game {
    let mut base = json!({
        "id": "steam:427520",
        "source": "steam",
        "externalId": "427520",
        "platformId": "steam",
        "title": "Factorio",
        "sortTitle": "factorio",
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {
            "releaseDate": "2020-08-14",
            "genres": ["Simulation", "Strategy", "simulation"],
            "developers": ["Wube Software LTD."],
            "publishers": ["Wube Software LTD."],
            "steamTags": { "tags": ["Automation", "Base Building"], "appId": 427520 },
            // Not facts of the database: never in a row.
            "reviewScore": { "source": "steam", "score": 98 },
            "hltb": { "main": 53.3 }
        },
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

#[test]
fn makes_a_game_s_row_from_its_stored_facts_only() {
    assert_eq!(game_db_row_of(&game(json!({}))), Some(row()));
    // A ROM: its system is the platform, its LaunchBox genres the genres.
    let rom = game_db_row_of(&game(json!({
        "id": "rom:ps2:x",
        "source": "rom",
        "externalId": "PS2/SSX 3 (USA).iso",
        "romPath": "C:/Roms/ps2/SSX 3 (USA).iso",
        "platformId": "ps2",
        "title": "SSX 3",
        "metadata": {
            "genres": ["Racing"],
            "launchboxGenres": { "genres": ["Sports"] },
            "localPlayers": { "max": 2 }
        }
    })))
    .expect("a row");
    assert_eq!(rom.key, "ps2-ssx-3");
    assert_eq!(rom.platform, "ps2");
    assert_eq!(rom.genres, ["Sports"]);
    assert_eq!(rom.local_players, Some(2.0));
    // Nothing worth a row.
    assert_eq!(game_db_row_of(&game(json!({ "metadata": {} }))), None);
}

#[test]
fn gives_a_row_back_as_metadata_a_rom_its_genres_as_its_launch_box_genres() {
    let now = "2026-11-24T00:00:00.000Z";
    let four_players = GameDbRow {
        local_players: Some(4.0),
        ..row()
    };
    assert_eq!(
        serde_json::to_value(game_db_metadata_of(&four_players, false, now))
            .expect("metadata as JSON"),
        json!({
            "sources": { "database": "steam-427520" },
            "releaseDate": "2020-08-14",
            "developers": ["Wube Software LTD."],
            "publishers": ["Wube Software LTD."],
            "genres": ["Simulation", "Strategy"],
            "steamTags": { "tags": ["Automation", "Base Building"], "appId": 427520, "updatedAt": now },
            "localPlayers": { "max": 4, "updatedAt": now }
        })
    );
    let rom_row = GameDbRow {
        key: "ps2-ssx-3".to_string(),
        platform: "ps2".to_string(),
        tags: Vec::new(),
        ..row()
    };
    let rom = game_db_metadata_of(&rom_row, true, now);
    assert_eq!(rom.genres, Some(strings(&["Simulation", "Strategy"])));
    assert_eq!(
        rom.launchbox_genres.and_then(|launchbox| launchbox.genres),
        Some(strings(&["Simulation", "Strategy"]))
    );
}
