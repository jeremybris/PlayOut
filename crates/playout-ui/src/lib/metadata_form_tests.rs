use std::collections::HashSet;

use playout_shared::metadata_edit::{
    apply_edit_to_metadata, controls_from_picks, editable_values, ControlsEdit, ControlsOption,
    DifficultyEdit, MetadataEdit, MetadataEditField, MetadataEditHltb, MetadataEditReviewScore,
    MetadataLayers, MetadataOrigin, ReviewSource, CONTROLS_OPTIONS, CONTROLS_ROWS,
};
use playout_shared::types::{DifficultyLevel, Game, GameMetadata};
use serde_json::{json, Value};

use super::metadata_form::{
    controls_all_none_keeps, controls_rows, fallback_form, field_changed, field_edit, field_origin,
    form_save, layers_after_save, no_controls_picked, shown_form, with_console_controls, FormSave,
    MetadataForm,
};

fn edit(value: Value) -> MetadataEdit {
    serde_json::from_value(value).expect("an edit")
}

fn layers() -> MetadataLayers {
    MetadataLayers {
        key: Some("steam-620".to_string()),
        scraped: edit(json!({
            "title": "Portal 2",
            "description": "Scraped",
            "developers": ["Valve"],
            "hltb": { "main": 8, "extra": 13 },
            "reviewScore": { "score": 98, "source": "steam" },
            "controls": { "controller": "full", "vr": "none" }
        })),
        cloud: Some(edit(
            json!({ "description": "Cloud", "genres": ["Puzzle"] }),
        )),
        local: edit(json!({ "developers": ["Valve Corporation"], "localPlayers": 2 })),
    }
}

fn no_resets() -> HashSet<MetadataEditField> {
    HashSet::new()
}

fn save(form: &MetadataForm, layers: &MetadataLayers) -> FormSave {
    form_save(form, layers, &no_resets()).expect("a valid form")
}

fn save_with(
    form: &MetadataForm,
    layers: &MetadataLayers,
    resets: &[MetadataEditField],
) -> FormSave {
    form_save(form, layers, &resets.iter().copied().collect()).expect("a valid form")
}

/// `{ edit, clear }`.
fn plan(value: Value, clear: &[MetadataEditField]) -> FormSave {
    FormSave {
        edit: edit(value),
        clear: clear.to_vec(),
    }
}

fn refusal(form: &MetadataForm, field: MetadataEditField) -> String {
    field_edit(form, field)
        .expect_err("not a valid field")
        .to_string()
}

#[test]
fn metadata_form_shows_the_local_edit_over_the_cloud_over_the_scraped_values() {
    let layers = layers();
    let form = shown_form(&layers);
    assert_eq!(form.description, "Cloud");
    assert_eq!(form.developers, "Valve Corporation");
    assert_eq!(form.genres, "Puzzle");
    assert_eq!(form.local_players, "2");
    assert_eq!(form.hltb_main, "8");
    assert_eq!(form.hltb_completionist, "");
    assert_eq!(form.score, "98");
    assert_eq!(fallback_form(&layers).developers, "Valve");
    assert_eq!(
        field_origin(&layers, MetadataEditField::Developers),
        MetadataOrigin::Local
    );
    assert_eq!(
        field_origin(&layers, MetadataEditField::Genres),
        MetadataOrigin::Cloud
    );
    assert_eq!(
        field_origin(&layers, MetadataEditField::Title),
        MetadataOrigin::Scraped
    );
}

#[test]
fn metadata_form_saves_only_the_changed_fields() {
    let layers = layers();
    let form = MetadataForm {
        genres: "Puzzle,  Co-op".to_string(),
        hltb_extra: "14.5".to_string(),
        title: "Portal 2".to_string(),
        ..shown_form(&layers)
    };
    assert!(field_changed(&form, &layers, MetadataEditField::Genres));
    // Spacing in a list is not a change.
    let spaced = MetadataForm {
        developers: " Valve Corporation ,".to_string(),
        ..form.clone()
    };
    assert!(!field_changed(
        &spaced,
        &layers,
        MetadataEditField::Developers
    ));
    assert_eq!(
        save(&form, &layers),
        plan(
            json!({ "genres": ["Puzzle", "Co-op"], "hltb": { "main": 8, "extra": 14.5 } }),
            &[]
        )
    );
}

