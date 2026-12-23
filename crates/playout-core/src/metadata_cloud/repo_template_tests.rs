// That the metadata repository's schema accepts what PlayOut publishes and refuses what PlayOut refuses: PlayOut's
// own parsers against the repository's scripts (ported in xtask, crates/xtask/src/metadata_repo) and the relay's
// check (crates/playout-relay).
//
// The tests of src/main/metadata-cloud/repo-template.test.ts that only run the repository's scripts (a pull
// request's files, --root, CHECK_HEAD_REF, a recompilation file's own rules, the sorted all.json recomps) are with
// those scripts: crates/xtask/src/metadata_repo/tests.rs. Here are the ones that involve PlayOut's code.
use std::path::Path;

use playout_relay::validate::validate_fields;
use playout_shared::metadata_cloud::unsafe_metadata_fields;
use playout_shared::metadata_edit::{MetadataEdit, MetadataEditField};
use serde_json::{json, Map, Value};
use xtask::js::stringify;
use xtask::metadata_repo::build_all::build_all;
use xtask::metadata_repo::validate::{recomp_schema, validate_game_file, validate_recomp_file};

use super::recomps::{parse_cloud_recomp, parse_cloud_recomps};
use crate::metadata_edits::schema::safe_parse_metadata_edit;
use crate::recomp::consoles::RECOMP_CONSOLE_IDS;

fn record(key: &str, fields: Value) -> String {
    let value = json!({ "key": key, "title": "A game", "fields": fields, "updatedAt": "2026-11-16T12:00:00.000Z" });
    format!("{}\n", stringify(&value, 2))
}

fn root() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("playout-metarepo-")
        .tempdir()
        .unwrap();
    std::fs::create_dir(dir.path().join("games")).unwrap();
    dir
}

