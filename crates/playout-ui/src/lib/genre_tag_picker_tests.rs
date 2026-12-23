use std::collections::HashSet;

use playout_shared::metadata_edit::{MetadataEdit, MetadataEditField, MetadataLayers};
use playout_shared::types::Game;
use serde_json::{json, Value};

use super::genre_tag_picker::*;
use super::metadata_form::{fallback_form, form_save, shown_form, FormSave, MetadataForm};
use super::platforms::base_collator;
use super::steam_tags::{genre_filter_ids_of, TAG_FILTERS};
use crate::testing::ui_test;

fn lists(genres: &str, tags: &str) -> GenreTagLists {
    GenreTagLists {
        genres: genres.to_string(),
        tags: tags.to_string(),
    }
}

fn all_rows(form: &GenreTagLists, bases: &[GenreTagLists]) -> Vec<GenreTagRow> {
    let GenreTagRows { choices, others } = genre_tag_rows(form, bases);
    choices.into_iter().chain(others).collect()
}

fn checked_ids(form: &GenreTagLists) -> Vec<String> {
    all_rows(form, &[])
        .into_iter()
        .filter(|r| r.checked)
        .map(|r| r.id)
        .collect()
}

fn row_of(form: &GenreTagLists, id: &str, bases: &[GenreTagLists]) -> GenreTagRow {
    all_rows(form, bases)
        .into_iter()
        .find(|r| r.id == id)
        .unwrap_or_else(|| panic!("no row {id}"))
}

fn labels(rows: &[GenreTagRow]) -> Vec<&str> {
    rows.iter().map(|r| r.label.as_str()).collect()
}

// Genres & Tags rows

#[test]
fn lists_every_filters_genre_choice_alphabetically_ticked_by_any_spelling_in_either_list() {
    ui_test(async {
        let form = lists("Role-playing (RPG), Indie", "Sci-fi, Atmospheric, Action");
        let GenreTagRows { choices, others } = genre_tag_rows(&form, &[]);
        assert_eq!(choices.len(), TAG_FILTERS.len());
        let mut sorted = labels(&choices);
        let collator = base_collator(None);
        sorted.sort_by(|a, b| collator.compare(a, b));
        assert_eq!(labels(&choices), sorted);
        let checked: HashSet<String> = checked_ids(&form).into_iter().collect();
        let expected = [
            "rpg",
            "science fiction",
            "action",
            "other:indie",
            "other:atmospheric",
        ];
        assert_eq!(checked, expected.map(String::from).into());
        assert_eq!(checked_ids(&form).len(), 5);
        // The genres and tags that are no choice come after, alphabetical, by the game's own spelling.
        assert_eq!(labels(&others), ["Atmospheric", "Indie"]);
    });
}

#[test]
fn ticks_what_filters_genre_finds_the_game_by() {
    ui_test(async {
        let genres = ["Role-Playing", "Platform", "Sport"];
        let tags = ["Sci-fi", "Simulation", "Indie"];
        let game: Game = serde_json::from_value(json!({
            "id": "game",
            "source": "steam",
            "externalId": "game",
            "platformId": "steam",
            "title": "game",
            "sortTitle": "game",
            "installed": true,
            "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
            "tracking": { "mode": "none" },
            "hidden": false,
            "favorite": false,
            "playtimeMinutes": 0,
            "playCount": 0,
            "addedAt": "2026-01-01T00:00:00.000Z",
            "metadata": {
                "genres": genres,
                "steamTags": { "tags": tags, "updatedAt": "2026-01-01T00:00:00.000Z" }
            },
            "media": {},
            "metadataStatus": "none",
            "user": {}
        }))
        .expect("a game");
        let mut from_filters: Vec<String> = genre_filter_ids_of(&game).into_iter().collect();
        from_filters.sort();
        let mut ticked: Vec<String> = checked_ids(&lists(&genres.join(", "), &tags.join(", ")))
            .into_iter()
            .filter(|id| !id.starts_with("other:"))
            .collect();
        ticked.sort();
        assert_eq!(ticked, from_filters);
    });
}

#[test]
fn keeps_an_unticked_other_genre_listed_from_the_values_the_sheet_opened_with() {
    ui_test(async {
        let others = genre_tag_rows(&lists("", ""), &[lists("Indie", "")]).others;
        assert_eq!(
            others,
            [GenreTagRow {
                id: "other:indie".to_string(),
                label: "Indie".to_string(),
                checked: false,
                filter: None
            }]
        );
    });
}