#[test]
fn metadata_form_clears_a_reset_field_and_saves_a_reset_field_changed_again() {
    let layers = layers();
    let reset = MetadataForm {
        developers: "Valve".to_string(),
        local_players: "2".to_string(),
        ..shown_form(&layers)
    };
    assert_eq!(
        save_with(&reset, &layers, &[MetadataEditField::Developers]),
        plan(json!({}), &[MetadataEditField::Developers])
    );
    let typed_again = MetadataForm {
        developers: "Valve, Hidden Path".to_string(),
        ..reset
    };
    assert_eq!(
        save_with(&typed_again, &layers, &[MetadataEditField::Developers]),
        plan(json!({ "developers": ["Valve", "Hidden Path"] }), &[])
    );
}

#[test]
fn metadata_form_checks_dates_and_numbers() {
    let form = shown_form(&layers());
    let dated = |date: &str| MetadataForm {
        release_date: date.to_string(),
        ..form.clone()
    };
    let date_refusal = |date: &str| refusal(&dated(date), MetadataEditField::ReleaseDate);
    assert!(date_refusal("1/2/2011").contains("YYYY-MM-DD"));
    assert!(date_refusal("2011-13").contains("month 01-12"));
    assert!(date_refusal("2011-04-00").contains("day 01-31"));
    assert_eq!(
        field_edit(&dated("2011-04"), MetadataEditField::ReleaseDate).unwrap(),
        edit(json!({ "releaseDate": "2011-04" }))
    );
    let ten = MetadataForm {
        hltb_main: "ten".to_string(),
        ..form.clone()
    };
    assert!(refusal(&ten, MetadataEditField::Hltb).contains("hours"));
    let scored = |score: &str, source: ReviewSource| MetadataForm {
        score: score.to_string(),
        score_source: source,
        ..form.clone()
    };
    assert!(refusal(
        &scored("120", ReviewSource::Steam),
        MetadataEditField::ReviewScore
    )
    .contains("0 to 100"));
    assert_eq!(
        field_edit(
            &scored("", ReviewSource::Steam),
            MetadataEditField::ReviewScore
        )
        .unwrap()
        .review_score,
        Some(MetadataEditReviewScore {
            score: None,
            source: Some(ReviewSource::Steam)
        })
    );
    assert_eq!(
        field_edit(
            &scored("93", ReviewSource::Gmr),
            MetadataEditField::ReviewScore
        )
        .unwrap(),
        edit(json!({ "reviewScore": { "score": 93, "source": "gmr" } }))
    );
    let partial = MetadataForm {
        controls: vec![
            ControlsOption::Partial,
            ControlsOption::None,
            ControlsOption::None,
        ],
        ..form.clone()
    };
    assert_eq!(
        field_edit(&partial, MetadataEditField::Controls).unwrap(),
        edit(json!({ "controls": { "controller": "partial", "vr": "none" } }))
    );
}

#[test]
fn metadata_form_treats_an_emptied_title_as_removing_the_own_title_never_as_an_empty_title() {
    let layers = layers();
    let mut own = layers.clone();
    own.local.title = Some("My Portal".to_string());
    let titled = |layers: &MetadataLayers, title: &str| MetadataForm {
        title: title.to_string(),
        ..shown_form(layers)
    };
    assert_eq!(
        save(&titled(&own, "  "), &own),
        plan(json!({}), &[MetadataEditField::Title])
    );
    // No own title: nothing to remove and nothing sent.
    assert_eq!(save(&titled(&layers, ""), &layers), plan(json!({}), &[]));
    assert!(refusal(&titled(&layers, " "), MetadataEditField::Title).contains("title"));
}

