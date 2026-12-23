use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use playout_shared::difficulty::EffectiveDifficulty;
use playout_shared::types::{DifficultyLevel, Game, Platform, PlatformKind};
use serde_json::{json, Value};

use super::library::games_by_platform;
use super::library_view::{
    active_players_of, filter_choice_count, filter_library, game_difficulty_of, game_review_of,
    is_downloading_card, is_playable, library_genres, library_sort_options, library_tabs,
    limited_choice_count, playable_first_order, sort_library, step_tab, tab_label, toggle_choice,
    DownloadRanks, FilterChoiceInput, LibraryFilterInput, LibrarySort, LibraryTab, LIBRARY_ALL_TAB,
    LIBRARY_OTHER_TAB, LIBRARY_SETTINGS_TAB, LIBRARY_SORT_OPTIONS, MAX_FILTER_CHOICES,
    MAX_PLATFORM_TABS,
};
use super::reviews::ReviewValue;
use crate::i18n::set_language;
use crate::testing::*;

/// A game with `patch` over the defaults, field by field (the TS `{ ...defaults, ...patch }`).
fn game(id: &str, patch: Value) -> Game {
    let title = patch["title"].as_str().unwrap_or(id).to_string();
    let lower = title.to_lowercase();
    let mut fields = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": title,
        "sortTitle": lower.strip_prefix("the ").unwrap_or(&lower),
        "installed": true,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{id}") },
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
    });
    for (key, value) in patch.as_object().into_iter().flatten() {
        fields[key.as_str()] = value.clone();
    }
    serde_json::from_value(fields).expect("a game")
}

fn plain(id: &str) -> Game {
    game(id, json!({}))
}

fn platform(id: &str, name: &str, short: Option<&str>, kind: PlatformKind, order: i64) -> Platform {
    Platform {
        id: id.to_string(),
        name: name.to_string(),
        short_name: short.map(String::from),
        kind,
        icon: "x".to_string(),
        sort_order: order,
        manufacturer: None,
        release_year: None,
    }
}

static PLATFORMS: LazyLock<Vec<Platform>> = LazyLock::new(|| {
    vec![
        platform(
            "snes",
            "Nintendo SNES (Super Nintendo)",
            None,
            PlatformKind::System,
            120,
        ),
        platform("steam", "Steam", None, PlatformKind::Store, 10),
        platform("epic", "Epic Games", Some("Epic"), PlatformKind::Store, 20),
    ]
});

const GB: i64 = 1024 * 1024 * 1024;

static GAMES: LazyLock<Vec<Game>> = LazyLock::new(|| {
    vec![
        game(
            "hades",
            json!({
                "title": "Hades",
                "metadata": { "genres": ["Roguelike", "Action"], "developers": ["Supergiant Games"] },
                "lastPlayed": "2026-03-01T00:00:00.000Z",
                "playtimeMinutes": 600
            }),
        ),
        game(
            "elden",
            json!({
                "title": "Elden Ring",
                "metadata": {
                    "genres": ["RPG"],
                    "developers": ["FromSoftware"],
                    "steamTags": { "tags": ["Souls-like", "Open World"] }
                },
                "lastPlayed": "2026-04-01T00:00:00.000Z",
                "playtimeMinutes": 100,
                "storePlaytimeMinutes": 2000,
                "addedAt": "2026-02-01T00:00:00.000Z"
            }),
        ),
        game(
            "alan",
            json!({
                "title": "Alan Wake 2",
                "platformId": "epic",
                "installed": false,
                "metadata": { "genres": ["Horror", "action"], "developers": ["Remedy"] },
                "lastPlayed": "2026-05-01T00:00:00.000Z",
                "addedAt": "2026-03-01T00:00:00.000Z"
            }),
        ),
        game(
            "mario",
            json!({
                "title": "Super Mario World",
                "platformId": "snes",
                "metadata": { "genres": ["Platformer"] },
                "addedAt": "2026-04-01T00:00:00.000Z"
            }),
        ),
    ]
});

fn ids(games: &[Game]) -> Vec<&str> {
    games.iter().map(|g| g.id.as_str()).collect()
}

fn tab_ids(tabs: &[LibraryTab]) -> Vec<&str> {
    tabs.iter().map(|t| t.id.as_str()).collect()
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn owned(list: &[&str]) -> Option<Vec<String>> {
    Some(strings(list))
}

fn backwards<'a>(list: &[&'a str]) -> Vec<&'a str> {
    list.iter().rev().copied().collect()
}