#[test]
fn sums_up_the_ticked_rows_in_the_game_order() {
    ui_test(async {
        assert_eq!(genre_tag_summary(&lists("", ""), None), "None");
        assert_eq!(
            genre_tag_summary(&lists("Role-playing (RPG)", ""), None),
            "Role Playing Game (RPG)"
        );
        assert_eq!(
            genre_tag_summary(
                &lists("Action, RPG", "RPG, Indie, Sci-fi, Atmospheric"),
                None
            ),
            "Action, Role Playing Game (RPG) +3"
        );
    });
}

// toggling Genres & Tags

#[test]
fn adds_a_choice_not_ticked_to_the_genres() {
    ui_test(async {
        let form = lists("Action", "Indie");
        assert_eq!(
            toggle_genre_tag(&form, &row_of(&form, "puzzle", &[]), &[]),
            lists("Action, Puzzle", "Indie")
        );
    });
}

#[test]
fn removes_every_spelling_of_a_ticked_choice_from_both_lists_tags_keeping_their_order() {
    ui_test(async {
        let form = lists(
            "Role-playing (RPG), Adventure",
            "Atmospheric, RPG, Story Rich, Role-Playing",
        );
        assert_eq!(
            toggle_genre_tag(&form, &row_of(&form, "rpg", &[]), &[]),
            lists("Adventure", "Atmospheric, Story Rich")
        );
        let scifi = lists("Science Fiction", "Space, Sci-fi");
        assert_eq!(
            toggle_genre_tag(&scifi, &row_of(&scifi, "science fiction", &[]), &[]),
            lists("", "Space")
        );
    });
}

#[test]
fn removes_an_other_genre_or_tag_from_both_lists() {
    ui_test(async {
        let form = lists("Indie, Action", "indie, Atmospheric");
        assert_eq!(
            toggle_genre_tag(&form, &row_of(&form, "other:indie", &[]), &[]),
            lists("Action", "Atmospheric")
        );
    });
}

#[test]
fn ticked_again_a_choice_gets_its_own_strings_back_in_their_places_nothing_changed() {
    ui_test(async {
        let base = lists(
            "Role-playing (RPG), Adventure",
            "Atmospheric, RPG, Story Rich",
        );
        let bases = [base.clone()];
        let off = toggle_genre_tag(&base, &row_of(&base, "rpg", &bases), &bases);
        let on = toggle_genre_tag(&off, &row_of(&off, "rpg", &bases), &bases);
        assert_eq!(on, base);
        let atmospheric = "other:atmospheric";
        let tag_off = toggle_genre_tag(&base, &row_of(&base, atmospheric, &bases), &bases);
        assert_eq!(tag_off.tags, "RPG, Story Rich");
        let tag_on = toggle_genre_tag(&tag_off, &row_of(&tag_off, atmospheric, &bases), &bases);
        assert_eq!(tag_on.tags, "Atmospheric, RPG, Story Rich");
    });
}

#[test]
fn maps_one_string_to_its_row() {
    assert_eq!(genre_tag_row_id(" role-playing "), "rpg");
    assert_eq!(genre_tag_row_id("Indie"), "other:indie");
}

// Genres & Tags saves

fn edit(value: Value) -> MetadataEdit {
    serde_json::from_value(value).expect("an edit")
}

fn layers(local: Value) -> MetadataLayers {
    MetadataLayers {
        key: Some("steam-620".to_string()),
        scraped: edit(json!({
            "genres": ["Role-playing (RPG)", "Indie"],
            "tags": ["Sci-fi", "RPG", "Atmospheric"]
        })),
        cloud: None,
        local: edit(local),
    }
}

/// `{ ...form, ...toggleGenreTag(form, row, bases) }`, the bases being what the sheet opened with.
fn toggled(form: &MetadataForm, id: &str, layers: &MetadataLayers) -> MetadataForm {
    let bases = [
        GenreTagLists::from(&shown_form(layers)),
        GenreTagLists::from(&fallback_form(layers)),
    ];
    let form_lists = GenreTagLists::from(form);
    let row = row_of(&form_lists, id, &bases);
    let mut next = form.clone();
    toggle_genre_tag(&form_lists, &row, &bases).apply_to(&mut next);
    next
}

#[track_caller]
fn assert_saves(form: &MetadataForm, layers: &MetadataLayers, expected: Value) {
    let FormSave { edit: saved, clear } =
        form_save(form, layers, &HashSet::new()).expect("a form that saves");
    assert_eq!(saved, edit(expected));
    assert!(clear.is_empty(), "{clear:?}");
}

