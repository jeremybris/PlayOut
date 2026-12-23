use chrono::{TimeZone, Utc};
use serde_json::{json, Value};

use crate::i18n::core::Translate;
use crate::i18n::create_translator;
use crate::metadata_cloud::{
    describe_metadata_value, diff_metadata_fields, locale_clock_time, merge_metadata_fields,
    normalize_relay_url, same_metadata_value, unsafe_metadata_fields, MetadataFieldChange,
};
use crate::metadata_edit::{controls_from_picks, ControlsEdit, MetadataEdit, MetadataEditField};

/// The words around the values in English, as the tests read them.
fn t() -> Translate {
    create_translator("en")
}

fn edit(value: Value) -> MetadataEdit {
    serde_json::from_value(value).expect("a metadata edit")
}

fn controls(value: Value) -> ControlsEdit {
    serde_json::from_value(value).expect("controls")
}

fn describe(value: Value, field: MetadataEditField, t: &Translate) -> String {
    describe_metadata_value(Some(&edit(value)), field, t)
}

fn same(a: Value, b: Value) -> bool {
    same_metadata_value(Some(&a), Some(&b))
}

mod unsafe_metadata_fields_ {
    use super::*;

    #[test]
    fn names_the_fields_with_html_script_urls_or_control_characters() {
        assert_eq!(
            unsafe_metadata_fields(&edit(json!({
                "title": "Fine <3",
                "description": "Line one\nline two\ttab",
                "genres": ["Action", "<b>RPG</b>"],
                "developers": ["javascript:alert(1)"],
                "shortDescription": "bell\u{0007}",
                "localPlayers": 2
            }))),
            vec![
                MetadataEditField::ShortDescription,
                MetadataEditField::Developers,
                MetadataEditField::Genres
            ]
        );
        assert_eq!(
            unsafe_metadata_fields(&edit(json!({ "title": "Portal 2", "tags": [] }))),
            vec![]
        );
    }
}

/// Not in the TS tests: a JavaScript `/i` ignores the case of the ASCII letters only, and its `\s` has U+FEFF and not
/// U+0085.
#[test]
fn knows_script_urls_by_the_letters_and_spaces_javascript_does() {
    for (title, refused) in [
        ("JavaScript :x", true),
        ("javascript\u{feff}:x", true),
        ("data\u{a0}: TEXT/html", true),
        ("java\u{17f}cript:x", false),
        ("javascript\u{85}:x", false),
    ] {
        let fields = unsafe_metadata_fields(&edit(json!({ "title": title })));
        assert_eq!(!fields.is_empty(), refused, "{title:?}");
    }
}

mod normalize_relay_url_ {
    use super::*;

    #[test]
    fn keeps_the_base_of_an_https_url_and_drops_suggest_health_and_trailing_slashes() {
        assert_eq!(
            normalize_relay_url(" https://relay.example.workers.dev/ ").as_deref(),
            Some("https://relay.example.workers.dev")
        );
        assert_eq!(
            normalize_relay_url("https://relay.test/suggest").as_deref(),
            Some("https://relay.test")
        );
        assert_eq!(
            normalize_relay_url("https://relay.test/api/health/").as_deref(),
            Some("https://relay.test/api")
        );
        assert_eq!(
            normalize_relay_url("http://localhost:8787").as_deref(),
            Some("http://localhost:8787")
        );
        assert_eq!(normalize_relay_url("").as_deref(), Some(""));
    }

    #[test]
    fn refuses_http_credentials_queries_and_non_urls() {
        assert_eq!(normalize_relay_url("http://relay.test"), None);
        assert_eq!(normalize_relay_url("https://user:pw@relay.test"), None);
        assert_eq!(normalize_relay_url("https://relay.test/?token=1"), None);
        assert_eq!(normalize_relay_url("relay"), None);
        assert_eq!(normalize_relay_url("javascript:alert(1)"), None);
    }
}

mod describe_metadata_value_ {
    use super::*;

