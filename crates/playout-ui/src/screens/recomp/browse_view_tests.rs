use std::collections::HashSet;

use playout_shared::recomp::{
    AddedRecompState, RecompBrowseEntry, RecompBrowseSort, RecompBrowseTitle, RecompNotSent,
    RecompRepoAsset, RecompRepoCheckOk, RecompTag, RecompTagKind,
};

use super::browse_view::{
    added_mark, added_mark_text, browse_filters, can_add_checked, create_check_gate,
    favorite_titles, fold_text, remove_added_message, search_titles, sort_titles, title_index_of,
    AddedMark, TitleIndex,
};
use crate::testing::*;

fn e(id: &str) -> RecompBrowseEntry {
    RecompBrowseEntry {
        id: id.to_string(),
        name: id.to_string(),
        repo: format!("someone/{id}"),
        game: "Some game".to_string(),
        author: "someone".to_string(),
        blurb: String::new(),
        tags: Vec::new(),
        stars: None,
        added_at: None,
        updated_at: None,
        latest_tag: None,
        download_bytes: None,
        recommended: false,
        archived: false,
        repo_url: format!("https://github.com/x/{id}"),
        installed: false,
        is_new: false,
        favorite: false,
        library_game_id: None,
        added: None,
        awaiting: None,
        not_sent: None,
        refused_reason: None,
        unscanned: None,
    }
}

fn title_on(game: &str, entries: Vec<RecompBrowseEntry>, console: &str) -> RecompBrowseTitle {
    RecompBrowseTitle {
        key: format!("n64:{}", game.to_lowercase()),
        game: game.to_string(),
        system_id: "n64".to_string(),
        console: console.to_string(),
        cover_url: None,
        entries,
        game_ids: Vec::new(),
    }
}

fn t(game: &str, entries: Vec<RecompBrowseEntry>) -> RecompBrowseTitle {
    title_on(game, entries, "Nintendo 64")
}

fn games(titles: &[RecompBrowseTitle]) -> Vec<&str> {
    titles.iter().map(|title| title.game.as_str()).collect()
}

fn ids(title: &RecompBrowseTitle) -> Vec<&str> {
    title
        .entries
        .iter()
        .map(|entry| entry.id.as_str())
        .collect()
}

fn iso(text: &str) -> Option<String> {
    Some(text.to_string())
}

// --- searchTitles ---

#[test]
fn matches_every_word_across_game_console_name_author_and_tags_ignoring_accents() {
    let titles = vec![
        title_on(
            "Pokémon Red",
            vec![RecompBrowseEntry {
                author: "pret".to_string(),
                ..e("pokered")
            }],
            "Game Boy",
        ),
        t(
            "Super Mario 64",
            vec![RecompBrowseEntry {
                tags: vec![RecompTag {
                    label: "Widescreen".to_string(),
                    kind: RecompTagKind::Feature,
                }],
                ..e("sm64ex")
            }],
        ),
    ];
    assert_eq!(games(&search_titles(&titles, "pokemon")), ["Pokémon Red"]);
    assert_eq!(
        games(&search_titles(&titles, "game boy pret")),
        ["Pokémon Red"]
    );
    assert_eq!(
        games(&search_titles(&titles, "widescreen")),
        ["Super Mario 64"]
    );
    assert!(search_titles(&titles, "mario pret").is_empty());
    assert_eq!(search_titles(&titles, "  "), titles);
}