#[test]
fn metadata_form_sends_nothing_again_after_a_saved_plan_a_retry_after_a_later_step_failed() {
    let layers = layers();
    let form = MetadataForm {
        genres: "Puzzle, Co-op".to_string(),
        developers: "Valve".to_string(),
        ..shown_form(&layers)
    };
    let saved = save_with(&form, &layers, &[MetadataEditField::Developers]);
    assert_eq!(
        saved,
        plan(
            json!({ "genres": ["Puzzle", "Co-op"] }),
            &[MetadataEditField::Developers]
        )
    );
    let after = layers_after_save(&layers, &saved);
    assert_eq!(
        after.local,
        edit(json!({ "genres": ["Puzzle", "Co-op"], "localPlayers": 2 }))
    );
    assert_eq!(save(&shown_form(&after), &after), FormSave::default());
    assert_eq!(
        save_with(&form, &after, &[MetadataEditField::Developers]),
        FormSave::default()
    );
}

// metadata form: controls

fn plain(scraped: Value, local: Value) -> MetadataLayers {
    MetadataLayers {
        key: Some("steam-620".to_string()),
        scraped: edit(scraped),
        cloud: None,
        local: edit(local),
    }
}

fn options(picks: &[&str]) -> Vec<ControlsOption> {
    picks
        .iter()
        .map(|p| p.parse().expect("a controls option"))
        .collect()
}

fn with_controls(form: MetadataForm, picks: &[&str]) -> MetadataForm {
    MetadataForm {
        controls: options(picks),
        ..form
    }
}

#[test]
fn controls_has_three_rows_mouse_and_keyboard_alone_for_a_game_without_controls() {
    assert_eq!(CONTROLS_ROWS, 3);
    assert_eq!(
        shown_form(&plain(json!({}), json!({}))).controls,
        options(&["keyboard", "none", "none"])
    );
    assert_eq!(
        controls_rows(&options(&["vr", "full"])),
        options(&["full", "vr", "none"])
    );
}

#[test]
fn controls_saves_each_of_the_7_options_picked_in_any_row() {
    let layers = plain(json!({}), json!({}));
    let base = shown_form(&layers);
    for row in 0..3 {
        let saved: Vec<MetadataEdit> = CONTROLS_OPTIONS
            .iter()
            .map(|option| {
                let mut form = with_controls(base.clone(), &["none", "none", "none"]);
                form.controls[row] = *option;
                save(&form, &layers).edit
            })
            .collect();
        assert_eq!(
            saved,
            [
                // None in all three rows: nothing to save (and no own edit to remove).
                json!({}),
                json!({ "controls": { "controller": "full", "vr": "none" } }),
                json!({ "controls": { "controller": "partial", "vr": "none" } }),
                // Mouse & Keyboard is what the game shows already.
                json!({}),
                json!({ "controls": { "controller": "none", "vr": "only" } }),
                json!({ "controls": { "controller": "none", "vr": "none", "touch": true } }),
                json!({ "controls": { "controller": "none", "vr": "none", "lightgun": true } }),
            ]
            .map(edit),
            "row {row}"
        );
    }
}

#[test]
fn controls_round_trips_form_edit_applied_metadata_form_again() {
    for picked in [
        ["full", "keyboard", "vr"],
        ["vr", "none", "none"],
        ["touch", "keyboard", "none"],
        ["lightgun", "none", "none"],
        ["lightgun", "keyboard", "full"],
        ["partial", "touch", "lightgun"],
        ["vr", "touch", "lightgun"],
        ["keyboard", "vr", "none"],
        ["full", "vr", "none"],
    ] {
        // From a game whose metadata is something else, so the pick is always a change.
        let layers = plain(
            json!({ "controls": { "controller": "partial", "vr": "only", "keyboard": true } }),
            json!({}),
        );
        let picks = options(&picked);
        let saved = save(&with_controls(shown_form(&layers), &picked), &layers);
        assert_eq!(
            saved,
            FormSave {
                edit: MetadataEdit {
                    controls: Some(controls_from_picks(&picks)),
                    ..Default::default()
                },
                clear: Vec::new()
            },
            "{picked:?}"
        );
        let mut game: Game = serde_json::from_value(json!({
            "id": "steam:620",
            "source": "steam",
            "externalId": "620",
            "platformId": "steam",
            "title": "Portal 2",
            "sortTitle": "portal 2",
            "installed": true,
            "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
            "tracking": { "mode": "none" },
            "hidden": false,
            "favorite": false,
            "playtimeMinutes": 0,
            "playCount": 0,
            "addedAt": "2026-01-01T00:00:00.000Z",
            "metadata": {},
            "media": {},
            "metadataStatus": "none",
            "user": {}
        }))
        .expect("a game");
        game.metadata = apply_edit_to_metadata(&GameMetadata::default(), &saved.edit, None);
        let back = shown_form(&MetadataLayers {
            scraped: editable_values(&game),
            ..plain(json!({}), json!({}))
        });
        let kept: Vec<ControlsOption> = picks
            .iter()
            .copied()
            .filter(|p| *p != ControlsOption::None)
            .collect();
        assert_eq!(back.controls, controls_rows(&kept), "{picked:?}");
        // Saved again unchanged: nothing is sent.
        let after = layers_after_save(&layers, &saved);
        assert_eq!(
            save(&shown_form(&after), &after),
            FormSave::default(),
            "{picked:?}"
        );
    }
}