/// `sortLibrary(games, sort, reversed)`.
fn sort(games: &[Game], by: LibrarySort, reversed: bool) -> Vec<Game> {
    sort_library(
        games,
        by,
        Some(reversed),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

/// `sortLibrary(games, sort, reversed, undefined, undefined, playableFirst)`.
fn sort_playable(
    games: &[Game],
    by: LibrarySort,
    reversed: bool,
    playable_first: bool,
) -> Vec<Game> {
    sort_library(
        games,
        by,
        Some(reversed),
        None,
        None,
        Some(playable_first),
        None,
        None,
        None,
        None,
        None,
    )
}

fn sorts() -> impl Iterator<Item = LibrarySort> {
    LIBRARY_SORT_OPTIONS.iter().map(|o| o.value)
}

// libraryTabs

#[test]
fn library_tabs_starts_with_settings_and_all_games_then_follows_the_platform_groups_in_sort_order()
{
    let tabs = library_tabs(&games_by_platform(&GAMES, &PLATFORMS));
    assert_eq!(
        tab_ids(&tabs),
        [
            LIBRARY_SETTINGS_TAB,
            LIBRARY_ALL_TAB,
            "steam",
            "epic",
            "snes"
        ]
    );
    assert_eq!(
        tabs.iter().map(|t| t.label.as_str()).collect::<Vec<_>>(),
        ["Settings", "All", "Steam", "Epic", "Nintendo SNES"]
    );
    assert_eq!(tabs[0].platform, None);
    assert_eq!(
        tabs[2].platform.as_ref().map(|p| p.id.as_str()),
        Some("steam")
    );
    // An empty library still has the two fixed tabs.
    assert_eq!(
        tab_ids(&library_tabs(&[])),
        [LIBRARY_SETTINGS_TAB, LIBRARY_ALL_TAB]
    );
}

#[test]
fn library_tabs_folds_the_smallest_platforms_into_other_once_more_than_six_groups_have_games() {
    // Eight platforms, platform `pN` holding N games, in sortOrder p1..p8: p8..p4 keep a tab, p1..p3 fold.
    let mut platforms = Vec::new();
    let mut games = Vec::new();
    for n in 1..=MAX_PLATFORM_TABS + 3 {
        let id = format!("p{n}");
        platforms.push(platform(
            &id,
            &format!("P{n}"),
            None,
            PlatformKind::System,
            n as i64,
        ));
        for i in 0..n {
            games.push(game(&format!("g{n}-{i}"), json!({ "platformId": id })));
        }
    }
    let groups = games_by_platform(&games, &platforms);
    let tabs = library_tabs(&groups);
    assert_eq!(
        tab_ids(&tabs),
        [
            LIBRARY_SETTINGS_TAB,
            LIBRARY_ALL_TAB,
            "p4",
            "p5",
            "p6",
            "p7",
            "p8",
            LIBRARY_OTHER_TAB
        ]
    );
    assert_eq!(
        tabs.last(),
        Some(&LibraryTab {
            id: "other".to_string(),
            label: "Other".to_string(),
            platform: None,
            platform_ids: owned(&["p1", "p2", "p3"]),
            groups: None,
        })
    );
    // Exactly MAX + 1 groups: every platform keeps its tab (an Other tab holding one platform is pointless);
    // the Settings tab never counts as a platform tab.
    let six = library_tabs(&groups[..MAX_PLATFORM_TABS + 1]);
    assert_eq!(six.len(), MAX_PLATFORM_TABS + 3);
    assert!(!six.iter().any(|t| t.id == LIBRARY_OTHER_TAB));
}

#[test]
fn library_tabs_breaks_game_count_ties_in_favour_of_the_earlier_sort_order_group() {
    let mut platforms = Vec::new();
    let mut games = Vec::new();
    for n in 1..=MAX_PLATFORM_TABS + 2 {
        let id = format!("p{n}");
        platforms.push(platform(
            &id,
            &format!("P{n}"),
            None,
            PlatformKind::Store,
            n as i64,
        ));
        games.push(game(&format!("g{n}"), json!({ "platformId": id })));
    }
    let tabs = library_tabs(&games_by_platform(&games, &platforms));
    assert_eq!(
        tab_ids(&tabs),
        [
            LIBRARY_SETTINGS_TAB,
            LIBRARY_ALL_TAB,
            "p1",
            "p2",
            "p3",
            "p4",
            "p5",
            LIBRARY_OTHER_TAB
        ]
    );
    assert_eq!(
        tabs.last().and_then(|t| t.platform_ids.clone()),
        owned(&["p6", "p7"])
    );
}

#[test]
fn library_tabs_strips_only_a_trailing_parenthetical_from_system_names() {
    let named = |name: &str| Platform {
        name: name.to_string(),
        ..PLATFORMS[0].clone()
    };
    assert_eq!(tab_label(&named("Sony PlayStation")), "Sony PlayStation");
    assert_eq!(tab_label(&named("(odd)")), "(odd)");
}

#[test]
fn library_tabs_prefers_the_platform_short_name_and_ignores_a_blank_one() {
    let short = |name: &str| Platform {
        short_name: Some(name.to_string()),
        ..PLATFORMS[0].clone()
    };
    assert_eq!(tab_label(&short("SNES")), "SNES");
    assert_eq!(tab_label(&short("  ")), "Nintendo SNES");
    assert_eq!(tab_label(&PLATFORMS[2]), "Epic");
}

#[test]
fn library_tabs_steps_between_tabs_wrapping_around_the_ends_lb_from_all_games_lands_on_settings() {
    let tabs = library_tabs(&games_by_platform(&GAMES, &PLATFORMS));
    assert_eq!(step_tab(&tabs, LIBRARY_ALL_TAB, 1), "steam");
    assert_eq!(step_tab(&tabs, LIBRARY_ALL_TAB, -1), LIBRARY_SETTINGS_TAB);
    // LB on Settings (the first tab) goes to the last; RB on the last goes to Settings.
    assert_eq!(step_tab(&tabs, LIBRARY_SETTINGS_TAB, -1), "snes");
    assert_eq!(step_tab(&tabs, LIBRARY_SETTINGS_TAB, 1), LIBRARY_ALL_TAB);
    assert_eq!(step_tab(&tabs, "snes", 1), LIBRARY_SETTINGS_TAB);
    assert_eq!(step_tab(&tabs, "unknown", 1), LIBRARY_ALL_TAB);
    assert_eq!(step_tab(&[], "x", 1), "x");
}

// libraryGenres

#[test]
fn library_genres_lists_every_genre_once_case_insensitively_sorted() {
    assert_eq!(
        library_genres(&GAMES),
        ["Action", "Horror", "Platformer", "Roguelike", "RPG"]
    );
}

// filterLibrary

fn all() -> LibraryFilterInput {
    LibraryFilterInput {
        tab: LIBRARY_ALL_TAB.to_string(),
        ..Default::default()
    }
}

fn found(games: &[Game], filters: LibraryFilterInput) -> Vec<String> {
    filter_library(games, &filters)
        .into_iter()
        .map(|g| g.id)
        .collect()
}

const NO_GAMES: [&str; 0] = [];

#[test]
fn filter_library_keeps_everything_with_the_default_filters_in_the_given_order() {
    assert_eq!(found(&GAMES, all()), ["hades", "elden", "alan", "mario"]);
}

#[test]
fn filter_library_filters_by_tab_platform_id() {
    let epic = LibraryFilterInput {
        tab: "epic".to_string(),
        ..all()
    };
    assert_eq!(found(&GAMES, epic), ["alan"]);
}

#[test]
fn filter_library_shows_the_folded_platforms_and_nothing_else_on_the_other_tab() {
    let other = |folded: Option<Vec<String>>| LibraryFilterInput {
        tab: LIBRARY_OTHER_TAB.to_string(),
        folded,
        ..all()
    };
    assert_eq!(
        found(&GAMES, other(owned(&["snes", "epic"]))),
        ["alan", "mario"]
    );
    assert_eq!(found(&GAMES, other(owned(&[]))), NO_GAMES);
    assert_eq!(found(&GAMES, other(None)), NO_GAMES);
}

fn query(text: &str) -> LibraryFilterInput {
    LibraryFilterInput {
        query: text.to_string(),
        ..all()
    }
}

#[test]
fn filter_library_matches_every_query_word_against_title_genre_or_developer() {
    assert_eq!(found(&GAMES, query("rogue")), ["hades"]);
    assert_eq!(found(&GAMES, query("FROM")), ["elden"]);
    assert_eq!(found(&GAMES, query("action wake")), ["alan"]);
    assert_eq!(found(&GAMES, query("nothing here")), NO_GAMES);
}

#[test]
fn filter_library_keeps_games_with_any_of_the_filters_genre_choices_by_steam_tag_or_by_genre() {
    let tags = |tags: &[&str]| LibraryFilterInput {
        tags: owned(tags),
        ..all()
    };
    assert_eq!(found(&GAMES, tags(&["open world"])), ["elden"]);
    // Alan Wake 2 has no Steam tags, but its genre is Horror.
    assert_eq!(found(&GAMES, tags(&["horror"])), ["alan"]);
    assert_eq!(found(&GAMES, tags(&["stealth"])), NO_GAMES);
}

#[test]
fn filter_library_keeps_games_from_any_of_the_filters_pc_stores() {
    let mut epic = GAMES[2].clone();
    epic.source = "epic".parse().expect("a source");
    let games = [GAMES[0].clone(), epic];
    let stores = |stores: &[&str]| LibraryFilterInput {
        stores: owned(stores),
        ..all()
    };
    assert_eq!(found(&games, stores(&["epic"])), ["alan"]);
    assert_eq!(found(&games, stores(&["epic", "steam"])), ["hades", "alan"]);
    assert_eq!(found(&games, stores(&["gog"])), NO_GAMES);
}

#[test]
fn filter_library_finds_games_by_their_steam_tags() {
    assert_eq!(found(&GAMES, query("souls")), ["elden"]);
    assert_eq!(found(&GAMES, query("open world")), ["elden"]);
}

#[test]
fn filter_library_filters_by_genre_case_insensitively_and_combines_with_the_tab() {
    let genres = |tab: &str, genre: &str| LibraryFilterInput {
        tab: tab.to_string(),
        genres: strings(&[genre]),
        ..all()
    };
    assert_eq!(
        found(&GAMES, genres(LIBRARY_ALL_TAB, "action")),
        ["hades", "alan"]
    );
    assert_eq!(found(&GAMES, genres("steam", "Action")), ["hades"]);
}

#[test]
fn filter_library_keeps_a_game_with_any_of_several_genres_picked() {
    let filters = LibraryFilterInput {
        genres: strings(&["RPG", "platformer"]),
        ..all()
    };
    assert_eq!(found(&GAMES, filters), ["elden", "mario"]);
}

// Filters menu choices

#[test]
fn filters_menu_turns_a_choice_off_when_it_is_picked_again() {
    assert_eq!(toggle_choice(&[], "gb-1-5"), ["gb-1-5"]);
    assert_eq!(
        toggle_choice(&strings(&["gb-1-5", "gb-5-15"]), "gb-1-5"),
        ["gb-5-15"]
    );
    assert_eq!(
        toggle_choice(&strings(&["RPG"]), "Action"),
        ["RPG", "Action"]
    );
}

#[test]
fn filters_menu_counts_every_choice_hidden_and_favorites_included_against_the_limit_of_6() {
    assert_eq!(MAX_FILTER_CHOICES, 6);
    let none = FilterChoiceInput::default();
    assert_eq!(filter_choice_count(&none), 0);
    assert_eq!(
        filter_choice_count(&FilterChoiceInput {
            genres: &strings(&["RPG", "Action"]),
            sizes: &strings(&["gb-1-5"]),
            ..none
        }),
        3
    );
    assert_eq!(
        filter_choice_count(&FilterChoiceInput {
            hltb: &strings(&["h-3-10"]),
            hidden: true,
            favorites: true,
            ..none
        }),
        3
    );
    assert_eq!(
        filter_choice_count(&FilterChoiceInput {
            eras: &strings(&["y-1990-2000", "y-2020-2025"]),
            favorites: true,
            ..none
        }),
        3
    );
    assert_eq!(
        filter_choice_count(&FilterChoiceInput {
            recomp: true,
            favorites: true,
            ..none
        }),
        2
    );
    // Platform and PC count once each, however many are picked.
    assert_eq!(
        filter_choice_count(&FilterChoiceInput {
            platforms: &strings(&["snes", "n64", "gba", "psx"]),
            stores: &strings(&["epic", "gog", "xbox"]),
            ..none
        }),
        2
    );
}

#[test]
fn filters_menu_counts_a_game_pages_developers_and_publishers_in_the_number_but_not_against_the_limit(
) {
    let none = FilterChoiceInput::default();
    let (developers, publishers) = (strings(&["Atlus", "Sega"]), strings(&["Sega"]));
    let creators = FilterChoiceInput {
        developers: &developers,
        publishers: &publishers,
        ..none
    };
    // The pill's number and Clear filters (a developer-only tab has one choice on).
    assert_eq!(filter_choice_count(&creators), 3);
    assert_eq!(
        filter_choice_count(&FilterChoiceInput {
            developers: &developers[..1],
            ..none
        }),
        1
    );
    // Not toward MAX_FILTER_CHOICES: the menu is not full.
    assert_eq!(limited_choice_count(&creators), 0);
    let tags = strings(&["rpg"]);
    let two = FilterChoiceInput {
        tags: &tags,
        favorites: true,
        ..creators
    };
    assert_eq!(filter_choice_count(&two), 5);
    assert_eq!(limited_choice_count(&two), 2);
    assert!(limited_choice_count(&two) < MAX_FILTER_CHOICES);
}

// sortLibrary

#[test]
fn sort_library_has_a_label_for_every_sort_order() {
    // A-Z (the default) first; Playable First is gone (the playable-first button took its place).
    assert_eq!(
        sorts().map(|s| s.as_str()).collect::<Vec<_>>(),
        [
            "title-asc",
            "recent",
            "most-played",
            "players",
            "reviews",
            "added",
            "release",
            "size",
            "difficulty",
            "hltb"
        ]
    );
    let label = |value: LibrarySort| {
        LIBRARY_SORT_OPTIONS
            .iter()
            .find(|o| o.value == value)
            .map(|o| o.label())
            .unwrap_or_default()
    };
    assert_eq!(label(LibrarySort::Players), "Popularity");
    assert_eq!(label(LibrarySort::Reviews), "Reviews");
    assert_eq!(label(LibrarySort::Size), "Size");
    assert_eq!(label(LibrarySort::Release), "Release");
    assert_eq!(label(LibrarySort::Hltb), "H.L.T.B.");
}

/// The Sort menu's `[value, label]` pairs.
fn menu() -> Vec<(&'static str, String)> {
    library_sort_options(None)
        .into_iter()
        .map(|o| (o.value.as_str(), o.label))
        .collect()
}

fn pairs(list: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    list.iter()
        .map(|(value, label)| (*value, label.to_string()))
        .collect()
}

#[test]
fn sort_library_lists_the_sort_menu_alphabetically_in_english() {
    assert_eq!(
        menu(),
        pairs(&[
            ("title-asc", "A-Z"),
            ("difficulty", "Difficulty"),
            ("hltb", "H.L.T.B."),
            ("most-played", "Played - Most"),
            ("recent", "Played - Recently"),
            ("players", "Popularity"),
            ("added", "Recently Added"),
            ("release", "Release"),
            ("reviews", "Reviews"),
            ("size", "Size"),
        ])
    );
}

#[test]
fn sort_library_lists_the_sort_menu_alphabetically_in_spanish() {
    ui_test(async {
        set_language("es");
        assert_eq!(
            menu(),
            pairs(&[
                ("title-asc", "A-Z"),
                ("added", "Añadidos recientemente"),
                ("difficulty", "Dificultad"),
                ("hltb", "H.L.T.B."),
                ("most-played", "Jugados - Más"),
                ("recent", "Jugados - Recientes"),
                ("release", "Lanzamiento"),
                ("players", "Popularidad"),
                ("reviews", "Reseñas"),
                ("size", "Tamaño"),
            ])
        );
        // Every sort order once, whatever the language.
        assert_eq!(
            menu()
                .into_iter()
                .map(|(value, _)| value)
                .collect::<HashSet<_>>(),
            sorts().map(|s| s.as_str()).collect::<HashSet<_>>()
        );
        set_language("en");
    });
}

#[test]
fn sort_library_sorts_by_difficulty_hardest_first_ties_alphabetical_reversed_easiest_first() {
    let games = [
        game("medium-b", json!({ "title": "Bravo" })),
        game(
            "story",
            json!({ "title": "Story", "metadata": { "difficulty": "story" } }),
        ),
        game("medium-a", json!({ "title": "Alpha" })),
        game(
            "hard-tag",
            json!({ "title": "Souls", "metadata": { "steamTags": { "tags": ["Souls-like"] } } }),
        ),
        game(
            "impossible",
            json!({ "title": "Cup", "metadata": { "difficulty": "impossible" } }),
        ),
        game(
            "easy",
            json!({ "title": "Easy", "metadata": { "difficulty": "easy" } }),
        ),
        // A pick beats a tag.
        game(
            "picked",
            json!({
                "title": "Picked",
                "metadata": { "difficulty": "hard", "steamTags": { "tags": ["Casual"] } }
            }),
        ),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Difficulty, false)),
        [
            "impossible",
            "picked",
            "hard-tag",
            "medium-a",
            "medium-b",
            "easy",
            "story"
        ]
    );
    assert_eq!(
        ids(&sort(&games, LibrarySort::Difficulty, true)),
        [
            "story",
            "easy",
            "medium-a",
            "medium-b",
            "picked",
            "hard-tag",
            "impossible"
        ]
    );
    assert_eq!(game_difficulty_of(&games[0]).as_str(), "medium");
}

