use serde_json::{json, Value};

use crate::js;
use crate::validate::{
    is_valid_key, merge_fields, validate_fields, validate_suggestion, Suggestion, Validated,
};

fn base() -> Value {
    json!({
        "key": "steam-620",
        "title": "Portal 2",
        "appVersion": "0.1.138",
        "clientId": "abcdef12-3456"
    })
}

/// `{ ...base, ...extra }` as the request's text.
fn suggest(extra: Value) -> Validated<Suggestion> {
    let mut body = base();
    let (Value::Object(body_map), Value::Object(extra)) = (&mut body, extra) else {
        panic!("the request and its extra properties are objects");
    };
    for (k, v) in extra {
        body_map.insert(k, v);
    }
    validate_suggestion(&js::json_stringify(&body))
}

// describe('isValidKey')

#[test]
fn accepts_the_game_metadata_key_forms() {
    for k in [
        "steam-620",
        "gog-1207658924",
        "epic-fn",
        "ubisoft-a_b.c",
        "ps2-slus20312",
        "gc-gale01",
        "snes-super-metroid",
        "half-life",
    ] {
        assert!(is_valid_key(k), "{k}");
    }
}

#[test]
fn rejects_paths_uppercase_empty_and_odd_steam_keys() {
    let long = "x".repeat(251);
    // The TypeScript also passes the number 5: `is_valid_key` takes text only, so a key that is no text never
    // reaches it (validate_suggestion refuses it first, as the last line checks).
    for k in [
        "",
        "../x",
        "a..b",
        "a/b",
        "Steam-620",
        "steam-abc",
        "steam-0",
        "-a",
        "a.",
        "a b",
        long.as_str(),
    ] {
        assert!(!is_valid_key(k), "{k}");
    }
    let r = suggest(json!({ "key": 5, "fields": { "localPlayers": 1 } }));
    assert_eq!(r, Err("key is not a valid game key".to_owned()));
}

// describe('validateSuggestion')

#[test]
fn accepts_every_editable_field() {
    let r = suggest(json!({
        "fields": {
            "title": " Portal 2 ",
            "description": "Line one.\nLine two with a < b.",
            "shortDescription": "Puzzles.",
            "releaseDate": "2011-04-19",
            "developers": ["Valve", "valve"],
            "publishers": ["Valve"],
            "genres": ["Puzzle"],
            "tags": ["Co-op"],
            "localPlayers": 2,
            "controls": { "controller": "full", "vr": "none" },
            "hltb": { "main": 8.5, "extra": 13, "completionist": 21.333, "solo": 8 },
            "reviewScore": { "score": 98, "source": "steam" },
            "difficulty": "hard"
        }
    }));
    let value = r.expect("the suggestion is accepted");
    assert_eq!(value.fields["difficulty"], json!("hard"));
    assert_eq!(value.fields["title"], json!("Portal 2"));
    assert_eq!(value.fields["developers"], json!(["Valve"]));
    assert_eq!(value.fields["hltb"]["completionist"], json!(21.33));
}

#[test]
fn accepts_empty_values_the_game_has_none_and_null_remove_the_field() {
    let r = suggest(json!({
        "fields": {
            "description": "",
            "releaseDate": "",
            "genres": [],
            "localPlayers": 0,
            "hltb": {},
            "reviewScore": {},
            "difficulty": "",
            "tags": null
        }
    }));
    let value = r.expect("the suggestion is accepted");
    assert_eq!(value.fields.get("tags"), Some(&Value::Null));
}