#[test]
fn controls_compares_the_rows_as_a_set_order_and_repeats_change_nothing() {
    let scraped = plain(
        json!({ "controls": { "controller": "full", "vr": "supported" } }),
        json!({}),
    );
    let shown = shown_form(&scraped);
    assert_eq!(shown.controls, options(&["full", "vr", "none"]));
    assert!(!field_changed(
        &shown,
        &scraped,
        MetadataEditField::Controls
    ));
    assert_eq!(save(&shown, &scraped).edit, edit(json!({})));
    for picks in [
        ["vr", "full", "none"],
        ["none", "vr", "full"],
        ["full", "full", "vr"],
        ["vr", "vr", "full"],
    ] {
        let form = with_controls(shown.clone(), &picks);
        assert!(
            !field_changed(&form, &scraped, MetadataEditField::Controls),
            "{picks:?}"
        );
        assert_eq!(save(&form, &scraped).edit, edit(json!({})), "{picks:?}");
    }
    assert_eq!(
        save(
            &with_controls(shown.clone(), &["full", "vr", "keyboard"]),
            &scraped
        )
        .edit,
        edit(json!({ "controls": { "controller": "full", "vr": "supported", "keyboard": true } }))
    );
    // A repeat is one pick: two Lightgun rows are a light-gun game.
    assert_eq!(
        field_edit(
            &with_controls(shown, &["lightgun", "lightgun", "none"]),
            MetadataEditField::Controls
        )
        .unwrap(),
        edit(json!({ "controls": { "controller": "none", "vr": "none", "lightgun": true } }))
    );
}

#[test]
fn controls_takes_three_none_rows_as_reset_an_own_edit_goes_nothing_else_is_saved() {
    let own = plain(
        json!({ "controls": { "controller": "full", "vr": "none" } }),
        json!({ "controls": { "controller": "none", "vr": "none", "lightgun": true } }),
    );
    assert_eq!(
        shown_form(&own).controls,
        options(&["lightgun", "none", "none"])
    );
    let none = ["none", "none", "none"];
    assert_eq!(
        save(&with_controls(shown_form(&own), &none), &own),
        plan(json!({}), &[MetadataEditField::Controls])
    );
    let scraped = plain(
        json!({ "controls": { "controller": "full", "vr": "none" } }),
        json!({}),
    );
    let emptied = with_controls(shown_form(&scraped), &none);
    assert_eq!(save(&emptied, &scraped), plan(json!({}), &[]));
    assert!(no_controls_picked(&options(&none)));
    assert!(refusal(&emptied, MetadataEditField::Controls).contains("Pick at least one control"));
}