#[test]
fn sort_library_sorts_the_n_a_tools_games_last_both_ways_alphabetical_a_pick_puts_one_on_its_level()
{
    let games = [
        game(
            "tool-z",
            json!({ "title": "Zed Tool", "metadata": { "steamTags": { "tags": ["Utilities"] } } }),
        ),
        game(
            "story",
            json!({ "title": "Story", "metadata": { "difficulty": "story" } }),
        ),
        game(
            "tool-a",
            json!({
                "title": "Alpha Tool",
                "metadata": { "steamTags": { "tags": ["Utilities", "Casual"] } }
            }),
        ),
        game(
            "impossible",
            json!({ "title": "Cup", "metadata": { "difficulty": "impossible" } }),
        ),
        game(
            "picked-tool",
            json!({
                "title": "Picked Tool",
                "metadata": { "difficulty": "hard", "steamTags": { "tags": ["Utilities"] } }
            }),
        ),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Difficulty, false)),
        ["impossible", "picked-tool", "story", "tool-a", "tool-z"]
    );
    assert_eq!(
        ids(&sort(&games, LibrarySort::Difficulty, true)),
        ["story", "picked-tool", "impossible", "tool-a", "tool-z"]
    );
    assert_eq!(game_difficulty_of(&games[0]).as_str(), "tools");
    assert_eq!(game_difficulty_of(&games[4]).as_str(), "hard");
}