fn write(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// The same JSON with every number as a float (22 and 22.0 are one number in JavaScript).
fn js_numbers(value: &Value) -> Value {
    match value {
        Value::Number(n) => json!(n.as_f64().unwrap()),
        Value::Array(list) => Value::Array(list.iter().map(js_numbers).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), js_numbers(item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `expect(safeParseMetadataEdit(raw)).toEqual(expected)`.
fn assert_parses_to(raw: &Value, expected: &Value) {
    let parsed = safe_parse_metadata_edit(raw).unwrap_or_else(|| panic!("refused: {raw}"));
    assert_eq!(
        js_numbers(&serde_json::to_value(&parsed).unwrap()),
        js_numbers(expected),
        "{raw}"
    );
}

fn edit(fields: &Value) -> MetadataEdit {
    serde_json::from_value(fields.clone()).unwrap()
}

fn game_errors(file_name: &str, text: &str) -> Vec<String> {
    validate_game_file(file_name, text).errors
}

#[test]
fn builds_all_json_from_the_valid_games_leaves_invalid_ones_out_and_rewrites_only_on_change() {
    let dir = root();
    let root = dir.path();
    let portal = json!({
        "releaseDate": "2011-04-18",
        "developers": ["Valve"],
        "localPlayers": 2,
        "controls": { "controller": "full", "vr": "none" },
        "hltb": { "main": 8.5, "completionist": 22 },
        "reviewScore": { "score": 98, "source": "steam" }
    });
    write(
        root,
        "games/steam-620.json",
        &record("steam-620", portal.clone()),
    );
    write(
        root,
        "games/steam-400.json",
        &record("steam-999", json!({ "genres": ["A"] })),
    );
    write(
        root,
        "games/snes-chrono.json",
        &record("snes-chrono", json!({ "genres": ["<b>x</b>"] })),
    );
    write(
        root,
        "config.json",
        "{ \"relayUrl\": \"https://relay.example.workers.dev\" }\n",
    );

    let first = build_all(root, "2026-11-16T12:00:00.000Z").unwrap();
    assert!(first.written);
    assert_eq!(first.count, 1);
    assert_eq!(first.invalid.len(), 2);
    let all: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("all.json")).unwrap()).unwrap();
    assert_eq!(
        js_numbers(&all),
        js_numbers(&json!({
            "generatedAt": "2026-11-16T12:00:00.000Z",
            "relayUrl": "https://relay.example.workers.dev",
            "games": { "steam-620": portal },
            "recomps": []
        }))
    );
    // What all.json carries is what PlayOut accepts.
    assert_parses_to(&all["games"]["steam-620"], &portal);

    assert!(!build_all(root, "2026-11-17T00:00:00.000Z").unwrap().written);
}

#[test]
fn validates_what_playout_would_publish_and_refuses_what_playout_refuses() {
    let fine = json!({
        "title": "Portal 2",
        "description": "Line\nline",
        "genres": [],
        "localPlayers": 0
    });
    assert!(safe_parse_metadata_edit(&fine).is_some());
    assert_eq!(unsafe_metadata_fields(&edit(&fine)), vec![]);
    assert_eq!(
        game_errors("steam-620.json", &record("steam-620", fine)),
        Vec::<String>::new()
    );

    let html = json!({ "description": "a <i>b</i>" });
    assert_eq!(
        unsafe_metadata_fields(&edit(&html)),
        vec![MetadataEditField::Description]
    );
    assert!(!game_errors("steam-620.json", &record("steam-620", html)).is_empty());

    assert!(!game_errors(
        "steam-620.json",
        &record("steam-620", json!({ "localPlayers": 65 }))
    )
    .is_empty());
    assert!(!game_errors(
        "steam-620.json",
        &record("steam-620", json!({ "releaseDate": "16/11/2026" }))
    )
    .is_empty());
    assert!(!game_errors("steam-abc.json", &record("steam-abc", json!({}))).is_empty());
}

#[test]
fn accepts_the_controls_touch_keyboard_and_lightgun_flags_and_no_other_controls_keys() {
    for controls in [
        json!({ "controller": "none", "vr": "none", "touch": true }),
        json!({ "controller": "none", "vr": "none", "lightgun": true }),
        json!({ "controller": "none", "vr": "none", "lightgun": true, "keyboard": true }),
        json!({ "controller": "full", "vr": "only", "touch": true, "lightgun": true }),
        json!({ "controller": "full", "vr": "none", "keyboard": true }),
        json!({ "controller": "full", "vr": "supported", "keyboard": true }),
    ] {
        let edit = json!({ "controls": controls });
        assert_parses_to(&edit, &edit);
        assert_eq!(
            game_errors("steam-620.json", &record("steam-620", edit.clone())),
            Vec::<String>::new(),
            "{edit}"
        );
    }
    let odd = json!({ "controls": { "controller": "full", "vr": "none", "mouse": true } });
    assert!(!game_errors("steam-620.json", &record("steam-620", odd)).is_empty());
    let not_bool = json!({ "controls": { "controller": "full", "vr": "none", "touch": "yes" } });
    assert!(!game_errors("steam-620.json", &record("steam-620", not_bool)).is_empty());
    let gun_not_bool = json!({ "controls": { "controller": "none", "vr": "none", "lightgun": 1 } });
    assert!(!game_errors("steam-620.json", &record("steam-620", gun_not_bool)).is_empty());
}

#[test]
fn playout_the_relay_and_the_repository_accept_the_same_release_dates() {
    // (app, relay, repository)
    let accepted = |release_date: &str| -> (bool, bool, bool) {
        let fields = json!({ "releaseDate": release_date });
        (
            safe_parse_metadata_edit(&fields).is_some(),
            validate_fields(&fields).is_ok(),
            game_errors("steam-620.json", &record("steam-620", fields.clone())).is_empty(),
        )
    };
    for date in [
        "",
        "2011",
        "2011-04",
        "2011-12",
        "2011-04-18",
        "2011-01-31",
        "1999-10-01",
    ] {
        assert_eq!(accepted(date), (true, true, true), "{date}");
    }
    for date in [
        "2011-13",
        "2011-00",
        "2011-13-45",
        "2011-04-00",
        "2011-04-32",
        "2011-4-18",
        "11-04-18",
        "2011-04-18T00:00",
        "16/11/2026",
        "April 2011",
    ] {
        assert_eq!(accepted(date), (false, false, false), "{date}");
    }
}

// ---- recompilations ---------------------------------------------------------------------------------------------

/// A recompilation file, `patch` laid over the sample one.
fn recomp(patch: Value) -> String {
    let mut value: Map<String, Value> = json!({
        "id": "github:zeldaret/mm",
        "repo": "ZeldaRET/mm",
        "repoUrl": "https://github.com/ZeldaRET/mm",
        "game": "The Legend of Zelda: Majora's Mask",
        "systemId": "n64",
        "blurb": "A native PC port.",
        "addedAt": "2026-11-27T12:00:00.000Z",
        "updatedAt": "2026-11-27T12:00:00.000Z"
    })
    .as_object()
    .cloned()
    .unwrap();
    for (key, item) in patch.as_object().cloned().unwrap_or_default() {
        value.insert(key, item);
    }
    format!("{}\n", stringify(&Value::Object(value), 2))
}

/// A file's record as all.json carries it: without `updatedAt`.
fn row(text: &str) -> Value {
    let mut rest: Map<String, Value> = serde_json::from_str(text).unwrap();
    rest.shift_remove("updatedAt");
    Value::Object(rest)
}

#[test]
fn passes_only_records_playout_keeps_one_console_list_no_tabs_or_control_characters() {
    let mut schema_ids: Vec<String> = recomp_schema()["properties"]["systemId"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_string())
        .collect();
    schema_ids.sort();
    let mut ours: Vec<String> = RECOMP_CONSOLE_IDS.iter().map(|id| id.to_string()).collect();
    ours.sort();
    assert_eq!(schema_ids, ours);

    for patch in [
        json!({ "systemId": "emulators" }),
        json!({ "systemId": "n46" }),
        json!({ "game": "Zel\tda" }),
        json!({ "blurb": "a\tb" }),
        json!({ "game": "Zel\u{1}da" }),
    ] {
        let text = recomp(patch.clone());
        assert!(
            !validate_recomp_file("zeldaret__mm.json", &text)
                .errors
                .is_empty(),
            "{patch}"
        );
        assert_eq!(parse_cloud_recomp(&row(&text)), None, "{patch}");
    }
    // Every console PlayOut offers passes the check and is kept.
    for system_id in RECOMP_CONSOLE_IDS.iter() {
        let system_id = system_id.to_string();
        let text = recomp(json!({ "systemId": system_id }));
        assert_eq!(
            validate_recomp_file("zeldaret__mm.json", &text).errors,
            Vec::<String>::new(),
            "{system_id}"
        );
        assert!(parse_cloud_recomp(&row(&text)).is_some(), "{system_id}");
    }
}

#[test]
fn reads_every_row_playout_reads_the_app_parses_all_json_recomps_with_the_same_rules() {
    let dir = root();
    let root = dir.path();
    write(root, "recomps/zeldaret__mm.json", &recomp(json!({})));
    build_all(root, "2026-11-27T13:00:00.000Z").unwrap();
    let all: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("all.json")).unwrap()).unwrap();
    assert_eq!(parse_cloud_recomps(&all["recomps"]).len(), 1);
}