#[test]
fn finds_a_game_by_its_recompilation_project_and_github_repository_names() {
    let shipwright = vec![
        t(
            "The Legend of Zelda: Ocarina of Time",
            vec![RecompBrowseEntry {
                name: "Ship of Harkinian".to_string(),
                repo: "HarbourMasters/Shipwright".to_string(),
                author: "HarbourMasters".to_string(),
                ..e("soh")
            }],
        ),
        t(
            "WWF No Mercy",
            vec![RecompBrowseEntry {
                name: "No Mercy Recomp".to_string(),
                repo: "jessetbh/WWFNoMercyRecomp".to_string(),
                ..e("nomercy")
            }],
        ),
        t(
            "Majora's Mask",
            vec![RecompBrowseEntry {
                name: "Zelda 64: Recompiled".to_string(),
                repo: "Zelda64Recomp/Zelda64Recomp".to_string(),
                game: "Zelda: Majora's Mask".to_string(),
                ..e("z64")
            }],
        ),
    ];
    let found = |query: &str| -> Vec<String> {
        search_titles(&shipwright, query)
            .into_iter()
            .map(|title| title.game)
            .collect()
    };
    // The game's title, and the title a project's own entry gives it.
    assert_eq!(
        found("ocarina of time"),
        ["The Legend of Zelda: Ocarina of Time"]
    );
    assert_eq!(found("zelda majora"), ["Majora's Mask"]);
    // The project's display name and its GitHub repository name.
    assert_eq!(
        found("ship of harkinian"),
        ["The Legend of Zelda: Ocarina of Time"]
    );
    assert_eq!(
        found("shipwright"),
        ["The Legend of Zelda: Ocarina of Time"]
    );
    assert_eq!(
        found("harbourmasters/shipwright"),
        ["The Legend of Zelda: Ocarina of Time"]
    );
    assert_eq!(found("WWFNoMercyRecomp"), ["WWF No Mercy"]);
    assert_eq!(found("zelda64recomp"), ["Majora's Mask"]);
    assert_eq!(found("zelda 64 recompiled"), ["Majora's Mask"]);
}

#[test]
fn folds_text() {
    assert_eq!(fold_text("Zelda 64: Recompiled!"), "zelda 64 recompiled");
}

// --- sortTitles ---

fn titles_to_sort() -> Vec<RecompBrowseTitle> {
    vec![
        t(
            "A",
            vec![RecompBrowseEntry {
                stars: Some(5),
                added_at: iso("2026-01-01T00:00:00Z"),
                updated_at: iso("2026-11-01T00:00:00Z"),
                ..e("a1")
            }],
        ),
        t(
            "B",
            vec![
                RecompBrowseEntry {
                    stars: Some(900),
                    added_at: iso("2026-10-01T00:00:00Z"),
                    ..e("b1")
                },
                RecompBrowseEntry {
                    stars: Some(10),
                    added_at: iso("2026-11-10T00:00:00Z"),
                    recommended: true,
                    ..e("b2")
                },
            ],
        ),
        t("C", vec![e("c1")]),
    ]
}

#[test]
fn orders_games_by_their_best_recompilation_unknown_last() {
    let titles = titles_to_sort();
    assert_eq!(
        games(&sort_titles(&titles, RecompBrowseSort::Stars)),
        ["B", "A", "C"]
    );
    assert_eq!(
        games(&sort_titles(&titles, RecompBrowseSort::Added)),
        ["B", "A", "C"]
    );
    assert_eq!(
        games(&sort_titles(&titles, RecompBrowseSort::Updated)),
        ["A", "B", "C"]
    );
}

#[test]
fn keeps_the_recommended_version_first_then_the_same_order() {
    let sorted = sort_titles(&titles_to_sort(), RecompBrowseSort::Stars);
    let b = sorted.iter().find(|title| title.game == "B").unwrap();
    assert_eq!(ids(b), ["b2", "b1"]);
}

// --- favoriteTitles (the Favorites filter) ---

#[test]
fn offers_all_recompilations_and_favorites_only() {
    ui_test(async {
        let labels: Vec<String> = browse_filters().into_iter().map(|f| f.label).collect();
        assert_eq!(labels, ["All Recompilations", "Favorites"]);
    });
}

#[test]
fn keeps_only_the_games_with_a_favourite_each_with_only_its_favourites() {
    let zelda = t("Zelda", vec![e("z1"), e("z2")]);
    let mario = t("Mario", vec![e("m1")]);
    let kart = t("Kart", vec![e("k1"), e("k2")]);
    let favourites: HashSet<String> = ["z2", "k1", "k2"].map(str::to_string).into();
    let out = favorite_titles(&[zelda.clone(), mario, kart.clone()], &favourites);
    assert_eq!(games(&out), ["Zelda", "Kart"]);
    assert_eq!(ids(&out[0]), ["z2"]);
    assert_eq!(ids(&out[1]), ["k1", "k2"]);
    assert_eq!(out[1], kart);
    assert!(favorite_titles(&[zelda], &HashSet::new()).is_empty());
}

// --- added recompilations ---

