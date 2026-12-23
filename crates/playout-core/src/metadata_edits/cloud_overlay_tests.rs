//! Port of `src/main/metadata-edits/cloud-overlay.test.ts`.

use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::metadata_edit::MetadataEdit;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::cloud_overlay::MetadataCloudOverlay;
use super::schema::{parse_metadata_edit, safe_parse_metadata_edit};

/// A value as JSON, for the TS `toEqual` on plain objects.
fn j<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("serializable")
}

/// The entries of a JSON object, as `replace_all` takes them.
fn games(value: Value) -> IndexMap<String, Value> {
    serde_json::from_value(value).expect("an object")
}

/// A `vi.fn()` listener: every call's keys.
fn heard() -> (
    Arc<Mutex<Vec<Vec<String>>>>,
    impl Fn(&[String]) + Send + Sync + 'static,
) {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    (calls, move |keys: &[String]| {
        sink.lock().push(keys.to_vec())
    })
}

fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort();
    keys
}

/// The message `parse_metadata_edit` refuses `raw` with ('' when it does not).
fn refusal(raw: Value) -> String {
    match parse_metadata_edit(&raw) {
        Ok(_) => String::new(),
        Err(err) => err.to_string(),
    }
}

mod metadata_cloud_overlay {
    use super::*;

    #[test]
    fn replaces_every_entry_drops_malformed_ones_and_reports_the_keys_that_changed() {
        let overlay = MetadataCloudOverlay::new();
        let (calls, listener) = heard();
        let _off = overlay.on_change(listener);
        let changed = overlay.replace_all(&games(json!({
            "steam-620": { "description": "Fixed", "genres": ["Puzzle"] },
            "gog-1": { "releaseDate": "not a date" },
            "gog-2": { "unknownField": 1 },
            "ps2-slus21115": { "localPlayers": 2 }
        })));
        assert_eq!(sorted(changed), vec!["ps2-slus21115", "steam-620"]);
        assert_eq!(
            j(&overlay.get(Some("steam-620"))),
            json!({ "description": "Fixed", "genres": ["Puzzle"] })
        );
        assert_eq!(overlay.get(Some("gog-1")), None);
        assert_eq!(overlay.get(Some("gog-2")), None);
        assert_eq!(overlay.size(), 2);
        assert_eq!(calls.lock().len(), 1);

        // The same file again: nothing changed, nobody told.
        assert_eq!(
            overlay.replace_all(&games(json!({
                "steam-620": { "description": "Fixed", "genres": ["Puzzle"] },
                "ps2-slus21115": { "localPlayers": 2 }
            }))),
            Vec::<String>::new()
        );
        assert_eq!(calls.lock().len(), 1);

        // A removed entry and a changed one are both reported.
        assert_eq!(
            sorted(overlay.replace_all(&games(json!({
                "steam-620": { "description": "Fixed again" }
            })))),
            vec!["ps2-slus21115", "steam-620"]
        );
        let last = calls.lock().last().cloned().expect("a call");
        assert!(last.contains(&"steam-620".to_string()));
        assert!(last.contains(&"ps2-slus21115".to_string()));
    }

    #[test]
    fn sets_and_removes_one_entry() {
        let overlay = MetadataCloudOverlay::new();
        let (calls, listener) = heard();
        let off = overlay.on_change(listener);
        assert!(overlay.set("steam-1", Some(&json!({ "tags": ["A"] }))));
        assert!(!overlay.set("steam-1", Some(&json!({ "tags": ["A"] }))));
        assert_eq!(j(&overlay.get(Some("steam-1"))), json!({ "tags": ["A"] }));
        assert!(overlay.set("steam-1", None));
        assert!(!overlay.has("steam-1"));
        assert_eq!(overlay.get(None), None);
        off();
        overlay.set("steam-2", Some(&json!({ "tags": ["B"] })));
        assert_eq!(calls.lock().len(), 2);
        assert_eq!(j(&overlay.all()), json!({ "steam-2": { "tags": ["B"] } }));
    }
}

