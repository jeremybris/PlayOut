use std::collections::HashSet;

use serde_json::{json, Value};

use crate::custom_filters::{
    clean_filter_name, custom_filter_icon, filter_name_problem, new_custom_filter_id,
    normalize_custom_filters, CustomFilterIcon, FilterNameProblem, CUSTOM_FILTER_ICONS,
    MAX_CUSTOM_FILTERS, MAX_CUSTOM_FILTER_GAMES,
};
use crate::types::CustomFilter;

fn filter(id: &str, name: &str, icon: &str, game_ids: &[&str]) -> CustomFilter {
    CustomFilter {
        id: id.to_string(),
        name: name.to_string(),
        icon: icon.to_string(),
        game_ids: game_ids.iter().map(|g| g.to_string()).collect(),
        game_keys: None,
    }
}

// --- custom filter names -------------------------------------------------------------------------------------

fn filters() -> Vec<CustomFilter> {
    vec![filter("a", "Couch Co-op", "star", &[])]
}

#[test]
fn are_trimmed_with_inner_runs_of_spaces_made_one() {
    assert_eq!(clean_filter_name("  To   finish "), "To finish");
}

#[test]
fn must_not_be_empty_longer_than_40_characters_or_another_filters_any_case() {
    let filters = filters();
    assert_eq!(
        filter_name_problem("   ", &filters, None),
        Some(FilterNameProblem::Empty)
    );
    assert_eq!(
        filter_name_problem(&"x".repeat(41), &filters, None),
        Some(FilterNameProblem::TooLong)
    );
    assert_eq!(filter_name_problem(&"x".repeat(40), &filters, None), None);
    assert_eq!(
        filter_name_problem(" couch  co-op ", &filters, None),
        Some(FilterNameProblem::Taken)
    );
    // Renaming the filter itself to another case of its name is fine.
    assert_eq!(
        filter_name_problem("COUCH CO-OP", &filters, Some("a")),
        None
    );
}

// --- custom filter icons -------------------------------------------------------------------------------------

#[test]
fn are_forty_curated_ones_each_once_an_unknown_one_becomes_the_default() {
    assert_eq!(CUSTOM_FILTER_ICONS.len(), 40);
    assert_eq!(CUSTOM_FILTER_ICONS.iter().collect::<HashSet<_>>().len(), 40);
    assert_eq!(custom_filter_icon("skull").as_str(), "skull");
    assert_eq!(custom_filter_icon("nope").as_str(), "star");
    assert_eq!(custom_filter_icon(&json!(5)).as_str(), "star");
    // The enum and the list name the same icons in the same order.
    for (index, icon) in CustomFilterIcon::ALL.iter().enumerate() {
        assert_eq!(icon.as_str(), CUSTOM_FILTER_ICONS[index]);
    }
}

// --- newCustomFilterId ---------------------------------------------------------------------------------------

#[test]
fn is_fresh_every_time_and_never_one_taken() {
    let a = new_custom_filter_id(&[], Some(1000));
    let b = new_custom_filter_id(&[filter(&a, "A", "star", &[])], Some(1000));
    assert_ne!(a, b);
    assert!(a.starts_with("cf"));
    // 1000 in base 36 is "rs": the id is "cf" + the time + the session's counter.
    assert!(a.starts_with("cfrs"));
}

// --- normalizeCustomFilters ----------------------------------------------------------------------------------

#[test]
fn keeps_good_filters_and_repairs_or_drops_bad_ones_entry_by_entry() {
    assert!(normalize_custom_filters(&json!("x")).is_empty());
    assert_eq!(
        normalize_custom_filters(&json!([
            { "id": "a", "name": " Hard ", "icon": "skull", "gameIds": ["g1", "g1", 5, ""] },
            { "id": "a", "name": "Repeated id", "icon": "star", "gameIds": [] },
            { "id": "b", "name": "", "icon": "star", "gameIds": [] },
            null,
            { "id": "c", "name": "hard", "icon": "unknown", "gameIds": "x" }
        ])),
        vec![
            filter("a", "Hard", "skull", &["g1"]),
            // A second filter of the same name gets a number; an unknown icon the default.
            filter("c", "hard 2", "star", &[]),
        ]
    );
}

#[test]
fn keeps_at_most_100_filters_of_at_most_10_000_games() {
    let many: Vec<Value> = (0..MAX_CUSTOM_FILTERS + 5)
        .map(|i| {
            let game_ids: Vec<String> = if i == 0 {
                (0..MAX_CUSTOM_FILTER_GAMES + 3)
                    .map(|j| format!("g{j}"))
                    .collect()
            } else {
                Vec::new()
            };
            json!({ "id": format!("f{i}"), "name": format!("F{i}"), "icon": "star", "gameIds": game_ids })
        })
        .collect();
    let out = normalize_custom_filters(&Value::Array(many));
    assert_eq!(out.len(), MAX_CUSTOM_FILTERS);
    assert_eq!(out[0].game_ids.len(), MAX_CUSTOM_FILTER_GAMES);
}

// --- custom filter words -------------------------------------------------------------------------------------

#[test]
fn name_every_icon_and_every_name_problem_in_english_and_spanish() {
    let files = [
        (
            "en",
            include_str!("../assets/i18n/locales/en/customFilter.json"),
        ),
        (
            "es",
            include_str!("../assets/i18n/locales/es/customFilter.json"),
        ),
    ];
    let mut icons: Vec<&str> = CUSTOM_FILTER_ICONS.to_vec();
    icons.sort_unstable();
    for (lang, text) in files {
        let words: Value = serde_json::from_str(text).expect(lang);
        let keys = |section: &str| -> Vec<String> {
            let mut keys: Vec<String> = words[section]
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            keys.sort_unstable();
            keys
        };
        assert_eq!(keys("icons"), icons, "{lang}");
        assert_eq!(keys("problem"), vec!["empty", "taken", "tooLong"], "{lang}");
    }
}