#[test]
fn marks_only_the_ones_added_on_this_pc_with_awaiting_approval_while_they_wait() {
    ui_test(async {
        assert_eq!(added_mark(&e("a")), None);
        assert_eq!(
            added_mark(&RecompBrowseEntry {
                added: Some(AddedRecompState::Local),
                awaiting: Some(false),
                ..e("a")
            }),
            Some(AddedMark {
                label: "Added by you".to_string(),
                awaiting: None,
                not_sent: None,
                title: None,
            })
        );
        assert_eq!(
            added_mark(&RecompBrowseEntry {
                added: Some(AddedRecompState::Suggested),
                awaiting: Some(true),
                ..e("a")
            }),
            Some(AddedMark {
                label: "Added by you".to_string(),
                awaiting: Some("awaiting approval".to_string()),
                not_sent: None,
                title: None,
            })
        );
    });
}

#[test]
fn says_when_an_add_was_not_sent_and_why() {
    ui_test(async {
        let off = added_mark(&RecompBrowseEntry {
            added: Some(AddedRecompState::Local),
            awaiting: Some(false),
            not_sent: Some(RecompNotSent::Off),
            ..e("a")
        })
        .unwrap();
        assert_eq!(added_mark_text(&off), "Added by you · not sent");
        assert!(off.title.unwrap().contains("Suggest my edits is off"));
        let refused = added_mark(&RecompBrowseEntry {
            added: Some(AddedRecompState::Local),
            not_sent: Some(RecompNotSent::Refused),
            refused_reason: Some("no release with a download".to_string()),
            ..e("a")
        })
        .unwrap();
        assert_eq!(added_mark_text(&refused), "Added by you · not sent");
        assert!(refused
            .title
            .unwrap()
            .contains("refused (no release with a download)"));
        let queued = added_mark(&RecompBrowseEntry {
            added: Some(AddedRecompState::Queued),
            awaiting: Some(true),
            ..e("a")
        })
        .unwrap();
        assert_eq!(added_mark_text(&queued), "Added by you · awaiting approval");
    });
}

#[test]
fn warns_that_removing_an_add_already_sent_does_not_withdraw_it() {
    ui_test(async {
        let message = |added: AddedRecompState| {
            remove_added_message(&RecompBrowseEntry {
                name: "MM".to_string(),
                added: Some(added),
                ..e("a")
            })
        };
        assert!(message(AddedRecompState::Queued).contains("is not sent"));
        for added in [AddedRecompState::Suggested, AddedRecompState::Published] {
            assert!(message(added).contains("does not withdraw"));
        }
    });
}

#[test]
fn drops_a_checks_answer_once_the_link_changed_or_paste_replaced_it_while_it_ran() {
    let gate = create_check_gate();
    let first = gate.begin();
    assert!(gate.pending());
    // The user types another link: the running Check is cancelled, and a new one can start at once.
    gate.cancel();
    assert!(!gate.pending());
    let second = gate.begin();
    assert!(!gate.is_current(first));
    assert!(!gate.finish(first));
    assert!(gate.pending());
    assert!(gate.is_current(second));
    assert!(gate.finish(second));
    assert!(!gate.pending());
    // A finished Check's answer arriving late is not current either.
    assert!(!gate.is_current(second));
}

#[test]
fn needs_a_game_name_to_add_a_checked_repository() {
    let check = RecompRepoCheckOk {
        id: "github:someone/a".to_string(),
        repo: "someone/a".to_string(),
        repo_url: "https://github.com/someone/a".to_string(),
        description: String::new(),
        stars: None,
        license: None,
        archived: false,
        fork: false,
        tag: "v1".to_string(),
        asset: RecompRepoAsset {
            name: "a.zip".to_string(),
            size: 1,
        },
        game: String::new(),
        consoles: Vec::new(),
    };
    assert!(can_add_checked(&check, "Doom 64"));
    assert!(!can_add_checked(&check, "   "));
    assert!(!can_add_checked(&check, &"x".repeat(201)));
}

#[test]
fn finds_the_title_holding_a_recompilation_by_its_id_or_the_title_key() {
    let titles = vec![t("Doom 64", vec![e("a")]), t("Sonic", vec![e("b"), e("c")])];
    let at = |key: &str, index: usize| {
        Some(TitleIndex {
            key: key.to_string(),
            index,
        })
    };
    assert_eq!(title_index_of(&titles, "c"), at("n64:sonic", 1));
    assert_eq!(title_index_of(&titles, "n64:doom 64"), at("n64:doom 64", 0));
    assert_eq!(title_index_of(&titles, "zzz"), None);
}