#[test]
fn sort_library_sorts_by_h_l_t_b_time_shortest_first_ties_alphabetical_games_without_a_time_last() {
    let timed = |id: &str, title: &str, hltb: Value| {
        game(id, json!({ "title": title, "metadata": { "hltb": hltb } }))
    };
    let games = [
        timed("long", "Long", json!({ "main": 80 })),
        game("none-b", json!({ "title": "Bravo" })),
        timed("short-b", "Bee", json!({ "main": 2 })),
        timed(
            "missed",
            "Alpha",
            json!({ "missedAt": "2026-01-01T00:00:00.000Z" }),
        ),
        timed("short-a", "Ant", json!({ "main": 2 })),
        // No Main Story time: its Solo time, as the H.L.T.B. filter reads it.
        timed("solo", "Solo", json!({ "solo": 12 })),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Hltb, false)),
        ["short-a", "short-b", "solo", "long", "missed", "none-b"]
    );
    // Picked again: longest first, ties still A to Z, games without a time still last (A to Z).
    assert_eq!(
        ids(&sort(&games, LibrarySort::Hltb, true)),
        ["long", "solo", "short-a", "short-b", "missed", "none-b"]
    );
}

#[test]
fn sort_library_sorts_by_the_h_l_t_b_time_it_is_given_a_card_looking_at_its_other_copies() {
    let away = |id: &str, title: &str| game(id, json!({ "title": title, "installed": false }));
    let mut games = vec![away("a", "A"), away("b", "B"), away("c", "C")];
    // b has no time of its own; its other copy has 5 hours.
    let of = |g: &Game| match g.id.as_str() {
        "b" => Some(5.0),
        "c" => Some(9.0),
        _ => None,
    };
    let sorted = |games: &[Game], reversed: bool, playable_first: bool| -> Vec<String> {
        sort_library(
            games,
            LibrarySort::Hltb,
            Some(reversed),
            None,
            None,
            Some(playable_first),
            None,
            None,
            None,
            Some(&of),
            None,
        )
        .into_iter()
        .map(|g| g.id)
        .collect()
    };
    assert_eq!(sorted(&games, false, false), ["b", "c", "a"]);
    assert_eq!(sorted(&games, true, false), ["c", "b", "a"]);
    // Playable first: each part in the sort's order, unknown last within it.
    games.push(game("d", json!({ "title": "D", "installed": true })));
    assert_eq!(sorted(&games, false, true), ["d", "b", "c", "a"]);
}

