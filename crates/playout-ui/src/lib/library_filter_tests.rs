//! Whether a Library tab shows a game's card: the grid's filtering, asked by a game page's buttons.

use std::collections::HashSet;

use indexmap::IndexMap;
use playout_shared::difficulty::EffectiveDifficulty;
use playout_shared::types::{CustomFilter, Game, Platform};
use serde_json::{json, Value};

use super::copies::CopyGroup;
use super::library_filter::*;
use super::platform_filters::ALL_ROM_PLATFORMS;
use super::reviews::ReviewValue;
use super::store_filters::ALL_STORES;

/// A game with `patch` over the defaults, field by field (the TS `{ ...defaults, ...patch }`).
fn game(id: &str, patch: Value) -> Game {
    let mut fields = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": id,
        "sortTitle": id,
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

fn with_metadata(id: &str, metadata: Value) -> Game {
    game(id, json!({ "metadata": metadata }))
}

fn tagged(id: &str, tags: &[&str]) -> Game {
    with_metadata(id, json!({ "steamTags": steam_tags(tags) }))
}

fn steam_tags(tags: &[&str]) -> Value {
    json!({ "tags": tags, "updatedAt": "2026-01-01T00:00:00.000Z" })
}

fn epic(id: &str) -> Game {
    game(id, json!({ "source": "epic", "platformId": "epic" }))
}

fn group(game: &Game, copies: &[&Game]) -> CopyGroup {
    CopyGroup {
        game: game.clone(),
        copies: copies.iter().map(|copy| (*copy).clone()).collect(),
    }
}

fn strings(texts: &[&str]) -> Vec<String> {
    texts.iter().map(|text| text.to_string()).collect()
}

fn ids(texts: &[&str]) -> Option<HashSet<String>> {
    Some(texts.iter().map(|text| text.to_string()).collect())
}

fn none() -> TabCardFilters {
    TabCardFilters::default()
}

/// The games of `sources(games, patch)`, with the settings a test changes.
#[derive(Clone)]
struct Library {
    games: Vec<Game>,
    show_hidden: bool,
}

fn library(games: &[&Game]) -> Library {
    Library {
        games: games.iter().map(|game| (*game).clone()).collect(),
        show_hidden: false,
    }
}

impl Library {
    fn shows(&self, game_id: &str, filters: &TabCardFilters) -> bool {
        let platforms: Vec<Platform> = serde_json::from_value(json!([
            { "id": "steam", "name": "Steam", "kind": "store", "icon": "steam", "sortOrder": 10 },
            {
                "id": "ps2",
                "name": "PlayStation 2",
                "kind": "system",
                "icon": "playstation",
                "sortOrder": 200
            }
        ]))
        .expect("platforms");
        let platforms_by_id: IndexMap<String, Platform> =
            platforms.into_iter().map(|p| (p.id.clone(), p)).collect();
        let sources = LibrarySources {
            games: &self.games,
            remote: None,
            platforms_by_id: &platforms_by_id,
            show_uninstalled: true,
            show_hidden: self.show_hidden,
            show_host_games: true,
            show_duplicates: false,
        };
        tab_shows_game(game_id, &sources, filters)
    }
}

fn kept_ids(result: &FilteredTabGroups) -> Vec<&str> {
    result.kept.iter().map(|g| g.game.id.as_str()).collect()
}

// tabShowsGame

fn portal() -> Game {
    with_metadata(
        "portal",
        json!({ "developers": ["Valve"], "publishers": ["Valve"] }),
    )
}

fn okami() -> Game {
    game(
        "okami",
        json!({
            "source": "rom",
            "platformId": "ps2",
            "metadata": { "developers": ["Clover Studio"], "publishers": ["Capcom"] }
        }),
    )
}

fn by_developer(name: &str) -> TabCardFilters {
    TabCardFilters {
        developers: strings(&[name]),
        ..none()
    }
}

#[test]
fn shows_a_game_matching_the_tabs_filters_developers_included() {
    let all = library(&[&portal(), &okami()]);
    assert!(all.shows("portal", &none()));
    assert!(all.shows("portal", &by_developer("valve")));
    assert!(!all.shows("okami", &by_developer("Valve")));
}

fn custom_filters(value: Value) -> Vec<CustomFilter> {
    serde_json::from_value(value).expect("custom filters")
}

#[test]
fn shows_only_the_games_of_the_custom_filters_picked_ignoring_ids_with_no_filter() {
    let filters = custom_filters(json!([
        { "id": "cf1", "name": "Hard", "icon": "skull", "gameIds": ["okami"] },
        { "id": "cf2", "name": "Valve", "icon": "star", "gameIds": ["portal", "gone"] }
    ]));
    let all = library(&[&portal(), &okami()]);
    let tab = |custom: &[&str]| TabCardFilters {
        custom: strings(custom),
        custom_filters: filters.clone(),
        ..none()
    };
    assert!(!all.shows("portal", &tab(&["cf1"])));
    assert!(all.shows("okami", &tab(&["cf1"])));
    assert!(all.shows("portal", &tab(&["cf1", "cf2"])));
    // A tab naming a filter this PC does not have (deleted, another PC's) does not narrow.
    assert!(all.shows("portal", &tab(&["cf-other"])));
    // Without the filters themselves the picked ids cannot narrow: callers must pass them (the bug this guards).
    let without = TabCardFilters {
        custom: strings(&["cf1"]),
        ..none()
    };
    assert!(all.shows("portal", &without));
}

#[test]
fn does_not_show_a_pc_games_card_on_a_ps2_tab_given_its_developer() {
    let all = library(&[&portal(), &okami()]);
    let ps2_tab = |developer: &str| TabCardFilters {
        platforms: strings(&["ps2"]),
        ..by_developer(developer)
    };
    assert!(!all.shows("portal", &ps2_tab("Valve")));
    assert!(all.shows("okami", &ps2_tab("Clover Studio")));
}

#[test]
fn does_not_show_a_hidden_game_with_show_hidden_off_unless_the_tab_is_filters_hidden() {
    let hidden = Game {
        hidden: true,
        ..portal()
    };
    let tab = by_developer("Valve");
    let hidden_tab = TabCardFilters {
        hidden: true,
        ..tab.clone()
    };
    let only_hidden = library(&[&hidden]);
    assert!(!only_hidden.shows("portal", &tab));
    let shown = Library {
        show_hidden: true,
        ..only_hidden.clone()
    };
    assert!(shown.shows("portal", &tab));
    assert!(only_hidden.shows("portal", &hidden_tab));
    // Filters > Hidden shows only hidden games.
    assert!(!library(&[&portal()]).shows("portal", &hidden_tab));
}

#[test]
fn takes_the_tabs_other_filters_and_search_into_account() {
    let only = library(&[&portal()]);
    let tab = || by_developer("Valve");
    let searching = |query: &str| TabCardFilters {
        query: query.to_string(),
        ..tab()
    };
    let favorites = TabCardFilters {
        favorites: true,
        ..tab()
    };
    assert!(!only.shows("portal", &favorites));
    assert!(!only.shows("portal", &searching("zelda")));
    assert!(only.shows("portal", &searching("port")));
    assert!(!only.shows("missing", &tab()));
}

fn players(choices: &[&str], lan_party: Option<HashSet<String>>) -> TabCardFilters {
    TabCardFilters {
        players: strings(choices),
        lan_party,
        ..none()
    }
}

/// Beside the other Local Multiplayer choices.
#[test]
fn lan_party_shows_the_games_the_core_lists_as_offered_peerparty() {
    let only = library(&[&portal()]);
    let shows = |lan_party| only.shows("portal", &players(&["lan-party"], lan_party));
    assert!(!shows(None));
    assert!(!shows(ids(&["other"])));
    assert!(shows(ids(&["portal"])));
    // Any choice picked keeps the card (L.A.N. Party or All Local Multiplayer).
    let both = players(&["lan-party", "local-all"], ids(&[]));
    assert!(!only.shows("portal", &both));
}

#[test]
fn split_screen_shows_the_same_games_as_lan_party_never_by_metadata() {
    let only = library(&[&portal()]);
    let shows = |lan_party| only.shows("portal", &players(&["split-screen"], lan_party));
    assert!(!shows(None));
    assert!(shows(ids(&["portal"])));
    assert!(!shows(ids(&["other"])));
}

// Filters > Difficulty

fn difficulty(levels: &[&str]) -> TabCardFilters {
    TabCardFilters {
        difficulty: strings(levels),
        ..none()
    }
}

fn picked(id: &str, level: &str) -> Game {
    with_metadata(id, json!({ "difficulty": level }))
}

/// The user's picks, laid over the games as they leave the core.
fn picks() -> Library {
    library(&[
        &picked("cuphead", "impossible"),
        &picked("stardew", "story"),
        &plain("unknown"),
        &picked("picked", "easy"),
    ])
}

#[test]
fn keeps_the_games_whose_level_is_among_the_levels_picked() {
    let all = picks();
    assert!(all.shows("cuphead", &difficulty(&["impossible"])));
    assert!(!all.shows("cuphead", &difficulty(&["hard"])));
    assert!(all.shows("stardew", &difficulty(&["story", "hard"])));
    assert!(all.shows("picked", &difficulty(&["easy"])));
    assert!(!all.shows("picked", &difficulty(&["impossible"])));
}

#[test]
fn counts_a_game_without_a_pick_as_medium() {
    let all = picks();
    assert!(all.shows("unknown", &difficulty(&["medium"])));
    assert!(!all.shows("unknown", &difficulty(&["easy", "hard"])));
}

#[test]
fn gives_a_game_without_a_pick_its_steam_tags_level_and_a_pick_beats_the_tag() {
    let overridden = with_metadata(
        "overridden",
        json!({ "difficulty": "impossible", "steamTags": steam_tags(&["Casual"]) }),
    );
    let all = library(&[
        &tagged("novel", &["Visual Novel"]),
        &tagged("casual", &["Casual"]),
        &tagged("souls", &["Souls-like", "Casual"]),
        &overridden,
    ]);
    let level = |id: &str, level: &str| all.shows(id, &difficulty(&[level]));
    assert!(level("novel", "story"));
    assert!(level("casual", "easy"));
    assert!(level("souls", "hard"));
    assert!(!level("souls", "easy"));
    assert!(level("overridden", "impossible"));
    assert!(!level("overridden", "easy"));
}

#[test]
fn keeps_every_game_while_no_level_is_picked() {
    let all = picks();
    for id in ["cuphead", "stardew", "unknown", "picked"] {
        assert!(all.shows(id, &difficulty(&[])));
        assert!(all.shows(id, &none()));
    }
}

/// Only with none picked; a pick puts it on a level.
#[test]
fn shows_a_utilities_game_na_tools_under_no_level() {
    let fixed = with_metadata(
        "fixed",
        json!({ "difficulty": "hard", "steamTags": steam_tags(&["Utilities"]) }),
    );
    let all = library(&[&tagged("tool", &["Utilities", "Casual"]), &fixed]);
    let levels = ["story", "easy", "medium", "hard", "impossible"];
    for level in levels {
        assert!(!all.shows("tool", &difficulty(&[level])));
    }
    assert!(!all.shows("tool", &difficulty(&levels)));
    // Not even a stray 'tools' in a saved filter shows it.
    assert!(!all.shows("tool", &difficulty(&["tools"])));
    assert!(all.shows("tool", &difficulty(&[])));
    assert!(all.shows("tool", &none()));
    // The user's pick beats the tag.
    assert!(all.shows("fixed", &difficulty(&["hard"])));
}

// Sort > Active Players of a card with copies

#[test]
fn uses_another_copys_count_when_the_cards_own_copy_has_none() {
    let online = |id: &str, count: i64| {
        with_metadata(
            id,
            json!({ "currentPlayers": { "count": count, "updatedAt": "2026-11-25T11:00:00.000Z" } }),
        )
    };
    let (epic, steam, own) = (epic("epic:cs"), online("steam:730", 500), online("own", 7));
    let groups = [group(&epic, &[&epic, &steam]), group(&own, &[&own, &steam])];
    let result = filter_tab_groups(&groups, &[epic, steam, own], &none());
    assert_eq!(result.players_of_group.get("epic:cs"), Some(&500));
    // The card's own copy's count first.
    assert_eq!(result.players_of_group.get("own"), Some(&7));
}

// Sort > Difficulty of a card with copies

/// Own pick, another copy's pick, a tag, else Medium.
#[test]
fn uses_the_level_filters_difficulty_uses() {
    let epic = epic("epic:x");
    let steam = picked("steam:x", "impossible");
    let casual = tagged("tagged", &["Casual"]);
    let own = picked("own", "story");
    let groups = [
        group(&epic, &[&epic, &steam]),
        group(&own, &[&own, &steam]),
        group(&casual, &[&casual]),
        group(&plain("plain"), &[]),
    ];
    let result = filter_tab_groups(&groups, &[epic, steam, own, casual], &none());
    let level = |id: &str| result.difficulty_of_group[id];
    assert_eq!(level("epic:x"), EffectiveDifficulty::Impossible);
    assert_eq!(level("own"), EffectiveDifficulty::Story);
    assert_eq!(level("tagged"), EffectiveDifficulty::Easy);
    assert_eq!(level("plain"), EffectiveDifficulty::Medium);
}

#[test]
fn labels_a_card_na_tools_from_any_copys_utilities_tag_unless_a_copy_has_a_pick() {
    let epic = epic("epic:t");
    let steam = tagged("steam:t", &["Utilities"]);
    let easy = picked("picked", "easy");
    let groups = [
        group(&epic, &[&epic, &steam]),
        group(&easy, &[&easy, &steam]),
    ];
    let result = filter_tab_groups(&groups, &[epic, steam, easy], &none());
    let level = |id: &str| result.difficulty_of_group[id];
    assert_eq!(level("epic:t"), EffectiveDifficulty::Tools);
    assert_eq!(level("picked"), EffectiveDifficulty::Easy);
}

// Sort > H.L.T.B. of a card with copies

#[test]
fn uses_the_time_filters_hltb_uses_own_copys_else_another_copys() {
    let epic = epic("epic:x");
    let steam = with_metadata("steam:x", json!({ "hltb": { "main": 30 } }));
    let own = with_metadata("own", json!({ "hltb": { "solo": 7 } }));
    let groups = [
        group(&epic, &[&epic, &steam]),
        group(&own, &[&own, &steam]),
        group(&plain("plain"), &[]),
    ];
    let filters = TabCardFilters {
        hltb: strings(&["h-20-50"]),
        ..none()
    };
    let result = filter_tab_groups(&groups, &[epic, steam, own], &filters);
    assert_eq!(result.hltb_of_group.get("epic:x"), Some(&30.0));
    assert_eq!(result.hltb_of_group.get("own"), Some(&7.0));
    assert_eq!(result.hltb_of_group.get("plain"), None);
    // The filter goes by the same time.
    assert_eq!(kept_ids(&result), ["epic:x"]);
}

// Sort > Reviews of a card with copies

#[test]
fn uses_another_copys_score_and_that_copys_count_when_the_cards_own_copy_has_none() {
    let epic = epic("epic:cs");
    let steam = with_metadata(
        "steam:730",
        json!({ "reviewScore": { "source": "steam", "score": 88, "count": 9000 } }),
    );
    let own = with_metadata(
        "own",
        json!({ "reviewScore": { "source": "igdb", "score": 71 } }),
    );
    let groups = [
        group(&epic, &[&epic, &steam]),
        group(&own, &[&own, &steam]),
        group(&plain("alone"), &[]),
    ];
    let result = filter_tab_groups(&groups, &[epic, steam, own], &none());
    let review = |id: &str| result.reviews_of_group.get(id).copied();
    assert_eq!(
        review("epic:cs"),
        Some(ReviewValue {
            score: 88.0,
            count: 9000
        })
    );
    // The card's own copy's score first (no count: 0).
    assert_eq!(
        review("own"),
        Some(ReviewValue {
            score: 71.0,
            count: 0
        })
    );
    assert_eq!(review("alone"), None);
}

// Filters > Reviews

fn scored(id: &str, score: f64, source: &str) -> Game {
    with_metadata(
        id,
        json!({ "reviewScore": { "source": source, "score": score } }),
    )
}

fn reviews(bands: &[&str]) -> TabCardFilters {
    TabCardFilters {
        reviews: strings(bands),
        ..none()
    }
}

fn reviewed() -> Library {
    library(&[
        &scored("top", 100.0, "steam"),
        &scored("great", 95.0, "steam"),
        &scored("good", 94.9, "igdb"),
        &scored("mixed", 59.9, "steam"),
        &scored("poor", 12.0, "steam"),
        &plain("none"),
        // The scrapers' rating is not the page's score: no band.
        &with_metadata("rated", json!({ "rating": 90 })),
    ])
}

#[test]
fn keeps_the_games_whose_score_is_in_a_band_picked() {
    let all = reviewed();
    assert!(all.shows("top", &reviews(&["r95"])));
    assert!(all.shows("great", &reviews(&["r95"])));
    assert!(!all.shows("good", &reviews(&["r95"])));
    assert!(all.shows("good", &reviews(&["r90"])));
    assert!(all.shows("mixed", &reviews(&["r40"])));
    assert!(!all.shows("mixed", &reviews(&["r60"])));
    assert!(all.shows("poor", &reviews(&["r0"])));
}

#[test]
fn keeps_a_game_in_any_of_several_bands_picked() {
    let all = reviewed();
    let picked = reviews(&["r95", "r0"]);
    assert!(["top", "great", "poor"]
        .iter()
        .all(|id| all.shows(id, &picked)));
    assert!(!["good", "mixed"].iter().any(|id| all.shows(id, &picked)));
}

#[test]
fn hides_a_game_without_a_score_while_any_band_is_picked() {
    let all = reviewed();
    for band in ["r95", "r90", "r85", "r80", "r75", "r70", "r60", "r40", "r0"] {
        assert!(!all.shows("none", &reviews(&[band])));
        assert!(!all.shows("rated", &reviews(&[band])));
    }
}

#[test]
fn keeps_every_game_while_no_band_is_picked() {
    let all = reviewed();
    for id in ["top", "great", "good", "mixed", "poor", "none", "rated"] {
        assert!(all.shows(id, &reviews(&[])));
        assert!(all.shows(id, &none()));
    }
}

#[test]
fn uses_another_copys_score_when_the_cards_own_copy_has_none_its_own_first() {
    let epic = epic("epic:x");
    let steam = scored("steam:x", 91.0, "steam");
    let own = scored("own", 72.0, "steam");
    let groups = [group(&epic, &[&epic, &steam]), group(&own, &[&own, &steam])];
    let result = filter_tab_groups(&groups, &[epic, steam, own], &reviews(&["r90"]));
    assert_eq!(kept_ids(&result), ["epic:x"]);
}

// Filters > Custom

fn kept_by_custom(custom: &[&str]) -> Vec<String> {
    let games = ["hades", "celeste", "portal"].map(plain);
    let groups: Vec<CopyGroup> = games.iter().map(|g| group(g, &[g])).collect();
    let filters = TabCardFilters {
        custom: strings(custom),
        custom_filters: custom_filters(json!([
            {
                "id": "cf1",
                "name": "Hard",
                "icon": "skull",
                "gameIds": ["celeste", "gone-from-library"]
            },
            { "id": "cf2", "name": "Story", "icon": "book", "gameIds": ["hades"] }
        ])),
        ..none()
    };
    filter_tab_groups(&groups, &games, &filters)
        .kept
        .into_iter()
        .map(|g| g.game.id)
        .collect()
}

#[test]
fn keeps_a_game_in_any_of_the_filters_picked() {
    assert_eq!(kept_by_custom(&["cf1"]), ["celeste"]);
    assert_eq!(kept_by_custom(&["cf1", "cf2"]), ["hades", "celeste"]);
}

#[test]
fn keeps_every_game_with_none_picked_or_only_ids_with_no_filter_here() {
    let every = ["hades", "celeste", "portal"];
    assert_eq!(kept_by_custom(&[]), every);
    assert_eq!(kept_by_custom(&["another-pc"]), every);
    assert_eq!(kept_by_custom(&["another-pc", "cf2"]), ["hades"]);
}

#[test]
fn keeps_a_card_when_any_of_its_copies_is_in_the_filter() {
    let steam = plain("steam-copy");
    let epic = game("epic-copy", json!({ "source": "epic" }));
    let filters = TabCardFilters {
        custom: strings(&["cf"]),
        custom_filters: custom_filters(json!([
            { "id": "cf", "name": "X", "icon": "star", "gameIds": ["epic-copy"] }
        ])),
        ..none()
    };
    let groups = [group(&steam, &[&steam, &epic])];
    let result = filter_tab_groups(&groups, &[steam, epic], &filters);
    assert_eq!(kept_ids(&result), ["steam-copy"]);
}

// Filters > Platform with All Platforms and All Stores both on

fn both_sides() -> TabCardFilters {
    TabCardFilters {
        platforms: strings(&[ALL_ROM_PLATFORMS]),
        stores: strings(&[ALL_STORES]),
        ..none()
    }
}

/// PC and emulation alike (each alone still keeps only its half).
#[test]
fn both_shows_every_game() {
    let all = library(&[&portal(), &okami()]);
    assert!(all.shows("portal", &both_sides()));
    assert!(all.shows("okami", &both_sides()));
    let roms = TabCardFilters {
        stores: Vec::new(),
        ..both_sides()
    };
    let stores = TabCardFilters {
        platforms: Vec::new(),
        ..both_sides()
    };
    assert!(!all.shows("portal", &roms));
    assert!(!all.shows("okami", &stores));
}

#[test]
fn both_keeps_the_other_filters_working_as_usual() {
    let all = library(&[&portal(), &okami()]);
    let valve = TabCardFilters {
        developers: strings(&["Valve"]),
        ..both_sides()
    };
    assert!(all.shows("portal", &valve));
    assert!(!all.shows("okami", &valve));
}

#[test]
fn both_is_one_card_per_game_as_with_no_platform_filter() {
    let (platforms, stores) = (strings(&[ALL_ROM_PLATFORMS]), strings(&[ALL_STORES]));
    assert!(every_platform_and_store(&platforms, &stores));
    assert!(!every_copy_of("", &platforms, &stores));
    assert!(every_copy_of("", &[], &stores));
    let pool = tab_pool_of(&[portal(), okami()], &platforms, &stores, &|_: &str| None);
    assert_eq!(pool.len(), 2);
}