    #[test]
    fn writes_each_kind_of_field_as_one_line() {
        let t = t();
        assert_eq!(
            describe(
                json!({ "genres": ["A", "B"] }),
                MetadataEditField::Genres,
                &t
            ),
            "A, B"
        );
        assert_eq!(
            describe(json!({ "genres": [] }), MetadataEditField::Genres, &t),
            "(none)"
        );
        assert_eq!(
            describe(json!({}), MetadataEditField::Genres, &t),
            "(not set)"
        );
        assert_eq!(
            describe(
                json!({ "localPlayers": 0 }),
                MetadataEditField::LocalPlayers,
                &t
            ),
            "(none)"
        );
        assert_eq!(
            describe(
                json!({ "controls": { "controller": "full", "vr": "none" } }),
                MetadataEditField::Controls,
                &t
            ),
            "Full Controller Support"
        );
        assert_eq!(
            describe(
                json!({ "hltb": { "main": 8.25, "completionist": 20 } }),
                MetadataEditField::Hltb,
                &t
            ),
            "Main 8.3 h, Completionist 20 h"
        );
        assert_eq!(
            describe(
                json!({ "reviewScore": { "score": 91, "source": "steam" } }),
                MetadataEditField::ReviewScore,
                &t
            ),
            "91 (Steam)"
        );
        assert_eq!(
            describe(
                json!({ "reviewScore": { "score": 96, "source": "gmr" } }),
                MetadataEditField::ReviewScore,
                &t
            ),
            "96 (Final Score)"
        );
        assert_eq!(
            describe(
                json!({ "description": "x".repeat(200) }),
                MetadataEditField::Description,
                &t
            )
            .encode_utf16()
            .count(),
            160
        );
    }
}

mod describe_metadata_value_controls {
    use super::*;

    fn d(controls: &ControlsEdit, t: &Translate) -> String {
        describe_metadata_value(
            Some(&MetadataEdit {
                controls: Some(controls.clone()),
                ..Default::default()
            }),
            MetadataEditField::Controls,
            t,
        )
    }

    #[test]
    fn names_the_picks_the_edit_sheet_rows_show_in_their_order() {
        let t = t();
        let each: Vec<String> = ["full", "partial", "keyboard", "vr", "touch", "lightgun"]
            .iter()
            .map(|p| d(&controls_from_picks(&[*p]), &t))
            .collect();
        assert_eq!(
            each,
            vec![
                "Full Controller Support",
                "Partial Controller Support",
                "Mouse & Keyboard",
                "VR only",
                "Touch",
                "Lightgun"
            ]
        );
        assert_eq!(
            d(&controls_from_picks(&["vr", "keyboard", "full"]), &t),
            "Full Controller Support, Mouse & Keyboard, VR"
        );
        assert_eq!(
            d(
                &controls(json!({ "controller": "full", "vr": "supported" })),
                &t
            ),
            "Full Controller Support, VR"
        );
        assert_eq!(
            d(&controls_from_picks(&["lightgun", "keyboard"]), &t),
            "Mouse & Keyboard, Lightgun"
        );
        let es = create_translator("es");
        assert_eq!(
            d(&controls_from_picks(&["full", "keyboard"]), &es),
            "Compatibilidad total con mando, Ratón y teclado"
        );
        assert_eq!(
            d(&controls_from_picks(&["lightgun"]), &es),
            "Pistola de luz"
        );
    }

    #[test]
    fn reads_a_hand_written_vr_only_entry_with_a_keyboard_or_controller_as_plain_vr_not_vr_only() {
        let t = t();
        let d = |value: Value| d(&controls(value), &t);
        assert_eq!(
            d(json!({ "controller": "none", "vr": "only", "keyboard": true })),
            "Mouse & Keyboard, VR"
        );
        assert_eq!(
            d(json!({ "controller": "full", "vr": "only" })),
            "Full Controller Support, VR"
        );
        // VR only with nothing else that plays it, or beside Touch / Lightgun only, stays "VR only".
        assert_eq!(d(json!({ "controller": "none", "vr": "only" })), "VR only");
        assert_eq!(
            d(json!({ "controller": "none", "vr": "only", "touch": true })),
            "VR only, Touch"
        );
    }