#[test]
fn sort_library_sorts_by_the_difficulty_it_is_given_a_card_looking_at_its_other_copies() {
    let games = [
        game("a", json!({ "title": "A" })),
        game("b", json!({ "title": "B" })),
    ];
    let of = |g: &Game| -> EffectiveDifficulty {
        if g.id == "b" {
            DifficultyLevel::Hard.into()
        } else {
            DifficultyLevel::Medium.into()
        }
    };
    let sorted = |reversed: bool| {
        sort_library(
            &games,
            LibrarySort::Difficulty,
            Some(reversed),
            None,
            None,
            Some(false),
            None,
            None,
            Some(&of),
            None,
            None,
        )
    };
    assert_eq!(ids(&sorted(false)), ["b", "a"]);
    assert_eq!(ids(&sorted(true)), ["a", "b"]);
}

fn released(id: &str, date: &str) -> Game {
    game(id, json!({ "metadata": { "releaseDate": date } }))
}

#[test]
fn sort_library_sorts_by_release_date_newest_first_games_without_one_last_either_way() {
    let games = [
        released("old", "1998-03-31"),
        plain("none"),
        released("new", "2024-06-13"),
        released("year", "2020"),
        released("later2020", "2020-09-17"),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Release, false)),
        ["new", "later2020", "year", "old", "none"]
    );
    assert_eq!(
        ids(&sort(&games, LibrarySort::Release, true)),
        ["old", "year", "later2020", "new", "none"]
    );
}

