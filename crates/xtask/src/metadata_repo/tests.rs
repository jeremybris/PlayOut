// The metadata repository's own scripts against temp folders: the part of
// src/main/metadata-cloud/repo-template.test.ts that tests metadata-repo/scripts. (What that file checks about
// PlayOut's own parsers, against these same rules, is playout-core's repo_template_tests.rs.)
use std::path::Path;

use serde_json::{json, Map, Value};

use super::build_all::build_all;
use super::check::{check_files, run_with, suggestion_kind, CheckOptions, SuggestionKind};
use super::validate::{recomp_schema, validate_game_file, validate_recomp_file};
use crate::js::stringify;

fn record_titled(key: &str, fields: Value, title: &str) -> String {
    let value = json!({ "key": key, "title": title, "fields": fields, "updatedAt": "2026-11-16T12:00:00.000Z" });
    format!("{}\n", stringify(&value, 2))
}

fn record(key: &str, fields: Value) -> String {
    record_titled(key, fields, "A game")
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

fn paths(list: &[&str]) -> Vec<String> {
    list.iter().map(|p| p.to_string()).collect()
}

fn suggestion() -> CheckOptions {
    CheckOptions {
        suggestion: true,
        ..Default::default()
    }
}

fn head(head_ref: &str) -> CheckOptions {
    CheckOptions {
        head_ref: head_ref.to_string(),
        ..Default::default()
    }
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
    let text = std::fs::read_to_string(root.join("all.json")).unwrap();
    let all: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        all,
        json!({
            "generatedAt": "2026-11-16T12:00:00.000Z",
            "relayUrl": "https://relay.example.workers.dev",
            "games": { "steam-620": portal },
            "recomps": []
        })
    );
    // The file is `JSON.stringify(out, null, 2) + '\n'`, its keys in this order.
    assert!(
        text.starts_with("{\n  \"generatedAt\": \"2026-11-16T12:00:00.000Z\",\n  \"relayUrl\": "),
        "{text}"
    );
    assert!(text.ends_with("\"recomps\": []\n}\n"), "{text}");

    assert!(!build_all(root, "2026-11-17T00:00:00.000Z").unwrap().written);
}

#[test]
fn validates_what_playout_would_publish_and_refuses_what_playout_refuses() {
    let fine = json!({ "title": "Portal 2", "description": "Line\nline", "genres": [], "localPlayers": 0 });
    assert_eq!(
        validate_game_file("steam-620.json", &record("steam-620", fine)).errors,
        Vec::<String>::new()
    );

    let html = json!({ "description": "a <i>b</i>" });
    assert!(
        !validate_game_file("steam-620.json", &record("steam-620", html))
            .errors
            .is_empty()
    );

    assert!(!validate_game_file(
        "steam-620.json",
        &record("steam-620", json!({ "localPlayers": 65 }))
    )
    .errors
    .is_empty());
    assert!(!validate_game_file(
        "steam-620.json",
        &record("steam-620", json!({ "releaseDate": "16/11/2026" }))
    )
    .errors
    .is_empty());
    assert!(
        !validate_game_file("steam-abc.json", &record("steam-abc", json!({})))
            .errors
            .is_empty()
    );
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
        assert_eq!(
            validate_game_file("steam-620.json", &record("steam-620", edit.clone())).errors,
            Vec::<String>::new(),
            "{edit}"
        );
    }
    for odd in [
        json!({ "controls": { "controller": "full", "vr": "none", "mouse": true } }),
        json!({ "controls": { "controller": "full", "vr": "none", "touch": "yes" } }),
        json!({ "controls": { "controller": "none", "vr": "none", "lightgun": 1 } }),
    ] {
        assert!(
            !validate_game_file("steam-620.json", &record("steam-620", odd.clone()))
                .errors
                .is_empty(),
            "{odd}"
        );
    }
}