#[test]
fn controls_reads_each_kind_of_existing_controls_as_its_rows() {
    let shown = |controls: Value| -> Vec<ControlsOption> {
        shown_form(&plain(json!({ "controls": controls }), json!({}))).controls
    };
    for (controls, rows) in [
        (
            json!({ "controller": "none", "vr": "none", "touch": true }),
            vec!["touch", "none", "none"],
        ),
        (
            json!({ "controller": "full", "vr": "none", "keyboard": true }),
            vec!["full", "keyboard", "none"],
        ),
        (
            json!({ "controller": "full", "vr": "supported", "keyboard": true }),
            vec!["full", "keyboard", "vr"],
        ),
        (
            json!({ "controller": "none", "vr": "only" }),
            vec!["vr", "none", "none"],
        ),
        (
            json!({ "controller": "partial", "vr": "none" }),
            vec!["partial", "none", "none"],
        ),
        (
            json!({ "controller": "none", "vr": "supported" }),
            vec!["keyboard", "vr", "none"],
        ),
        (
            json!({ "controller": "none", "vr": "none" }),
            vec!["keyboard", "none", "none"],
        ),
        // More picks than rows (only a hand-written cloud entry has them): a row each, none hidden.
        (
            json!({
                "controller": "full", "vr": "supported", "keyboard": true, "touch": true, "lightgun": true
            }),
            vec!["full", "keyboard", "vr", "touch", "lightgun"],
        ),
    ] {
        assert_eq!(shown(controls.clone()), options(&rows), "{controls}");
    }
}

// metadata form: console controls and three None rows

fn rom_layers() -> MetadataLayers {
    MetadataLayers {
        key: Some("rom-x".to_string()),
        scraped: edit(json!({ "title": "X" })),
        cloud: None,
        local: MetadataEdit::default(),
    }
}

fn picked(picks: &[&str]) -> Option<ControlsEdit> {
    Some(controls_from_picks(&options(picks)))
}

#[test]
fn starts_a_console_games_rows_on_full_controller_support_when_nothing_was_scraped() {
    let l = with_console_controls(&rom_layers());
    assert_eq!(
        shown_form(&l).controls,
        controls_rows(&[ControlsOption::Full])
    );
    // Left alone: nothing is saved.
    assert_eq!(save(&shown_form(&l), &l).edit, edit(json!({})));
    // Lightgun added beside it: saved with the controller kept.
    let form = MetadataForm {
        controls: controls_rows(&[ControlsOption::Full, ControlsOption::Lightgun]),
        ..shown_form(&l)
    };
    assert_eq!(
        save(&form, &l).edit,
        edit(json!({ "controls": { "controller": "full", "vr": "none", "lightgun": true } }))
    );
}

#[test]
fn keeps_a_console_games_scraped_or_edited_controls_as_they_are() {
    let mut scraped = rom_layers();
    scraped.scraped = MetadataEdit {
        controls: picked(&["lightgun"]),
        ..Default::default()
    };
    assert_eq!(with_console_controls(&scraped), scraped);
    let mut local = rom_layers();
    local.local.controls = picked(&["lightgun"]);
    assert_eq!(
        shown_form(&with_console_controls(&local)).controls,
        controls_rows(&[ControlsOption::Lightgun])
    );
}

#[test]
fn says_three_none_rows_keep_the_shown_controls_only_when_there_is_no_own_edit() {
    let layers = rom_layers();
    let none = MetadataForm {
        controls: controls_rows::<ControlsOption>(&[]),
        ..shown_form(&layers)
    };
    assert!(controls_all_none_keeps(&none, &layers));
    assert_eq!(save(&none, &layers), FormSave::default());
    let mut own = rom_layers();
    own.local.controls = picked(&["touch"]);
    assert!(!controls_all_none_keeps(&none, &own));
    assert_eq!(save(&none, &own).clear, [MetadataEditField::Controls]);
    assert!(!controls_all_none_keeps(&shown_form(&layers), &layers));
}

// metadata form: difficulty

fn with_difficulty(form: MetadataForm, difficulty: DifficultyEdit) -> MetadataForm {
    MetadataForm { difficulty, ..form }
}