#[test]
fn sort_library_sorts_a_card_by_another_copys_release_date_when_its_own_has_none() {
    let games = [released("other", "2010-01-01"), plain("own")];
    // 2015-01-01 and 2010-01-01, UTC.
    let dates = HashMap::from([("own", 1_420_070_400_000_i64)]);
    let of = |g: &Game| {
        Some(
            dates
                .get(g.id.as_str())
                .copied()
                .unwrap_or(1_262_304_000_000),
        )
    };
    let sorted = sort_library(
        &games,
        LibrarySort::Release,
        Some(false),
        None,
        Some(&of),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    assert_eq!(ids(&sorted), ["own", "other"]);
}

#[test]
fn sort_library_reproduces_the_old_playable_first_order_with_recently_played_and_playable_first_on()
{
    // Installed first by last played, then the rest (alan: not installed, played; mario: installed, never played).
    assert_eq!(
        ids(&sort_playable(&GAMES, LibrarySort::Recent, false, true)),
        ["elden", "hades", "mario", "alan"]
    );
}

#[test]
fn sort_library_sorts_by_last_played_title_play_time_and_date_added() {
    for (by, reversed, order) in [
        (
            LibrarySort::Recent,
            false,
            ["alan", "elden", "hades", "mario"],
        ),
        (
            LibrarySort::TitleAsc,
            false,
            ["alan", "elden", "hades", "mario"],
        ),
        (
            LibrarySort::TitleAsc,
            true,
            ["mario", "hades", "elden", "alan"],
        ),
        (
            LibrarySort::MostPlayed,
            false,
            ["elden", "hades", "alan", "mario"],
        ),
        (
            LibrarySort::Added,
            false,
            ["mario", "alan", "elden", "hades"],
        ),
    ] {
        assert_eq!(ids(&sort(&GAMES, by, reversed)), order, "{}", by.as_str());
    }
}

#[test]
fn sort_library_does_not_mutate_its_input() {
    let copy = GAMES.clone();
    for by in sorts() {
        sort(&GAMES, by, false);
        sort(&GAMES, by, true);
    }
    assert_eq!(*GAMES, copy);
}

#[test]
fn sort_library_reverses_every_sort_order_exactly_when_reversed() {
    for by in sorts() {
        let forward = sort_library(
            &GAMES, by, None, None, None, None, None, None, None, None, None,
        );
        assert_eq!(
            ids(&sort(&GAMES, by, false)),
            ids(&forward),
            "{}",
            by.as_str()
        );
        // No sizes, dates, player counts or review scores known here: covered below.
        // Difficulty keeps each level alphabetical either way (tested on its own); so does H.L.T.B. each time, and its
        // games without a time stay last (tested on its own).
        if matches!(
            by,
            LibrarySort::Size
                | LibrarySort::Release
                | LibrarySort::Players
                | LibrarySort::Reviews
                | LibrarySort::Difficulty
                | LibrarySort::Hltb
        ) {
            continue;
        }
        assert_eq!(
            ids(&sort(&GAMES, by, true)),
            backwards(&ids(&forward)),
            "{}",
            by.as_str()
        );
    }
    // With every size known, the size sort reverses exactly too.
    let sized: Vec<Game> = GAMES
        .iter()
        .zip(1..)
        .map(|(g, n)| {
            let mut g = g.clone();
            g.user = serde_json::from_value(json!({ "installSize": n * GB })).expect("user data");
            g
        })
        .collect();
    let forward = sort(&sized, LibrarySort::Size, false);
    assert_eq!(ids(&forward), ["mario", "alan", "elden", "hades"]);
    assert_eq!(
        ids(&sort(&sized, LibrarySort::Size, true)),
        backwards(&ids(&forward))
    );
    // With every release date known, the Release Date sort reverses exactly too.
    let dated: Vec<Game> = GAMES
        .iter()
        .zip(2000..)
        .map(|(g, year)| {
            let mut g = g.clone();
            g.metadata.release_date = Some(format!("{year}-01-01"));
            g
        })
        .collect();
    let newest = sort(&dated, LibrarySort::Release, false);
    assert_eq!(
        ids(&sort(&dated, LibrarySort::Release, true)),
        backwards(&ids(&newest))
    );
}

#[test]
fn sort_library_sorts_by_active_players_most_first_games_without_a_count_last_either_way() {
    let counted = |id: &str, title: &str, count: i64| {
        game(
            id,
            json!({
                "title": title,
                "metadata": { "currentPlayers": { "count": count, "updatedAt": "2026-11-25T10:00:00.000Z" } }
            }),
        )
    };
    let games = [
        counted("few", "few", 12),
        game("unknown-b", json!({ "title": "B unknown" })),
        counted("many", "many", 500_000),
        counted("none", "none", 0),
        game("unknown-a", json!({ "title": "A unknown" })),
        counted("tie-z", "Z tie", 300),
        counted("tie-a", "A tie", 300),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Players, false)),
        [
            "many",
            "tie-a",
            "tie-z",
            "few",
            "none",
            "unknown-a",
            "unknown-b"
        ]
    );
    assert_eq!(
        ids(&sort(&games, LibrarySort::Players, true)),
        [
            "none",
            "few",
            "tie-z",
            "tie-a",
            "many",
            "unknown-a",
            "unknown-b"
        ]
    );
    // PORT-NOTE: the original's count was NaN, which an i64 cannot hold; a count below 0 fails the same check.
    assert_eq!(active_players_of(&counted("bad", "bad", -1)), None);
    assert_eq!(active_players_of(&games[3]), Some(0));
}

#[test]
fn sort_library_sorts_by_review_score_highest_first_more_reviews_then_title_on_a_tie_no_score_last_either_way(
) {
    let scored = |id: &str, title: &str, score: i64, count: Option<i64>| {
        let mut review = json!({ "source": "steam", "score": score });
        if let Some(count) = count {
            review["count"] = json!(count);
        }
        game(
            id,
            json!({ "title": title, "metadata": { "reviewScore": review } }),
        )
    };
    let games = [
        scored("low", "low", 41, Some(9000)),
        game("none-b", json!({ "title": "B none" })),
        scored("top", "top", 97, Some(10)),
        scored("zero", "A zero", 0, Some(50)),
        scored("few", "A few", 85, Some(20)),
        scored("many", "Z many", 85, Some(4000)),
        scored("nocount-z", "Z nocount", 85, None),
        scored("nocount-a", "A nocount", 85, None),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Reviews, false)),
        [
            "top",
            "many",
            "few",
            "nocount-a",
            "nocount-z",
            "low",
            "zero",
            "none-b"
        ]
    );
    assert_eq!(
        ids(&sort(&games, LibrarySort::Reviews, true)),
        [
            "low",
            "nocount-z",
            "nocount-a",
            "few",
            "many",
            "top",
            "zero",
            "none-b"
        ]
    );
    let review = |game: &Game| game_review_of(game).map(|r| (r.score, r.count));
    assert_eq!(review(&games[4]), Some((85.0, 20)));
    assert_eq!(review(&games[6]), Some((85.0, 0)));
    assert_eq!(review(&games[3]), None);
}

#[test]
fn sort_library_sorts_by_review_score_through_the_accessor_it_is_given_a_card_using_another_copy() {
    let a = game("a", json!({ "title": "A" }));
    let b = game(
        "b",
        json!({ "title": "B", "metadata": { "reviewScore": { "score": 60, "count": 5 } } }),
    );
    let reviews_of = |g: &Game| {
        if g.id == "a" {
            Some(ReviewValue {
                score: 90.0,
                count: 1,
            })
        } else {
            game_review_of(g)
        }
    };
    let sorted = |games: &[Game], reversed: bool| {
        sort_library(
            games,
            LibrarySort::Reviews,
            Some(reversed),
            None,
            None,
            Some(false),
            None,
            Some(&reviews_of),
            None,
            None,
            None,
        )
    };
    let b_a = [b.clone(), a.clone()];
    assert_eq!(ids(&sorted(&b_a, false)), ["a", "b"]);
    assert_eq!(ids(&sorted(&[a, b], true)), ["b", "a"]);
    assert_eq!(ids(&sort(&b_a, LibrarySort::Reviews, false)), ["b", "a"]);
}