#[test]
fn the_repository_accepts_the_same_release_dates_as_playout_and_the_relay() {
    let accepted = |date: &str| {
        validate_game_file(
            "steam-620.json",
            &record("steam-620", json!({ "releaseDate": date })),
        )
        .errors
        .is_empty()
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
        assert!(accepted(date), "{date}");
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
        assert!(!accepted(date), "{date}");
    }
}

#[test]
fn checks_a_pull_request_suggestions_may_only_change_games_key_json() {
    let dir = root();
    let root = dir.path();
    write(
        root,
        "games/steam-620.json",
        &record("steam-620", json!({ "genres": ["Puzzle"] })),
    );
    write(root, "all.json", "{}");
    assert_eq!(
        check_files(root, &paths(&["games/steam-620.json"]), &suggestion()),
        vec![]
    );
    assert_eq!(
        check_files(root, &paths(&["all.json"]), &CheckOptions::default()).len(),
        1
    );
    assert_eq!(
        check_files(root, &paths(&["scripts/build-all.mjs"]), &suggestion()).len(),
        1
    );
    // A deleted file is fine for the owner's own pull requests.
    assert_eq!(
        check_files(
            root,
            &paths(&["games/steam-1.json"]),
            &CheckOptions::default()
        ),
        vec![]
    );
}

fn run_check(root: &Path, args: &[&str], env: &[(&str, &str)]) -> (bool, String) {
    let mut out = Vec::new();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let env = |name: &str| {
        env.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string())
    };
    let ok = run_with(root, &args, &env, &mut out).unwrap();
    (ok, String::from_utf8(out).unwrap())
}

#[test]
fn reads_the_pull_request_files_from_root_the_check_workflow() {
    let dir = root();
    let root = dir.path();
    write(
        root,
        "games/steam-620.json",
        &record("steam-620", json!({ "localPlayers": 99 })),
    );
    let (ok, stdout) = run_check(
        root,
        &["--root", &root.to_string_lossy(), "games/steam-620.json"],
        &[],
    );
    assert!(!ok);
    let line = stdout
        .lines()
        .find(|l| l.starts_with("::error file=games/steam-620.json::"))
        .unwrap_or("");
    assert!(line.contains("above 64"), "{stdout}");
    assert!(
        stdout.ends_with("1 changed file(s) checked; 1 problem(s)\n"),
        "{stdout}"
    );
}

// ---- recompilations ---------------------------------------------------------------------------------------------

/// A recompilation file; a `null` in `patch` leaves the key out (the original's `undefined`).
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
        if item.is_null() {
            value.shift_remove(&key);
        } else {
            value.insert(key, item);
        }
    }
    format!("{}\n", stringify(&Value::Object(value), 2))
}

#[test]
fn validates_a_recompilation_file_its_id_page_and_file_name_must_name_its_repository() {
    assert_eq!(
        validate_recomp_file("zeldaret__mm.json", &recomp(json!({}))).errors,
        Vec::<String>::new()
    );
    let refused: Vec<(&str, String)> = vec![
        (
            "zeldaret__mm.json",
            recomp(json!({ "id": "github:ZeldaRET/mm" })),
        ),
        (
            "zeldaret__mm.json",
            recomp(json!({ "id": "github:other/mm" })),
        ),
        (
            "zeldaret__mm.json",
            recomp(json!({ "repoUrl": "https://evil.example/ZeldaRET/mm" })),
        ),
        ("other__mm.json", recomp(json!({}))),
        (
            "zeldaret__mm.json",
            recomp(json!({ "game": "<script>x</script>" })),
        ),
        ("zeldaret__mm.json", recomp(json!({ "game": "two\nlines" }))),
        ("zeldaret__mm.json", recomp(json!({ "game": "" }))),
        ("zeldaret__mm.json", recomp(json!({ "systemId": "N64!" }))),
        (
            "zeldaret__mm.json",
            recomp(json!({ "blurb": "x".repeat(501) })),
        ),
        ("zeldaret__mm.json", recomp(json!({ "extra": 1 }))),
        (
            "a__...json",
            recomp(
                json!({ "id": "github:a/..", "repo": "a/..", "repoUrl": "https://github.com/a/.." }),
            ),
        ),
        ("zeldaret__mm.json", "{ not json".to_string()),
    ];
    for (name, text) in refused {
        assert!(
            !validate_recomp_file(name, &text).errors.is_empty(),
            "{name} {text}"
        );
    }
}