mod metadata_edit_schema {
    use super::*;

    #[test]
    fn keeps_the_known_fields_and_drops_undefined_ones() {
        let edit = parse_metadata_edit(&json!({
            "title": " Portal ",
            "hltb": { "main": 8 },
            "reviewScore": { "score": 90 },
            "extra": "x"
        }))
        .expect("a valid edit");
        assert_eq!(
            j(&edit),
            json!({ "title": "Portal", "hltb": { "main": 8 }, "reviewScore": { "score": 90 } })
        );
    }

    #[test]
    fn accepts_the_controls_touch_and_keyboard_flags_keeps_them_only_when_true_and_drops_other_keys(
    ) {
        assert_eq!(
            j(&parse_metadata_edit(&json!({
                "controls": { "controller": "full", "vr": "supported", "keyboard": true }
            }))
            .expect("a valid edit")),
            json!({ "controls": { "controller": "full", "vr": "supported", "keyboard": true } })
        );
        assert_eq!(
            j(&parse_metadata_edit(&json!({
                "controls": { "controller": "none", "vr": "none", "touch": true, "keyboard": false }
            }))
            .expect("a valid edit")),
            json!({ "controls": { "controller": "none", "vr": "none", "touch": true } })
        );
        assert_eq!(
            j(&safe_parse_metadata_edit(&json!({
                "controls": { "controller": "full", "vr": "none", "mouse": true }
            }))),
            json!({ "controls": { "controller": "full", "vr": "none" } })
        );
        assert!(parse_metadata_edit(&json!({
            "controls": { "controller": "full", "vr": "none", "touch": "yes" }
        }))
        .is_err());
    }

    #[test]
    fn accepts_the_controls_lightgun_flag_keeping_it_only_when_true() {
        assert_eq!(
            j(&parse_metadata_edit(&json!({
                "controls": { "controller": "none", "vr": "none", "lightgun": true, "keyboard": true }
            }))
            .expect("a valid edit")),
            json!({
                "controls": { "controller": "none", "vr": "none", "lightgun": true, "keyboard": true }
            })
        );
        assert_eq!(
            j(&parse_metadata_edit(&json!({
                "controls": { "controller": "full", "vr": "none", "lightgun": false }
            }))
            .expect("a valid edit")),
            json!({ "controls": { "controller": "full", "vr": "none" } })
        );
        assert!(parse_metadata_edit(&json!({
            "controls": { "controller": "none", "vr": "none", "lightgun": "yes" }
        }))
        .is_err());
    }

    // PORT-NOTE: the next two tests run an older PlayOut's zod schema against a newer entry. The older schema is
    // written here as the serde records an older Rust PlayOut would have: like zod, serde drops the keys a record
    // does not know instead of refusing the entry.

    #[test]
    fn playout_0_9_97s_controls_schema_no_lightgun_drops_lightgun_instead_of_refusing_the_entry() {
        #[derive(Serialize, Deserialize)]
        struct PreviousControls {
            controller: String,
            vr: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            touch: Option<bool>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            keyboard: Option<bool>,
        }
        #[derive(Serialize, Deserialize)]
        struct Previous {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            controls: Option<PreviousControls>,
        }
        let parsed: Result<Previous, _> = serde_json::from_value(json!({
            "controls": { "controller": "none", "vr": "none", "lightgun": true, "keyboard": true }
        }));
        assert!(parsed.is_ok());
        assert_eq!(
            j(&parsed.expect("parsed")),
            json!({ "controls": { "controller": "none", "vr": "none", "keyboard": true } })
        );
    }

    #[test]
    fn an_older_playouts_controls_schema_drops_touch_and_keyboard_instead_of_refusing_the_entry() {
        // The controls object of PlayOut 0.9.90 and before (src/main/metadata-edits/schema.ts): unknown keys are
        // stripped.
        #[derive(Serialize, Deserialize)]
        struct OldControls {
            controller: String,
            vr: String,
        }
        #[derive(Serialize, Deserialize)]
        struct Old {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            controls: Option<OldControls>,
        }
        let parsed: Result<Old, _> = serde_json::from_value(json!({
            "controls": { "controller": "full", "vr": "supported", "keyboard": true, "touch": true }
        }));
        assert!(parsed.is_ok());
        assert_eq!(
            j(&parsed.expect("parsed")),
            json!({ "controls": { "controller": "full", "vr": "supported" } })
        );
    }