#[test]
fn sort_library_reverses_the_title_tie_break_too() {
    let same = ["b", "c", "a"].map(plain);
    for by in [
        LibrarySort::Recent,
        LibrarySort::MostPlayed,
        LibrarySort::Added,
    ] {
        assert_eq!(
            ids(&sort(&same, by, false)),
            ["a", "b", "c"],
            "{}",
            by.as_str()
        );
        assert_eq!(
            ids(&sort(&same, by, true)),
            ["c", "b", "a"],
            "{}",
            by.as_str()
        );
    }
}

// sortLibrary with playable first

fn away(id: &str) -> Game {
    game(id, json!({ "installed": false }))
}

#[test]
fn playable_first_is_playable_when_installed_on_this_pc_not_a_host_game_or_an_owned_one_to_install()
{
    assert!(is_playable(&plain("here")));
    assert!(!is_playable(&away("owned")));
    assert!(!is_playable(&away("remote:host:1")));
}

#[test]
fn playable_first_moves_the_playable_games_first_each_part_keeping_its_order_and_never_drops_one() {
    let input = [away("a"), plain("b"), away("c"), plain("d")];
    assert_eq!(
        ids(&playable_first_order(&input, None)),
        ["b", "d", "a", "c"]
    );
    assert_eq!(ids(&input), ["a", "b", "c", "d"]);
}

#[test]
fn playable_first_is_the_plain_sort_when_off() {
    for by in sorts() {
        assert_eq!(
            sort_playable(&GAMES, by, false, false),
            sort_library(&GAMES, by, None, None, None, None, None, None, None, None, None),
            "{}",
            by.as_str()
        );
    }
}

#[test]
fn playable_first_applies_the_sort_and_its_direction_within_each_part() {
    // alan is the only game not installed.
    for (by, reversed, order) in [
        (
            LibrarySort::TitleAsc,
            false,
            ["elden", "hades", "mario", "alan"],
        ),
        (
            LibrarySort::TitleAsc,
            true,
            ["mario", "hades", "elden", "alan"],
        ),
        (
            LibrarySort::Recent,
            true,
            ["mario", "hades", "elden", "alan"],
        ),
        (
            LibrarySort::MostPlayed,
            false,
            ["elden", "hades", "mario", "alan"],
        ),
        (
            LibrarySort::Added,
            false,
            ["mario", "elden", "hades", "alan"],
        ),
    ] {
        assert_eq!(
            ids(&sort_playable(&GAMES, by, reversed, true)),
            order,
            "{} {reversed}",
            by.as_str()
        );
    }
}

#[test]
fn playable_first_keeps_unknown_sizes_and_dates_last_within_each_part_reversed_too() {
    let games = [
        game(
            "un-mid",
            json!({ "title": "Un Mid", "installed": false, "user": { "installSize": 20 * GB } }),
        ),
        game(
            "in-small",
            json!({ "title": "In Small", "user": { "installSize": 5 * GB } }),
        ),
        game(
            "un-unknown",
            json!({ "title": "Un Unknown", "installed": false }),
        ),
        game("in-unknown", json!({ "title": "In Unknown" })),
        game(
            "in-big",
            json!({ "title": "In Big", "user": { "installSize": 50 * GB } }),
        ),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Size, false)),
        ["in-big", "un-mid", "in-small", "in-unknown", "un-unknown"]
    );
    assert_eq!(
        ids(&sort_playable(&games, LibrarySort::Size, false, true)),
        ["in-big", "in-small", "in-unknown", "un-mid", "un-unknown"]
    );
    assert_eq!(
        ids(&sort_playable(&games, LibrarySort::Size, true, true)),
        ["in-small", "in-big", "in-unknown", "un-mid", "un-unknown"]
    );
    let dated = [
        game(
            "un-new",
            json!({ "installed": false, "metadata": { "releaseDate": "2024-01-01" } }),
        ),
        plain("in-none"),
        released("in-old", "1999-01-01"),
        away("un-none"),
        released("in-new", "2020-01-01"),
    ];
    assert_eq!(
        ids(&sort_playable(&dated, LibrarySort::Release, false, true)),
        ["in-new", "in-old", "in-none", "un-new", "un-none"]
    );
    assert_eq!(
        ids(&sort_playable(&dated, LibrarySort::Release, true, true)),
        ["in-old", "in-new", "in-none", "un-new", "un-none"]
    );
}

// sortLibrary with downloads first

fn downloads_first(
    downloading: &DownloadRanks,
    playable_first: bool,
    reversed: bool,
) -> Vec<String> {
    sort_library(
        &queue_games(),
        LibrarySort::TitleAsc,
        Some(reversed),
        None,
        None,
        Some(playable_first),
        None,
        None,
        None,
        None,
        Some(downloading),
    )
    .into_iter()
    .map(|g| g.id)
    .collect()
}

fn queue_games() -> [Game; 6] {
    [
        away("a"),
        plain("b"),
        away("c"),
        plain("d"),
        away("e"),
        away("f"),
    ]
}

fn ranks(list: &[&str]) -> DownloadRanks {
    list.iter()
        .enumerate()
        .map(|(rank, id)| (id.to_string(), rank))
        .collect()
}

#[test]
fn downloads_first_puts_the_downloads_first_in_their_queue_order_then_the_playable_games_then_the_rest(
) {
    let queue = ranks(&["e", "c"]);
    assert_eq!(
        downloads_first(&queue, true, false),
        ["e", "c", "b", "d", "a", "f"]
    );
    // The other parts keep the sort's direction; the downloads keep the queue's order.
    assert_eq!(
        downloads_first(&queue, true, true),
        ["e", "c", "d", "b", "f", "a"]
    );
}

#[test]
fn downloads_first_leaves_a_playable_game_in_the_set_with_the_playable_ones() {
    assert_eq!(
        downloads_first(&ranks(&["b"]), true, false),
        ["b", "d", "a", "c", "e", "f"]
    );
}