#[test]
fn builds_all_json_recomps_sorted_valid_ones_only_beside_the_games_which_older_playouts_ignore() {
    let dir = root();
    let root = dir.path();
    write(root, "recomps/zeldaret__mm.json", &recomp(json!({})));
    write(
        root,
        "recomps/a__b.json",
        &recomp(
            json!({ "id": "github:a/b", "repo": "a/b", "repoUrl": "https://github.com/a/b", "blurb": null }),
        ),
    );
    write(root, "recomps/bad__one.json", &recomp(json!({})));
    let result = build_all(root, "2026-11-27T13:00:00.000Z").unwrap();
    assert!(result.written);
    assert_eq!(result.recomps, 2);
    assert_eq!(
        result
            .invalid
            .iter()
            .map(|i| i.file.as_str())
            .collect::<Vec<_>>(),
        vec!["recomps/bad__one.json"]
    );
    let all: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("all.json")).unwrap()).unwrap();
    assert_eq!(
        all["recomps"],
        json!([
            {
                "id": "github:a/b",
                "repo": "a/b",
                "repoUrl": "https://github.com/a/b",
                "game": "The Legend of Zelda: Majora's Mask",
                "systemId": "n64",
                "addedAt": "2026-11-27T12:00:00.000Z"
            },
            {
                "id": "github:zeldaret/mm",
                "repo": "ZeldaRET/mm",
                "repoUrl": "https://github.com/ZeldaRET/mm",
                "game": "The Legend of Zelda: Majora's Mask",
                "systemId": "n64",
                "blurb": "A native PC port.",
                "addedAt": "2026-11-27T12:00:00.000Z"
            }
        ])
    );
    // Unchanged: not rewritten. A recompilation file changed: rewritten.
    assert!(!build_all(root, "2026-11-28T00:00:00.000Z").unwrap().written);
    write(
        root,
        "recomps/zeldaret__mm.json",
        &recomp(json!({ "game": "Majora" })),
    );
    assert!(build_all(root, "2026-11-28T00:00:00.000Z").unwrap().written);
}

#[test]
fn passes_only_records_playout_keeps_one_console_list_no_tabs_or_control_characters() {
    for patch in [
        json!({ "systemId": "emulators" }),
        json!({ "systemId": "n46" }),
        json!({ "game": "Zel\tda" }),
        json!({ "blurb": "a\tb" }),
        json!({ "game": "Zel\u{1}da" }),
    ] {
        assert!(
            !validate_recomp_file("zeldaret__mm.json", &recomp(patch.clone()))
                .errors
                .is_empty(),
            "{patch}"
        );
    }
    // Every console the schema lists passes the check. (That the list is PlayOut's RECOMP_CONSOLE_IDS is
    // checked where that list lives, in playout-core.)
    let consoles = recomp_schema()["properties"]["systemId"]["enum"]
        .as_array()
        .unwrap();
    assert!(!consoles.is_empty());
    for system_id in consoles {
        assert_eq!(
            validate_recomp_file(
                "zeldaret__mm.json",
                &recomp(json!({ "systemId": system_id }))
            )
            .errors,
            Vec::<String>::new(),
            "{system_id}"
        );
    }
}

