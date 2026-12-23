//! The port of recompImportText.test.ts. The texts are those of the window's language, hence `ui_test`.

use indexmap::IndexMap;
use playout_shared::recomp::{
    RecompImportChoice, RecompImportItem, RecompImportLauncher, RecompImportMatch,
};

use super::recomp_import_text::*;
use crate::testing::ui_test;

fn choice(id: &str) -> RecompImportChoice {
    RecompImportChoice {
        id: id.to_string(),
        name: id.to_uppercase(),
        game: id.to_string(),
        console: "N64".to_string(),
        installed: false,
        target: format!("C:\\R\\{id}"),
        target_taken: false,
    }
}

fn installed(id: &str) -> RecompImportChoice {
    RecompImportChoice {
        installed: true,
        ..choice(id)
    }
}

fn item() -> RecompImportItem {
    RecompImportItem {
        folder: "C:\\L\\a".to_string(),
        name: "a".to_string(),
        launcher: RecompImportLauncher::Quiver,
        bytes: Some(1),
        match_: RecompImportMatch::Repo,
        recomp_id: Some("a".to_string()),
        choices: vec![choice("a")],
        version: None,
        blocked: None,
        notes: Vec::new(),
    }
}

/// A folder nothing matched.
fn unmatched() -> RecompImportItem {
    RecompImportItem {
        match_: RecompImportMatch::None,
        recomp_id: None,
        choices: Vec::new(),
        ..item()
    }
}

fn picks(entries: &[(&str, &str)]) -> IndexMap<String, String> {
    entries
        .iter()
        .map(|(folder, id)| (folder.to_string(), id.to_string()))
        .collect()
}

fn message(state: ImportRowState) -> String {
    state.message.expect("a message")
}

// importStartChoice

#[test]
fn starts_with_the_sure_match_only() {
    let start = |item: RecompImportItem| import_start_choice(&item);
    assert_eq!(start(item()), "a");
    assert_eq!(
        start(RecompImportItem {
            match_: RecompImportMatch::LauncherId,
            ..item()
        }),
        "a"
    );
    assert_eq!(
        start(RecompImportItem {
            match_: RecompImportMatch::Title,
            ..item()
        }),
        SKIP
    );
    assert_eq!(start(unmatched()), SKIP);
    assert_eq!(
        start(RecompImportItem {
            recomp_id: None,
            choices: vec![choice("a"), choice("b")],
            ..item()
        }),
        SKIP
    );
    assert_eq!(
        start(RecompImportItem {
            choices: vec![installed("a")],
            ..item()
        }),
        SKIP
    );
    assert_eq!(
        start(RecompImportItem {
            choices: vec![RecompImportChoice {
                target_taken: true,
                ..choice("a")
            }],
            ..item()
        }),
        SKIP
    );
    assert_eq!(
        start(RecompImportItem {
            blocked: Some("running".to_string()),
            ..item()
        }),
        SKIP
    );
}

// importRowState

#[test]
fn says_where_a_chosen_folder_goes_and_why_another_is_not_imported() {
    ui_test(async {
        assert_eq!(
            import_row_state(&item(), "a", &picks(&[("C:\\L\\a", "a")]), &[]),
            ImportRowState {
                ok: true,
                message: Some("Moves to C:\\R\\a".to_string())
            }
        );
        let blocked = RecompImportItem {
            blocked: Some("x is running".to_string()),
            ..item()
        };
        assert_eq!(
            import_row_state(&blocked, "a", &picks(&[]), &[]),
            ImportRowState {
                ok: false,
                message: Some("x is running".to_string())
            }
        );
        let none = RecompImportItem {
            match_: RecompImportMatch::None,
            choices: Vec::new(),
            ..item()
        };
        assert!(message(import_row_state(&none, SKIP, &picks(&[]), &[]))
            .contains("Not found in the catalog"));
        let taken = RecompImportItem {
            choices: vec![installed("a")],
            ..item()
        };
        assert_eq!(
            import_row_state(&taken, "a", &picks(&[]), &[]),
            ImportRowState {
                ok: false,
                message: Some("A is already installed in PlayOut.".to_string())
            }
        );
        // The same recompilation chosen for another folder too.
        let both = picks(&[("C:\\L\\a", "a"), ("C:\\L\\b", "a")]);
        assert!(!import_row_state(&item(), "a", &both, &[]).ok);
        // A recompilation picked from the whole catalog.
        assert!(import_row_state(&none, "z", &picks(&[]), &[]).ok);
    });
}

// a recompilation picked from the whole catalog

fn catalog() -> Vec<RecompImportChoice> {
    let entry = |id: &str, name: &str, game: &str, console: &str| RecompImportChoice {
        id: id.to_string(),
        name: name.to_string(),
        game: game.to_string(),
        console: console.to_string(),
        installed: false,
        target: format!("C:/R/{id}"),
        target_taken: false,
    };
    vec![
        RecompImportChoice {
            installed: true,
            ..entry("x", "Xerenge", "Burnout Revenge", "Xbox 360")
        },
        RecompImportChoice {
            target_taken: true,
            ..entry("y", "Prime 2", "Metroid Prime 2: Echoes", "GameCube")
        },
        entry("z", "Pokémon Red", "Pokémon Red", "Game Boy"),
    ]
}

#[test]
fn gets_the_same_checks_as_a_matched_choice() {
    ui_test(async {
        let cat = catalog();
        let none = unmatched();
        let state = |pick: &str| {
            import_row_state(&none, pick, &picks(&[(none.folder.as_str(), pick)]), &cat)
        };
        assert!(!state("x").ok);
        assert!(message(state("x")).contains("already installed"));
        assert!(message(state("y")).contains("already in"));
        assert!(state("z").ok);
        assert_eq!(
            import_row_state(&none, CHOOSE_OTHER, &picks(&[]), &cat),
            ImportRowState {
                ok: false,
                message: None
            }
        );
    });
}

#[test]
fn is_found_by_search_every_word_any_case_or_accent_a_limited_list() {
    let cat = catalog();
    let ids = |query: &str| -> Vec<String> {
        search_import_catalog(&cat, query, &[])
            .results
            .into_iter()
            .map(|c| c.id)
            .collect()
    };
    assert_eq!(ids("pokemon red"), ["z"]);
    assert_eq!(ids("ECHOES"), ["y"]);
    assert!(search_import_catalog(&cat, "prime", &["y".to_string()])
        .results
        .is_empty());
    assert!(ids("  ").is_empty());
    let many: Vec<RecompImportChoice> = (0..SEARCH_LIMIT + 5)
        .map(|i| RecompImportChoice {
            id: format!("p{i}"),
            ..cat[2].clone()
        })
        .collect();
    let found = search_import_catalog(&many, "red", &[]);
    assert!(found.more);
    assert_eq!(found.results.len(), SEARCH_LIMIT);
}