#[test]
fn downloads_first_ignores_the_downloads_when_playable_first_is_off_and_an_empty_set_changes_nothing(
) {
    assert_eq!(
        downloads_first(&ranks(&["e"]), false, false),
        ["a", "b", "c", "d", "e", "f"]
    );
    assert_eq!(
        downloads_first(&DownloadRanks::new(), true, false),
        ids(&sort_playable(
            &queue_games(),
            LibrarySort::TitleAsc,
            false,
            true
        ))
    );
}

#[test]
fn downloads_first_does_not_change_its_input() {
    let input = queue_games();
    let queue = ranks(&["f"]);
    playable_first_order(&input, Some(&queue));
    assert_eq!(ids(&input), ["a", "b", "c", "d", "e", "f"]);
    assert!(is_downloading_card(&away("f"), Some(&queue)));
    assert!(!is_downloading_card(&plain("f"), Some(&queue)));
    assert!(!is_downloading_card(&away("f"), None));
}

// sortLibrary by install size

const MEASURED_AT: &str = "2026-11-01T00:00:00.000Z";

fn measured(bytes: i64, path: &str) -> Value {
    json!({ "bytes": bytes, "how": "folder", "path": path, "measuredAt": MEASURED_AT })
}

fn unmeasurable() -> Value {
    json!({ "bytes": 0, "how": "folder", "measuredAt": MEASURED_AT, "unmeasurable": true })
}

fn storage(bytes: i64, how: &str) -> Value {
    json!({ "storage": { "bytes": bytes, "how": how, "checkedAt": MEASURED_AT } })
}

fn sized() -> [Game; 6] {
    [
        game(
            "small",
            json!({ "title": "Small", "user": { "installSize": 2 * GB } }),
        ),
        game(
            "unknown-b",
            json!({ "title": "Unknown B", "installed": false }),
        ),
        game(
            "big",
            json!({ "title": "Big", "installSize": measured(80 * GB, r"C:\Games\Big") }),
        ),
        game(
            "store",
            json!({ "title": "Store", "installed": false, "metadata": storage(20 * GB, "steam") }),
        ),
        game(
            "unknown-a",
            json!({ "title": "Unknown A", "installed": false }),
        ),
        game(
            "tie",
            json!({ "title": "Tie", "user": { "installSize": 20 * GB } }),
        ),
    ]
}

#[test]
fn install_size_puts_the_largest_first_ties_by_title_unknown_sizes_last_alphabetically() {
    assert_eq!(
        ids(&sort(&sized(), LibrarySort::Size, false)),
        ["big", "store", "tie", "small", "unknown-a", "unknown-b"]
    );
}

#[test]
fn install_size_puts_the_smallest_first_when_reversed_unknown_sizes_still_last_alphabetically() {
    assert_eq!(
        ids(&sort(&sized(), LibrarySort::Size, true)),
        ["small", "tie", "store", "big", "unknown-a", "unknown-b"]
    );
}

#[test]
fn install_size_lets_the_size_the_user_entered_win_over_the_measured_and_store_sizes() {
    let games = [
        game(
            "measured",
            json!({ "title": "Measured", "installSize": measured(50 * GB, r"C:\Games\M") }),
        ),
        game(
            "user",
            json!({
                "title": "User",
                "installSize": measured(GB, r"C:\Games\U"),
                "metadata": storage(2 * GB, "steam"),
                "user": { "installSize": 90 * GB }
            }),
        ),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Size, false)),
        ["user", "measured"]
    );
    assert_eq!(
        ids(&sort(&games, LibrarySort::Size, true)),
        ["measured", "user"]
    );
}

#[test]
fn install_size_falls_back_to_the_store_size_for_an_installed_game_that_cannot_be_measured() {
    let games = [
        game(
            "nothing",
            json!({ "title": "Nothing", "installSize": unmeasurable() }),
        ),
        game(
            "unmeasurable",
            json!({
                "title": "Unmeasurable",
                "installSize": unmeasurable(),
                "metadata": storage(40 * GB, "gog")
            }),
        ),
        game(
            "measured",
            json!({ "title": "Measured", "installSize": measured(10 * GB, r"C:\Games\M") }),
        ),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Size, false)),
        ["unmeasurable", "measured", "nothing"]
    );
    assert_eq!(
        ids(&sort(&games, LibrarySort::Size, true)),
        ["measured", "unmeasurable", "nothing"]
    );
}

// sortLibrary with a card size

#[test]
fn card_size_sorts_by_the_size_it_is_given_a_card_whose_own_copy_has_none_uses_another_copy() {
    let named = |id: &str, title: &str| Game {
        id: id.to_string(),
        title: title.to_string(),
        ..GAMES[0].clone()
    };
    let games = [named("a", "A"), named("b", "B")];
    let sizes: HashMap<&str, i64> = HashMap::from([("a", 1), ("b", 2)]);
    let size_of = |g: &Game| sizes.get(g.id.as_str()).copied();
    let sorted = |reversed: bool| {
        sort_library(
            &games,
            LibrarySort::Size,
            Some(reversed),
            Some(&size_of),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };
    assert_eq!(ids(&sorted(false)), ["b", "a"]);
    assert_eq!(ids(&sorted(true)), ["a", "b"]);
}

// Of the port: what JavaScript's `Date.parse`, `trim()` and `\s` read.

#[test]
fn sort_library_reads_dates_and_spaces_as_javascript_did() {
    let added = |id: &str, at: &str| game(id, json!({ "addedAt": at }));
    let games = [
        added("unknown", "no date"),
        added("empty", ""),
        added("day", "2026-02-01"),
        added("written", "March 15, 2026"),
        added("zoned", "2026-02-20T00:00:00+02:00"),
        added("basic-zone", "2026-04-01T00:00:00+0200"),
    ];
    assert_eq!(
        ids(&sort(&games, LibrarySort::Added, false)),
        ["basic-zone", "written", "zoned", "day", "empty", "unknown"]
    );
    assert_eq!(found(&GAMES, query("\u{feff}wake\u{a0}alan")), ["alan"]);
    let short = Platform {
        short_name: Some("\u{feff}".to_string()),
        ..PLATFORMS[0].clone()
    };
    assert_eq!(tab_label(&short), "Nintendo SNES");
}