// it.each([...])('rejects %j')
#[test]
fn rejects_every_wrong_request() {
    let cases: Vec<(Value, &str)> = vec![
        (
            json!({ "fields": { "cover": "x" } }),
            "cover is not an editable field",
        ),
        (
            json!({ "fields": { "rating": 50 } }),
            "rating is not an editable field",
        ),
        (json!({ "fields": {} }), "fields must not be empty"),
        (
            json!({ "fields": { "title": 5 } }),
            "title must be a string",
        ),
        (
            json!({ "fields": { "title": "" } }),
            "title must not be empty",
        ),
        (json!({ "fields": { "title": "a\nb" } }), "single line"),
        (
            json!({ "fields": { "description": "<script>alert(1)</script>" } }),
            "HTML",
        ),
        (
            json!({ "fields": { "description": "see javascript:alert(1)" } }),
            "HTML",
        ),
        (
            json!({ "fields": { "description": "x".repeat(20_001) } }),
            "longer than",
        ),
        (
            json!({ "fields": { "releaseDate": "April 2011" } }),
            "releaseDate",
        ),
        (
            json!({ "fields": { "genres": vec!["a"; 21] } }),
            "more than 20",
        ),
        (json!({ "fields": { "genres": [""] } }), "must not be empty"),
        (
            json!({ "fields": { "localPlayers": 65 } }),
            "between 0 and 64",
        ),
        (json!({ "fields": { "localPlayers": 2.5 } }), "whole number"),
        (
            json!({ "fields": { "localPlayers": { "max": 2 } } }),
            "must be a number",
        ),
        (
            json!({ "fields": { "localPlayers": "5" } }),
            "must be a number",
        ),
        (
            json!({ "fields": { "controls": { "controller": "yes", "vr": "none" } } }),
            "one of",
        ),
        (
            json!({ "fields": { "controls": { "controller": "full" } } }),
            "controls.vr",
        ),
        (
            json!({ "fields": { "controls": { "controller": "full", "vr": "none", "touch": "yes" } } }),
            "controls.touch",
        ),
        (
            json!({ "fields": { "controls": { "controller": "full", "vr": "none", "keyboard": 1 } } }),
            "controls.keyboard",
        ),
        (
            json!({ "fields": { "controls": { "controller": "none", "vr": "none", "lightgun": "yes" } } }),
            "controls.lightgun",
        ),
        (
            json!({ "fields": { "controls": { "controller": "none", "vr": "none", "lightGun": true } } }),
            "not an editable field",
        ),
        (
            json!({ "fields": { "controls": { "controller": "full", "vr": "none", "mouse": true } } }),
            "not an editable field",
        ),
        (json!({ "fields": { "hltb": { "main": -1 } } }), "between"),
        (
            json!({ "fields": { "hltb": { "story": 1 } } }),
            "not an editable field",
        ),
        (
            json!({ "fields": { "reviewScore": { "score": 90, "source": "metacritic" } } }),
            "one of",
        ),
        (
            json!({ "fields": { "difficulty": "nightmare" } }),
            "difficulty must be one of",
        ),
        (
            json!({ "fields": { "difficulty": 3 } }),
            "difficulty must be one of",
        ),
        (
            json!({ "key": "../etc", "fields": { "localPlayers": 1 } }),
            "key",
        ),
        (
            json!({ "clientId": "x", "fields": { "localPlayers": 1 } }),
            "clientId",
        ),
        (
            json!({ "appVersion": "latest", "fields": { "localPlayers": 1 } }),
            "appVersion",
        ),
        (
            json!({ "title": "<b>x</b>", "fields": { "localPlayers": 1 } }),
            "HTML",
        ),
        (
            json!({ "extra": 1, "fields": { "localPlayers": 1 } }),
            "unknown property extra",
        ),
    ];
    for (extra, error) in cases {
        let shown = js::json_stringify(&extra);
        let shown = js::utf16_prefix(&shown, 120);
        match suggest(extra) {
            Ok(_) => panic!("rejects {shown}: it was accepted"),
            Err(e) => assert!(
                e.contains(error),
                "rejects {shown}: got {e:?}, expected it to contain {error:?}"
            ),
        }
    }
}

#[test]
fn rejects_a_body_over_64_kb_and_broken_json() {
    assert_eq!(
        validate_suggestion(&"x".repeat(64 * 1024 + 1)),
        Err("request is larger than 64 KB".to_owned())
    );
    assert!(validate_suggestion("{").is_err());
    assert!(validate_suggestion("[]").is_err());
}

#[test]
fn does_not_accept_prototype_names_as_fields() {
    let proto = js::json_parse(r#"{"__proto__": {"x": 1}}"#).expect("it is JSON");
    assert!(validate_fields(&proto).is_err());
    assert!(validate_fields(&json!({ "toString": "x" })).is_err());
}

// describe('controls: touch, keyboard and lightgun')

/// The `controls` a suggestion is accepted with.
fn controls_of(r: Validated<Suggestion>) -> Value {
    r.expect("the suggestion is accepted").fields["controls"].clone()
}

#[test]
fn accepts_touch_and_keyboard_keeping_them_only_when_true() {
    let all = suggest(json!({
        "fields": { "controls": { "controller": "full", "vr": "supported", "keyboard": true } }
    }));
    assert_eq!(
        controls_of(all),
        json!({ "controller": "full", "vr": "supported", "keyboard": true })
    );
    let touch = suggest(
        json!({ "fields": { "controls": { "controller": "none", "vr": "none", "touch": true } } }),
    );
    assert_eq!(
        controls_of(touch),
        json!({ "controller": "none", "vr": "none", "touch": true })
    );
    let off = suggest(json!({
        "fields": { "controls": { "controller": "full", "vr": "none", "touch": false, "keyboard": false } }
    }));
    assert_eq!(
        controls_of(off),
        json!({ "controller": "full", "vr": "none" })
    );
}

#[test]
fn accepts_lightgun_keeping_it_only_when_true() {
    let gun = suggest(json!({
        "fields": { "controls": { "controller": "none", "vr": "none", "lightgun": true, "keyboard": true } }
    }));
    assert_eq!(
        controls_of(gun),
        json!({ "controller": "none", "vr": "none", "lightgun": true, "keyboard": true })
    );
    let off = suggest(
        json!({ "fields": { "controls": { "controller": "full", "vr": "none", "lightgun": false } } }),
    );
    assert_eq!(
        controls_of(off),
        json!({ "controller": "full", "vr": "none" })
    );
}

// describe('mergeFields')

#[test]
fn replaces_whole_fields_and_removes_nulls() {
    let current =
        json!({ "genres": ["Action"], "hltb": { "main": 5, "extra": 9 }, "title": "Old" });
    let suggestion = json!({ "genres": ["Puzzle"], "hltb": { "main": 8 }, "title": null });
    let merged = merge_fields(
        current.as_object().expect("an object"),
        suggestion.as_object().expect("an object"),
    );
    assert_eq!(
        Value::Object(merged),
        json!({ "genres": ["Puzzle"], "hltb": { "main": 8 } })
    );
}