#[test]
fn checks_pull_requests_a_recompilation_suggestion_may_only_change_recomps_a_game_suggestion_only_games(
) {
    let dir = root();
    let root = dir.path();
    write(root, "recomps/zeldaret__mm.json", &recomp(json!({})));
    write(
        root,
        "games/steam-620.json",
        &record("steam-620", json!({ "genres": ["A"] })),
    );
    let recomp_head = head("suggest/recomp/zeldaret__mm-abc12345");
    assert_eq!(
        check_files(root, &paths(&["recomps/zeldaret__mm.json"]), &recomp_head),
        vec![]
    );
    assert_eq!(
        check_files(root, &paths(&["games/steam-620.json"]), &recomp_head).len(),
        1
    );
    assert_eq!(
        check_files(root, &paths(&["scripts/check.mjs"]), &recomp_head).len(),
        1
    );
    // The head branch decides even without a label (the relay's label may have failed to go on).
    let game_head = head("suggest/steam-620-abc12345");
    assert_eq!(
        check_files(root, &paths(&["games/steam-620.json"]), &game_head),
        vec![]
    );
    assert_eq!(
        check_files(root, &paths(&["recomps/zeldaret__mm.json"]), &game_head).len(),
        1
    );
    let labelled = CheckOptions {
        recomp_suggestion: true,
        ..Default::default()
    };
    assert_eq!(
        check_files(root, &paths(&["recomps/zeldaret__mm.json"]), &labelled),
        vec![]
    );
    // The owner's own pull request: anything, each file validated.
    assert_eq!(
        check_files(
            root,
            &paths(&["recomps/zeldaret__mm.json", "games/steam-620.json"]),
            &CheckOptions::default()
        ),
        vec![]
    );
    write(
        root,
        "recomps/zeldaret__mm.json",
        &recomp(json!({ "systemId": "" })),
    );
    assert!(!check_files(
        root,
        &paths(&["recomps/zeldaret__mm.json"]),
        &CheckOptions::default()
    )
    .is_empty());
    assert_eq!(
        suggestion_kind(&CheckOptions {
            head_ref: "suggest/recomp/a__b-1".into(),
            suggestion: true,
            ..Default::default()
        }),
        Some(SuggestionKind::Recomp)
    );
    assert_eq!(suggestion_kind(&head("feature/x")), None);
}

#[test]
fn takes_the_head_branch_from_check_head_ref_in_the_check_workflow() {
    let dir = root();
    let root = dir.path();
    let (ok, stdout) = run_check(
        root,
        &["--root", &root.to_string_lossy(), "games/steam-620.json"],
        &[("CHECK_HEAD_REF", "suggest/recomp/zeldaret__mm-abc12345")],
    );
    assert!(!ok);
    assert!(
        stdout.contains("recompilation suggestion may only change recomps"),
        "{stdout}"
    );
}

// Not in the original: the Rust validator and the Node one the repository's Actions still run must agree, so
// the template's own (empty) all.json and config.json pass, and the game keys sort as JavaScript sorts them.
#[test]
fn all_json_lists_array_index_keys_first_as_javascript_does() {
    let dir = root();
    let root = dir.path();
    for key in ["b-game", "10", "9", "a-game"] {
        write(
            root,
            &format!("games/{key}.json"),
            &record(key, json!({ "genres": ["A"] })),
        );
    }
    build_all(root, "2026-11-16T12:00:00.000Z").unwrap();
    let all: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("all.json")).unwrap()).unwrap();
    let keys: Vec<&String> = all["games"].as_object().unwrap().keys().collect();
    assert_eq!(keys, vec!["9", "10", "a-game", "b-game"]);
}

// Not in the original: the letters and spaces a JavaScript `/javascript\s*:/i` takes.
#[test]
fn knows_script_urls_by_the_letters_and_spaces_javascript_does() {
    for (title, refused) in [
        ("JavaScript :x", true),
        ("javascript\u{feff}:x", true),
        ("java\u{17f}cript:x", false),
        ("javascript\u{85}:x", false),
    ] {
        let text = record("steam-620", json!({ "title": title }));
        let errors = validate_game_file("steam-620.json", &text).errors;
        assert_eq!(!errors.is_empty(), refused, "{title:?}: {errors:?}");
    }
}