    #[test]
    fn takes_a_false_touch_or_keyboard_as_the_same_as_none() {
        let t = t();
        assert!(same(
            json!({ "controller": "full", "vr": "none", "touch": false, "keyboard": false }),
            json!({ "controller": "full", "vr": "none" })
        ));
        assert!(!same(
            json!({ "controller": "full", "vr": "none", "keyboard": true }),
            json!({ "controller": "full", "vr": "none" })
        ));
        assert_eq!(
            diff_metadata_fields(
                Some(&edit(
                    json!({ "controls": { "controller": "full", "vr": "none" } })
                )),
                Some(&edit(
                    json!({ "controls": { "controller": "full", "vr": "none", "keyboard": true } })
                )),
                &t
            ),
            vec![MetadataFieldChange {
                field: MetadataEditField::Controls,
                label: "Controls".to_string(),
                before: "Full Controller Support".to_string(),
                after: "Full Controller Support, Mouse & Keyboard".to_string(),
            }]
        );
    }
}

mod diff_metadata_fields_merge_metadata_fields {
    use super::*;

    #[test]
    fn lists_only_the_fields_that_differ_in_the_sheet_order() {
        let t = t();
        let changes = diff_metadata_fields(
            Some(&edit(json!({ "genres": ["A"], "hltb": { "main": 1 } }))),
            Some(&edit(
                json!({ "hltb": { "main": 1 }, "genres": ["B"], "title": "T" }),
            )),
            &t,
        );
        assert_eq!(
            changes.iter().map(|c| c.field).collect::<Vec<_>>(),
            vec![MetadataEditField::Title, MetadataEditField::Genres]
        );
        assert_eq!(
            changes[1],
            MetadataFieldChange {
                field: MetadataEditField::Genres,
                label: "Genres".to_string(),
                before: "A".to_string(),
                after: "B".to_string(),
            }
        );
    }

    #[test]
    fn compares_objects_regardless_of_key_order() {
        assert!(same(
            json!({ "main": 1, "extra": 2 }),
            json!({ "extra": 2, "main": 1 })
        ));
        assert!(!same(json!(["a", "b"]), json!(["b", "a"])));
    }

    #[test]
    fn replaces_whole_fields() {
        assert_eq!(
            merge_metadata_fields(
                Some(&edit(
                    json!({ "hltb": { "main": 1, "extra": 2 }, "genres": ["A"] })
                )),
                &edit(json!({ "hltb": { "main": 3 } }))
            ),
            edit(json!({ "hltb": { "main": 3 }, "genres": ["A"] }))
        );
    }
}

/// Not in the TS tests: what `toLocaleTimeString(locale, { hour: 'numeric', minute: '2-digit' })` gives in Node.
mod locale_clock_time_ {
    use super::*;

    #[test]
    fn writes_a_clock_time_as_intl_does_in_each_language() {
        let at = |hour: u32, minute: u32| {
            Utc.with_ymd_and_hms(2026, 11, 17, hour, minute, 0)
                .single()
                .expect("a date")
        };
        for (locale, morning, afternoon) in [
            ("en-US", "1:05 AM", "1:05 PM"),
            ("en-GB", "1:05", "13:05"),
            ("de-DE", "1:05", "13:05"),
            ("fr-CA", "1 h 05", "13 h 05"),
            ("es_MX.UTF-8", "1:05 a.m.", "1:05 p.m."),
            ("ko-KR", "오전 1:05", "오후 1:05"),
            ("zh-TW", "上午1:05", "下午1:05"),
            ("ar-EG", "١:٠٥ ص", "١:٠٥ م"),
            // A language ICU does not know: English, as Intl falls back to here.
            ("xx-YY", "1:05 AM", "1:05 PM"),
        ] {
            assert_eq!(
                locale_clock_time(&at(1, 5), Some(locale)),
                morning,
                "{locale}"
            );
            assert_eq!(
                locale_clock_time(&at(13, 5), Some(locale)),
                afternoon,
                "{locale}"
            );
        }
        assert_eq!(locale_clock_time(&at(0, 0), Some("en-US")), "12:00 AM");
        assert_eq!(locale_clock_time(&at(12, 0), Some("en-US")), "12:00 PM");
        assert_eq!(locale_clock_time(&at(0, 0), Some("de")), "0:00");
    }
}