    #[test]
    fn refuses_bad_values() {
        assert!(parse_metadata_edit(&json!({ "localPlayers": 1.5 })).is_err());
        assert!(parse_metadata_edit(&json!({ "reviewScore": { "score": 101 } })).is_err());
        assert!(
            parse_metadata_edit(&json!({ "controls": { "controller": "yes", "vr": "none" } }))
                .is_err()
        );
        // A month 13 or a day 32 is no date: the relay and the repository's schema refuse them too.
        assert_eq!(
            safe_parse_metadata_edit(&json!({ "releaseDate": "2026-13" })),
            None
        );
        assert_eq!(
            safe_parse_metadata_edit(&json!({ "releaseDate": "2026-01-32" })),
            None
        );
        assert!(parse_metadata_edit(&json!({ "releaseDate": "2026-00-10" })).is_err());
        // The Edit sheet's own check lets '2011-13' through: the refusal is a sentence for the user, not zod's JSON.
        assert_eq!(
            refusal(json!({ "releaseDate": "2011-13" })),
            "Enter the release date as YYYY-MM-DD, YYYY-MM or YYYY (month 01-12, day 01-31)"
        );
        assert!(refusal(json!({ "localPlayers": 1.5 }))
            .starts_with("This edit cannot be saved: localPlayers: "));
        for bad in [
            json!({ "releaseDate": "2011-13" }),
            json!({ "localPlayers": 1.5 }),
            json!("nothing"),
            Value::Null,
        ] {
            let message = refusal(bad);
            assert!(
                message.starts_with("Enter the release date")
                    || message.starts_with("This edit cannot be saved"),
                "{message}"
            );
            assert!(!message.contains('{'), "{message}");
        }
        assert_eq!(
            j(&safe_parse_metadata_edit(
                &json!({ "releaseDate": "2026-12-31" })
            )),
            json!({ "releaseDate": "2026-12-31" })
        );
        assert_eq!(
            j(&safe_parse_metadata_edit(&json!({ "releaseDate": "" }))),
            json!({ "releaseDate": "" })
        );
        assert_eq!(
            safe_parse_metadata_edit(&json!({ "releaseDate": "26/01/2026" })),
            None
        );
        assert_eq!(safe_parse_metadata_edit(&json!("nope")), None);
    }
}

mod metadata_edit_schema_difficulty {
    use super::*;

    #[test]
    fn takes_a_level_or_empty_for_default_medium() {
        for level in ["story", "easy", "medium", "hard", "impossible", ""] {
            assert_eq!(
                j(&parse_metadata_edit(&json!({ "difficulty": level })).expect("a valid edit")),
                json!({ "difficulty": level })
            );
        }
        assert_eq!(
            j(&safe_parse_metadata_edit(
                &json!({ "difficulty": "hard", "genres": ["Action"] })
            )),
            json!({ "difficulty": "hard", "genres": ["Action"] })
        );
    }

    #[test]
    fn refuses_anything_else_with_a_sentence() {
        // 'tools' too: N/A (Tools) is a label from Steam's Utilities tag, never a pick, so it is never saved or sent
        // to the cloud.
        for bad in [
            json!("Hard"),
            json!("nightmare"),
            json!("tools"),
            json!(3),
            Value::Null,
            json!(["hard"]),
        ] {
            assert_eq!(
                safe_parse_metadata_edit(&json!({ "difficulty": bad.clone() })),
                None::<MetadataEdit>
            );
            let message = refusal(json!({ "difficulty": bad }));
            assert!(
                message.starts_with("This edit cannot be saved: difficulty: "),
                "{message}"
            );
        }
    }
}