#[test]
fn saves_nothing_when_the_dropdown_is_left_alone_or_a_row_is_toggled_twice() {
    ui_test(async {
        let layers = layers(json!({}));
        let form = shown_form(&layers);
        assert_saves(&form, &layers, json!({}));
        let once = toggled(&form, "rpg", &layers);
        let twice = toggled(&once, "rpg", &layers);
        assert_saves(&twice, &layers, json!({}));
    });
}

#[test]
fn a_ticked_choice_is_a_genres_edit_only() {
    ui_test(async {
        let layers = layers(json!({}));
        let next = toggled(&shown_form(&layers), "puzzle", &layers);
        assert_saves(
            &next,
            &layers,
            json!({ "genres": ["Role-playing (RPG)", "Indie", "Puzzle"] }),
        );
    });
}

#[test]
fn an_unticked_choice_edits_the_genres_and_the_tags_that_had_it() {
    ui_test(async {
        let layers = layers(json!({}));
        let next = toggled(&shown_form(&layers), "rpg", &layers);
        assert_saves(
            &next,
            &layers,
            json!({ "genres": ["Indie"], "tags": ["Sci-fi", "Atmospheric"] }),
        );
    });
}

#[test]
fn reset_of_both_fields_clears_the_own_edits() {
    ui_test(async {
        let own = layers(json!({ "genres": ["Puzzle"], "tags": ["Puzzle"] }));
        let reset = HashSet::from([MetadataEditField::Genres, MetadataEditField::Tags]);
        let saved = form_save(&fallback_form(&own), &own, &reset).expect("a form that saves");
        assert_eq!(saved.edit, MetadataEdit::default());
        assert_eq!(
            saved.clear,
            [MetadataEditField::Genres, MetadataEditField::Tags]
        );
    });
}

// Genres & Tags search suggestions

fn suggested(query: &str, form: &GenreTagLists, bases: &[GenreTagLists]) -> Vec<String> {
    genre_tag_suggestions(query, form, bases, None)
        .into_iter()
        .map(|r| r.label)
        .collect()
}

const NOTHING: [&str; 0] = [];

#[test]
fn lists_names_starting_with_the_text_then_a_word_starting_with_it_then_other_matches() {
    ui_test(async {
        let none = lists("", "");
        assert_eq!(
            suggested("rpg", &none, &[]),
            [
                "Role Playing Game (RPG)",
                "Action RPG",
                "Japan Role Playing Game"
            ]
        );
        assert_eq!(suggested("cl", &none, &[]), ["Classic", "Point & Click"]);
        assert_eq!(
            suggested("puzzle", &none, &[]),
            ["Puzzle", "Puzzle Platformer"]
        );
        // A renamed choice is still found by its short name.
        assert_eq!(suggested("fps", &none, &[]), ["1st-Person Shooter"]);
        assert_eq!(suggested("jrpg", &none, &[]), ["Japan Role Playing Game"]);
    });
}

#[test]
fn ignores_case_and_accents_in_the_text_and_in_the_names() {
    ui_test(async {
        let none = lists("", "");
        assert_eq!(suggested("  ÁCTION", &none, &[]), ["Action", "Action RPG"]);
        let bases = [lists("Acción", "")];
        assert_eq!(suggested("accion", &none, &bases), ["Acción"]);
        assert_eq!(suggested("ACCIÓN", &none, &bases), ["Acción"]);
    });
}

#[test]
fn leaves_out_what_the_game_already_has_by_any_spelling() {
    ui_test(async {
        let form = lists("Role-playing (RPG), Acción", "Sci-fi");
        assert_eq!(
            suggested("rpg", &form, &[]),
            ["Action RPG", "Japan Role Playing Game"]
        );
        assert_eq!(suggested("science", &form, &[]), NOTHING);
        assert_eq!(suggested("acc", &form, &[form.clone()]), NOTHING);
    });
}

#[test]
fn shows_at_most_8_and_nothing_for_an_empty_text_or_no_match() {
    ui_test(async {
        let none = lists("", "");
        let many = suggested("a", &none, &[]);
        assert_eq!(GENRE_TAG_SUGGESTIONS_MAX, 8);
        assert_eq!(many.len(), 8);
        assert_eq!(many[..4], ["Action", "Action RPG", "Adventure", "Anime"]);
        assert_eq!(suggested("", &none, &[]), NOTHING);
        assert_eq!(suggested("   ", &none, &[]), NOTHING);
        assert_eq!(suggested("zzzz", &none, &[]), NOTHING);
    });
}

#[test]
fn gives_rows_the_dropdown_toggle_adds() {
    ui_test(async {
        let none = lists("", "");
        let rpg = &genre_tag_suggestions("rpg", &none, &[], None)[0];
        assert_eq!(toggle_genre_tag(&none, rpg, &[]), lists("RPG", ""));
    });
}