#[test]
fn difficulty_is_default_medium_without_a_pick_and_saves_a_level_or_default_like_any_field() {
    let plain = MetadataLayers {
        key: Some("steam-268910".to_string()),
        ..Default::default()
    };
    let shown = shown_form(&plain);
    assert_eq!(shown.difficulty, DifficultyEdit::Default);
    assert_eq!(save(&shown, &plain).edit, edit(json!({})));
    assert_eq!(
        save(
            &with_difficulty(shown, DifficultyLevel::Hard.into()),
            &plain
        )
        .edit,
        edit(json!({ "difficulty": "hard" }))
    );
    // Over a cloud pick: Default is an edit of its own (''), which hides the cloud's pick.
    let cloud = MetadataLayers {
        cloud: Some(edit(json!({ "difficulty": "impossible" }))),
        ..plain
    };
    let shown = shown_form(&cloud);
    assert_eq!(shown.difficulty.as_str(), "impossible");
    assert_eq!(
        field_origin(&cloud, MetadataEditField::Difficulty),
        MetadataOrigin::Cloud
    );
    assert_eq!(
        save(&with_difficulty(shown, DifficultyEdit::Default), &cloud).edit,
        edit(json!({ "difficulty": "" }))
    );
    // The user's own pick: reset goes back to the cloud's.
    let local = MetadataLayers {
        local: edit(json!({ "difficulty": "easy" })),
        ..cloud
    };
    let shown = shown_form(&local);
    assert_eq!(shown.difficulty.as_str(), "easy");
    assert_eq!(
        save_with(
            &with_difficulty(shown, DifficultyLevel::Impossible.into()),
            &local,
            &[MetadataEditField::Difficulty]
        ),
        plan(json!({}), &[MetadataEditField::Difficulty])
    );
}

#[test]
fn difficulty_refuses_a_level_that_is_not_one() {
    // The form cannot hold one: it is refused where the text is read.
    assert!("nightmare".parse::<DifficultyEdit>().is_err());
    let form = with_difficulty(
        shown_form(&MetadataLayers::default()),
        DifficultyLevel::Story.into(),
    );
    assert_eq!(
        field_edit(&form, MetadataEditField::Difficulty).unwrap(),
        edit(json!({ "difficulty": "story" }))
    );
}

#[test]
fn difficulty_never_saves_or_sends_to_the_cloud_the_n_a_tools_label_of_a_utilities_game() {
    let tool = MetadataLayers {
        key: Some("steam-431960".to_string()),
        scraped: edit(json!({ "title": "Wallpaper Engine", "genres": ["Casual"] })),
        cloud: None,
        local: MetadataEdit::default(),
    };
    // Default: no pick, so nothing to save; the label stays a label.
    assert_eq!(shown_form(&tool).difficulty, DifficultyEdit::Default);
    assert_eq!(save(&shown_form(&tool), &tool).edit, edit(json!({})));
    assert!("tools".parse::<DifficultyEdit>().is_err());
}

// Of the port: the texts JavaScript's number formatting and `Number()` gave.
#[test]
fn numbers_are_written_and_read_as_javascript_did() {
    let layers = MetadataLayers {
        scraped: MetadataEdit {
            hltb: Some(MetadataEditHltb {
                main: Some(7.25),
                extra: Some(12.0),
                completionist: Some(0.0),
                solo: None,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let form = shown_form(&layers);
    assert_eq!(
        [
            &form.hltb_main,
            &form.hltb_extra,
            &form.hltb_completionist,
            &form.hltb_solo
        ],
        ["7.3", "12", "", ""]
    );
    use super::metadata_form::parse_number;
    assert_eq!(parse_number("  "), None);
    assert_eq!(parse_number("7,5"), Some(7.5));
    assert_eq!(parse_number("0x10"), Some(16.0));
    for text in ["1,000,5", "-1", "Infinity", "12 h", "0x"] {
        assert!(parse_number(text).is_some_and(f64::is_nan), "{text}");
    }
}

// Of the port: `trim()` also takes the byte order mark, which Rust's leaves.
#[test]
fn text_is_trimmed_as_javascript_did() {
    use super::metadata_form::{parse_number, split_list};
    assert_eq!(
        split_list("\u{feff}Action ,\u{a0}RPG;action"),
        ["Action", "RPG"]
    );
    assert_eq!(parse_number("\u{feff}12"), Some(12.0));
    let form = MetadataForm {
        title: "\u{feff} ".to_string(),
        ..shown_form(&layers())
    };
    assert_eq!(save(&form, &layers()), FormSave::default());
}
