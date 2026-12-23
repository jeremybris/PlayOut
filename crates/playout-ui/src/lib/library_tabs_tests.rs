use std::collections::{HashMap, HashSet};

use playout_shared::types::{
    Game, LibrarySortId, LibraryTabDef, LibraryTabFilters, Platform, PlatformKind,
};
use serde_json::{json, Value};

use crate::lib::library_tabs::{
    all_games_name, capped_tab_groups, clearable_choices, creator_names, empty_tab_filters,
    has_recommended_tab, has_tab_choice, matches_creators, migrate_saved_tab_def, migrate_tab_def,
    migrate_tabs, move_tab, neighbour_after_removal, new_tab_def, new_tab_id, platform_label_of,
    same_tab_filters, savable_tab_def, savable_tabs, strip_tabs, tab_filters_of, tab_name,
    tab_runs, toggled_choice, without_choice, ChoicePatch, NewTabDefOptions, RecommendedTab,
    TabChoice, TabNameKind, TabNamePart, TabRun, DEFAULT_TAB_SORT, RECOMMENDED_TABS,
};
use crate::lib::library_view::{
    LibraryTab, LIBRARY_ALL_TAB, LIBRARY_OTHER_TAB, LIBRARY_SETTINGS_TAB,
};

fn list(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

/// `tabFiltersOf({ ... })`: the filters given, absent ones at their defaults.
fn filters_of(source: LibraryTabFilters) -> LibraryTabFilters {
    tab_filters_of(&source)
}

fn genres(values: &[&str]) -> LibraryTabFilters {
    LibraryTabFilters {
        genres: list(values),
        ..Default::default()
    }
}

/// `newTabDef({ filters }, id)`.
fn tab_with(filters: LibraryTabFilters, id: &str) -> LibraryTabDef {
    new_tab_def(
        NewTabDefOptions {
            filters: Some(filters),
            ..Default::default()
        },
        Some(id),
    )
}

/// `newTabDef({}, id)`.
fn plain_tab(id: &str) -> LibraryTabDef {
    new_tab_def(NewTabDefOptions::default(), Some(id))
}

/// `newTabDef()` with a sort and the playable-first button.
fn sorted_tab(sort: LibrarySortId, playable_first: bool) -> LibraryTabDef {
    new_tab_def(
        NewTabDefOptions {
            sort: Some(sort),
            playable_first: Some(playable_first),
            ..Default::default()
        },
        None,
    )
}

fn name_of(filters: LibraryTabFilters) -> String {
    tab_name(&filters_of(filters), None, None)
}

/// A saved tab: `def` as JSON with `patch`'s fields laid over it.
fn saved(def: &LibraryTabDef, patch: Value) -> Value {
    let mut out = serde_json::to_value(def).expect("a tab as JSON");
    if let (Some(out), Some(patch)) = (out.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

fn has_property(filters: &LibraryTabFilters, key: &str) -> bool {
    serde_json::to_value(filters)
        .expect("filters as JSON")
        .get(key)
        .is_some()
}

fn ids(defs: &[LibraryTabDef]) -> Vec<&str> {
    defs.iter().map(|d| d.id.as_str()).collect()
}

fn platform(id: &str, name: &str, kind: PlatformKind) -> Platform {
    Platform {
        id: id.to_string(),
        name: name.to_string(),
        short_name: Some(name.to_string()),
        kind,
        icon: String::new(),
        sort_order: 0,
        manufacturer: None,
        release_year: None,
    }
}

fn library_tab(id: &str, label: &str) -> LibraryTab {
    LibraryTab {
        id: id.to_string(),
        label: label.to_string(),
        platform: None,
        platform_ids: None,
        groups: None,
    }
}

fn other_tab(platform_ids: &[&str]) -> LibraryTab {
    LibraryTab {
        platform_ids: Some(list(platform_ids)),
        ..library_tab(LIBRARY_OTHER_TAB, "Other")
    }
}

// newTabDef

#[test]
fn is_all_games_on_title_a_z_with_playable_first_by_default() {
    let def = new_tab_def(NewTabDefOptions::default(), None);
    assert_eq!(def.filters, empty_tab_filters());
    assert_eq!(def.sort, DEFAULT_TAB_SORT);
    assert_eq!(DEFAULT_TAB_SORT.as_str(), "title-asc");
    assert!(def.playable_first);
    assert!(!sorted_tab(DEFAULT_TAB_SORT, false).playable_first);
    assert!(!def.sort_reversed);
    assert_eq!(def.query, None);
}

#[test]
fn gives_every_tab_its_own_id_never_a_fixed_one() {
    let ids: HashSet<String> = (0..50)
        .map(|_| new_tab_id(Some(1_700_000_000_000)))
        .collect();
    assert_eq!(ids.len(), 50);
    assert!(!ids.contains(LIBRARY_SETTINGS_TAB));
}

#[test]
fn writes_the_time_and_the_counter_of_an_id_in_base_36() {
    // (1_700_000_000_000).toString(36) is 'loyw3v28'; the first id of a window counts 1.
    assert_eq!(new_tab_id(Some(1_700_000_000_000)), "tloyw3v281");
}

// tabFiltersOf / sameTabFilters

#[test]
fn copies_every_list() {
    let source = LibraryTabFilters {
        tags: list(&["rpg"]),
        ..empty_tab_filters()
    };
    let mut copy = tab_filters_of(&source);
    copy.tags.push("action".to_string());
    assert_eq!(source.tags, ["rpg"]);
}

#[test]
fn turns_genres_picked_before_genre_and_tags_merged_into_the_genre_choices() {
    // One that is no choice any more goes.
    let f = filters_of(LibraryTabFilters {
        genres: list(&["Role-playing (RPG)", "Indie", "Action"]),
        tags: list(&["action"]),
        ..Default::default()
    });
    assert!(f.genres.is_empty());
    assert_eq!(f.tags, ["action", "rpg"]);
}

#[test]
fn ignores_the_order_inside_a_list() {
    let stores = |stores: &[&str], favorites: bool| {
        filters_of(LibraryTabFilters {
            stores: list(stores),
            favorites,
            ..Default::default()
        })
    };
    let a = stores(&["epic", "gog"], false);
    assert!(same_tab_filters(&a, &stores(&["gog", "epic"], false)));
    assert!(!same_tab_filters(&a, &stores(&["epic"], false)));
    assert!(!same_tab_filters(&a, &stores(&["epic", "gog"], true)));
}

fn controls(values: &[&str]) -> LibraryTabFilters {
    LibraryTabFilters {
        controls: list(values),
        ..Default::default()
    }
}

// a saved tab with the Touch controls choice

#[test]
fn loads_with_touch_still_picked_and_names_the_tab_by_it() {
    let f = filters_of(controls(&["touch", "controller"]));
    assert_eq!(f.controls, ["touch", "controller"]);
    assert_eq!(name_of(controls(&["touch"])), "Touch");
}

// a saved tab with the Lightgun controls choice

#[test]
fn loads_with_lightgun_still_picked_and_names_the_tab_by_it() {
    let f = filters_of(controls(&["lightgun", "keyboard"]));
    assert_eq!(f.controls, ["lightgun", "keyboard"]);
    assert_eq!(name_of(controls(&["lightgun"])), "Lightgun");
}

// tabName

#[test]
fn is_all_games_with_no_filter() {
    assert_eq!(tab_name(&empty_tab_filters(), None, None), all_games_name());
}

#[test]
fn joins_the_filters_with_a_dot_and_the_choices_of_one_filter_with_a_plus() {
    let name = name_of(LibraryTabFilters {
        stores: list(&["epic"]),
        genres: list(&["RPG"]),
        eras: list(&["y-2020-2025"]),
        ..Default::default()
    });
    assert_eq!(name.split(" · ").count(), 3);
    assert!(name.contains("RPG"));
    assert_eq!(
        name_of(genres(&["RPG", "Action"])),
        "Role Playing Game (RPG) + Action"
    );
}

#[test]
fn puts_the_platform_first_and_favorites_and_hidden_last() {
    let label = |id: &str| {
        if id == "snes" {
            "SNES".to_string()
        } else {
            id.to_string()
        }
    };
    let filters = filters_of(LibraryTabFilters {
        platforms: list(&["snes"]),
        genres: list(&["RPG"]),
        favorites: true,
        ..Default::default()
    });
    assert_eq!(
        tab_name(&filters, Some(&label), None),
        "SNES · Role Playing Game (RPG) · Favorites"
    );
    assert_eq!(
        name_of(LibraryTabFilters {
            hidden: true,
            favorites: true,
            ..Default::default()
        }),
        "Favorites · Hidden"
    );
}

// stripTabs

#[test]
fn is_settings_then_the_tabs_in_their_order_each_named_by_its_filters() {
    let defs = [plain_tab("a"), tab_with(genres(&["RPG"]), "b")];
    let tabs = strip_tabs(&defs, &|id| id.to_string(), None);
    assert_eq!(
        tabs,
        vec![
            library_tab(LIBRARY_SETTINGS_TAB, "Settings"),
            LibraryTab {
                groups: Some(vec![]),
                ..library_tab("a", &all_games_name())
            },
            // Its choices kept for "Icons for tabs".
            LibraryTab {
                groups: Some(vec![vec![TabNamePart {
                    kind: TabNameKind::GenreName,
                    id: "RPG".to_string(),
                    label: "RPG".to_string(),
                }]]),
                ..library_tab("b", "RPG")
            },
        ]
    );
    assert_eq!(TabNameKind::GenreName.as_str(), "genreName");
}

// platformLabelOf

#[test]
fn falls_back_to_the_id_for_an_unknown_platform() {
    let none: HashMap<String, Platform> = HashMap::new();
    let label = platform_label_of(&none);
    assert_eq!(label("ps2"), "ps2");
}

#[test]
fn names_a_known_platform_and_all_platforms() {
    let platforms = HashMap::from([(
        "snes".to_string(),
        platform("snes", "SNES", PlatformKind::System),
    )]);
    let label = platform_label_of(&platforms);
    assert_eq!(label("snes"), "SNES");
    assert_eq!(label("*roms"), "All Platforms");
}

// migrateTabs

#[test]
fn turns_each_platform_tab_into_the_matching_filter_tab_all_on_title_a_z_with_playable_first() {
    let defs = migrate_tabs(&[
        library_tab(LIBRARY_SETTINGS_TAB, "Settings"),
        library_tab(LIBRARY_ALL_TAB, "All Games"),
        LibraryTab {
            platform: Some(platform("epic", "Epic", PlatformKind::Store)),
            ..library_tab("epic", "Epic")
        },
        LibraryTab {
            platform: Some(platform("snes", "SNES", PlatformKind::System)),
            ..library_tab("snes", "SNES")
        },
        other_tab(&["n64", "gba"]),
    ]);
    assert_eq!(
        ids(&defs),
        [LIBRARY_ALL_TAB, "epic", "snes", LIBRARY_OTHER_TAB]
    );
    assert_eq!(defs[0].filters, empty_tab_filters());
    assert_eq!(defs[1].filters.stores, ["epic"]);
    assert_eq!(defs[2].filters.platforms, ["snes"]);
    assert_eq!(defs[3].filters.platforms, ["n64", "gba"]);
    assert!(defs
        .iter()
        .all(|d| d.sort == LibrarySortId::TitleAsc && !d.sort_reversed && d.playable_first));
}

#[test]
fn splits_an_other_tab_of_stores_and_systems_into_a_pc_tab_and_a_platform_tab() {
    let defs = migrate_tabs(&[other_tab(&["ubisoft", "ps2", "xbox"])]);
    let shown: Vec<_> = defs
        .iter()
        .map(|d| {
            (
                d.id.clone(),
                d.filters.stores.clone(),
                d.filters.platforms.clone(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        vec![
            (LIBRARY_ALL_TAB.to_string(), vec![], vec![]),
            (
                format!("{LIBRARY_OTHER_TAB}-stores"),
                list(&["ubisoft", "xbox"]),
                vec![]
            ),
            (LIBRARY_OTHER_TAB.to_string(), vec![], list(&["ps2"])),
        ]
    );
    let one = &migrate_tabs(&[other_tab(&["ea"])])[1];
    assert_eq!(one.id, LIBRARY_OTHER_TAB);
    assert_eq!(one.filters.stores, ["ea"]);
    assert!(one.filters.platforms.is_empty());
}

#[test]
fn always_has_an_all_games_tab() {
    assert_eq!(ids(&migrate_tabs(&[])), [LIBRARY_ALL_TAB]);
}

// migrateTabDef

#[test]
fn turns_the_removed_playable_first_sort_into_recently_played_with_playable_first_on() {
    let reversed = new_tab_def(
        NewTabDefOptions {
            sort_reversed: Some(true),
            ..Default::default()
        },
        Some("a"),
    );
    // reversed Playable First (not-installed first) has no match: it loads unreversed
    assert_eq!(
        migrate_saved_tab_def(&saved(&reversed, json!({ "sort": "playable" }))),
        Some(LibraryTabDef {
            sort: LibrarySortId::Recent,
            sort_reversed: false,
            playable_first: true,
            ..reversed.clone()
        })
    );
    let plain = plain_tab("b");
    assert_eq!(
        migrate_saved_tab_def(&saved(&plain, json!({ "sort": "playable" }))),
        Some(LibraryTabDef {
            sort: LibrarySortId::Recent,
            sort_reversed: false,
            playable_first: true,
            ..plain.clone()
        })
    );
}

#[test]
fn turns_playable_first_on_for_a_tab_saved_before_the_button_and_keeps_a_chosen_sort() {
    let def = new_tab_def(
        NewTabDefOptions {
            sort: Some(LibrarySortId::Size),
            ..Default::default()
        },
        Some("b"),
    );
    let mut rest = saved(&def, json!({}));
    rest.as_object_mut()
        .expect("an object")
        .remove("playableFirst");
    assert_eq!(
        migrate_saved_tab_def(&rest),
        Some(LibraryTabDef {
            playable_first: true,
            ..def
        })
    );
    let off = new_tab_def(
        NewTabDefOptions {
            sort: Some(LibrarySortId::Release),
            playable_first: Some(false),
            ..Default::default()
        },
        Some("c"),
    );
    assert_eq!(migrate_tab_def(&off), off);
    assert_eq!(migrate_saved_tab_def(&saved(&off, json!({}))), Some(off));
}

// recommended tabs

#[test]
fn recommends_all_games_on_title_a_z_with_playable_first() {
    let all: &RecommendedTab = RECOMMENDED_TABS
        .iter()
        .find(|t| t.key == "all-games")
        .expect("the All Games tab");
    assert_eq!(all.name(), "All");
    assert_eq!(
        all.description(),
        "Every game from every store, A to Z, playable games first."
    );
    assert_eq!(all.sort, LibrarySortId::TitleAsc);
    assert!(all.playable_first);
    assert!(has_recommended_tab(
        &[new_tab_def(NewTabDefOptions::default(), None)],
        all
    ));
    // the same games on another sort or with the button off still count as added
    assert!(has_recommended_tab(
        &[sorted_tab(LibrarySortId::Recent, true)],
        all
    ));
    assert!(has_recommended_tab(
        &[sorted_tab(DEFAULT_TAB_SORT, false)],
        all
    ));
    let migrated =
        migrate_saved_tab_def(&saved(&plain_tab("all"), json!({ "sort": "playable" }))).unwrap();
    assert!(has_recommended_tab(&[migrated], all));
    assert!(!has_recommended_tab(&[], all));
    assert!(!has_recommended_tab(
        &[tab_with(genres(&["RPG"]), "g")],
        all
    ));
}

// moveTab / neighbourAfterRemoval

fn three_tabs() -> Vec<LibraryTabDef> {
    ["a", "b", "c"].into_iter().map(plain_tab).collect()
}

#[test]
fn moves_a_tab_clamped_to_the_ends() {
    let defs = three_tabs();
    assert_eq!(ids(&move_tab(&defs, "a", 1)), ["b", "a", "c"]);
    assert_eq!(ids(&move_tab(&defs, "c", -1)), ["a", "c", "b"]);
    assert_eq!(ids(&move_tab(&defs, "a", -1)), ["a", "b", "c"]);
    assert_eq!(ids(&move_tab(&defs, "x", 1)), ["a", "b", "c"]);
}

#[test]
fn hands_over_to_the_right_else_the_left() {
    let defs = three_tabs();
    assert_eq!(neighbour_after_removal(&defs, "b").as_deref(), Some("c"));
    assert_eq!(neighbour_after_removal(&defs, "c").as_deref(), Some("b"));
    assert_eq!(neighbour_after_removal(&defs[..1], "a"), None);
}

// Recompilations filter

#[test]
fn recompilations_names_the_tab_compares_by_it_and_defaults_to_off() {
    let recomp = |favorites: bool| LibraryTabFilters {
        recomp: true,
        favorites,
        ..Default::default()
    };
    assert_eq!(name_of(recomp(false)), "Recompilations");
    assert!(name_of(recomp(true)).starts_with("Recompilations · "));
    let none = filters_of(LibraryTabFilters::default());
    assert!(!same_tab_filters(&filters_of(recomp(false)), &none));
    assert!(!none.recomp);
}

// developer / publisher filters (a game page button)

fn creators(developers: &[&str], publishers: &[&str]) -> LibraryTabFilters {
    LibraryTabFilters {
        developers: Some(list(developers)),
        publishers: Some(list(publishers)),
        ..Default::default()
    }
}

#[test]
fn are_none_by_default_and_on_tabs_saved_before_them() {
    // absent: left out while empty
    assert!(!has_property(&empty_tab_filters(), "developers"));
    assert!(!has_property(&empty_tab_filters(), "publishers"));
    let old = filters_of(genres(&["RPG"]));
    assert!(!has_property(&old, "developers"));
    assert!(!has_property(&old, "publishers"));
}

#[test]
fn leave_empty_lists_out_of_a_saved_tab_so_an_older_playout_takes_it_names_are_kept() {
    let plain = tab_with(
        LibraryTabFilters {
            tags: list(&["rpg"]),
            ..Default::default()
        },
        "p",
    );
    // Byte-for-byte as before developers / publishers: no such keys at all.
    let json = serde_json::to_string(&savable_tab_def(&plain)).unwrap();
    assert!(!json.contains("developers"));
    assert!(!json.contains("publishers"));
    let emptied = LibraryTabDef {
        filters: LibraryTabFilters {
            developers: Some(vec![]),
            publishers: Some(vec![]),
            ..plain.filters.clone()
        },
        ..plain.clone()
    };
    assert_eq!(
        serde_json::to_string(&savable_tab_def(&emptied)).unwrap(),
        json
    );
    assert_eq!(
        serde_json::to_string(&savable_tabs(std::slice::from_ref(&emptied))).unwrap(),
        serde_json::to_string(&[&plain]).unwrap()
    );
    assert!(!has_property(
        &filters_of(creators(&[], &[""])),
        "developers"
    ));
    assert!(!has_property(
        &filters_of(creators(&[], &[""])),
        "publishers"
    ));
    // A tab saved with an empty list is migrated to none.
    assert!(!has_property(
        &migrate_tab_def(&emptied).filters,
        "developers"
    ));
    // A tab with them keeps them, unchanged.
    let named = tab_with(creators(&["Atlus"], &["Sega"]), "n");
    assert_eq!(savable_tab_def(&named), named);
    let saved = serde_json::to_value(savable_tab_def(&named)).unwrap();
    assert_eq!(saved["filters"]["developers"], json!(["Atlus"]));
    assert_eq!(saved["filters"]["publishers"], json!(["Sega"]));
    let kept = tab_filters_of(&named.filters);
    assert_eq!(kept.developers, Some(list(&["Atlus"])));
    assert_eq!(kept.publishers, Some(list(&["Sega"])));
}

#[test]
fn turn_a_tab_saved_with_one_developer_or_publisher_name_into_lists_of_one() {
    let mut old = serde_json::to_value(empty_tab_filters()).unwrap();
    old["developer"] = json!(" EA Redwood Shores ");
    old["publisher"] = json!("");
    let migrated =
        migrate_saved_tab_def(&saved(&plain_tab("ea"), json!({ "filters": old }))).unwrap();
    assert_eq!(
        migrated.filters.developers,
        Some(list(&["EA Redwood Shores"]))
    );
    assert!(!has_property(&migrated.filters, "publishers"));
    assert!(!has_property(&migrated.filters, "developer"));
    assert!(!has_property(&migrated.filters, "publisher"));
    // The single name comes before the lists.
    let both = json!({ "filters": { "developer": "Atlus", "developers": ["Sega", "atlus"] } });
    assert_eq!(
        migrate_saved_tab_def(&saved(&plain_tab("ea"), both))
            .unwrap()
            .filters
            .developers,
        Some(list(&["Atlus", "Sega"]))
    );
    // A tab of this version is unchanged.
    let now = tab_with(
        LibraryTabFilters {
            developers: Some(list(&["Atlus"])),
            ..Default::default()
        },
        "a",
    );
    assert_eq!(migrate_tab_def(&now), now);
    assert_eq!(migrate_saved_tab_def(&saved(&now, json!({}))), Some(now));
}

#[test]
fn keep_each_name_once_case_insensitive_trimmed_none_empty() {
    assert_eq!(
        filters_of(creators(&["Atlus", " atlus", "", "Sega "], &[])).developers,
        Some(list(&["Atlus", "Sega"]))
    );
}

#[test]
fn keep_at_most_100_names_of_200_utf_16_units() {
    let many: Vec<String> = (0..150).map(|i| format!("Studio {i}")).collect();
    assert_eq!(creator_names(Some(&many)).len(), 100);
    let long = ["é".repeat(250), format!("{}🎮", "a".repeat(199))];
    let names = creator_names(Some(&long));
    assert_eq!(names[0], "é".repeat(200));
    // Half of the pair would be left of the emoji: it goes whole.
    assert_eq!(names[1], "a".repeat(199));
}

#[test]
fn compare_names_case_insensitively_in_any_order_and_a_set_one_differs_from_none() {
    let a = filters_of(creators(&["Atlus", "Sega"], &[]));
    assert!(same_tab_filters(
        &a,
        &filters_of(creators(&["sega ", "atlus"], &[]))
    ));
    assert!(!same_tab_filters(&a, &empty_tab_filters()));
    assert!(!same_tab_filters(
        &a,
        &filters_of(creators(&["Atlus"], &[]))
    ));
    assert!(!same_tab_filters(
        &a,
        &filters_of(creators(&["Atlus", "Sega"], &["Sega"]))
    ));
}

#[test]
fn name_the_tab_after_its_other_filters() {
    assert_eq!(
        name_of(LibraryTabFilters {
            genres: list(&["RPG"]),
            favorites: true,
            ..creators(&["Atlus"], &[])
        }),
        "Role Playing Game (RPG) · Atlus · Favorites"
    );
    assert_eq!(name_of(creators(&["Atlus"], &["Sega"])), "Atlus · Sega");
    assert_eq!(
        name_of(creators(&["Atlus", "P-Studio"], &[])),
        "Atlus + P-Studio"
    );
    assert_eq!(name_of(creators(&[], &["Sega"])), "Sega");
    // A publisher that is also a developer picked is named once.
    assert_eq!(name_of(creators(&["Sega"], &["sega"])), "Sega");
}

// matchesCreators (the Library grid)

fn copy(developers: Option<&[&str]>, publishers: Option<&[&str]>) -> Game {
    let mut game: Game = serde_json::from_value(json!({
        "id": "steam:1",
        "source": "steam",
        "externalId": "1",
        "platformId": "steam",
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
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
    game.metadata.developers = developers.map(list);
    game.metadata.publishers = publishers.map(list);
    game
}

#[test]
fn keeps_every_game_with_no_developer_or_publisher_picked() {
    assert!(matches_creators(&[copy(None, None)], &[], &[]));
}

#[test]
fn keeps_a_game_by_any_of_the_developers_picked_case_insensitive() {
    let devs = list(&["Atlus", "FromSoftware"]);
    let by = |names: &[&str]| matches_creators(&[copy(Some(names), None)], &devs, &[]);
    assert!(!by(&["fromsoftware, inc."]));
    assert!(by(&["FROMSOFTWARE"]));
    assert!(by(&["Atlus"]));
    assert!(!by(&["Sega"]));
    assert!(!matches_creators(&[copy(None, None)], &devs, &[]));
}

#[test]
fn needs_a_developer_and_a_publisher_picked_when_both_lists_have_names_any_copy_counting() {
    let atlus = list(&["Atlus"]);
    let sega = list(&["Sega"]);
    let matches = |copies: &[Game]| matches_creators(copies, &atlus, &sega);
    let right = copy(Some(&["Atlus"]), Some(&["Sega"]));
    let wrong = copy(Some(&["Atlus"]), Some(&["Deep Silver"]));
    let upper = copy(Some(&["Atlus"]), Some(&["SEGA"]));
    assert!(matches(&[right]));
    assert!(!matches(std::slice::from_ref(&wrong)));
    assert!(matches(&[wrong, upper]));
}

// tab choices (game page buttons, Filters > Clear filters)

fn choice_filters() -> LibraryTabFilters {
    filters_of(LibraryTabFilters {
        tags: list(&["rpg", "action"]),
        ..creators(&["Atlus"], &["Sega"])
    })
}

fn developer(name: &str) -> TabChoice {
    TabChoice::Developer {
        name: name.to_string(),
    }
}

fn publisher(name: &str) -> TabChoice {
    TabChoice::Publisher {
        name: name.to_string(),
    }
}

fn genre(id: &str) -> TabChoice {
    TabChoice::Genre { id: id.to_string() }
}

fn developers_patch(names: &[&str]) -> ChoicePatch {
    ChoicePatch {
        developers: Some(list(names)),
        ..Default::default()
    }
}

fn publishers_patch(names: &[&str]) -> ChoicePatch {
    ChoicePatch {
        publishers: Some(list(names)),
        ..Default::default()
    }
}

fn tags_patch(ids: &[&str]) -> ChoicePatch {
    ChoicePatch {
        tags: Some(list(ids)),
        ..Default::default()
    }
}

#[test]
fn adds_a_choice_and_removes_it_when_it_is_on() {
    let filters = choice_filters();
    assert_eq!(
        toggled_choice(&filters, &developer("P-Studio")),
        developers_patch(&["Atlus", "P-Studio"])
    );
    assert_eq!(
        toggled_choice(&filters, &developer("atlus")),
        developers_patch(&[])
    );
    assert_eq!(
        toggled_choice(&filters, &genre("strategy")),
        tags_patch(&["rpg", "action", "strategy"])
    );
    assert_eq!(
        toggled_choice(&filters, &genre("rpg")),
        tags_patch(&["action"])
    );
    assert_eq!(
        toggled_choice(&filters, &publisher("Sega")),
        publishers_patch(&[])
    );
}

#[test]
fn without_choice_only_removes() {
    let filters = choice_filters();
    assert_eq!(
        without_choice(&filters, &developer("Sega")),
        ChoicePatch::default()
    );
    assert_eq!(
        without_choice(&filters, &publisher("SEGA")),
        publishers_patch(&[])
    );
}

#[test]
fn lists_the_developers_publishers_and_genres_to_clear_with_what_each_is() {
    let rows: Vec<(String, String, String)> =
        clearable_choices(&choice_filters(), |id| id.to_uppercase())
            .into_iter()
            .map(|c| (c.label, c.hint, c.key))
            .collect();
    let row =
        |label: &str, hint: &str, key: &str| (label.to_string(), hint.to_string(), key.to_string());
    assert_eq!(
        rows,
        vec![
            row("Atlus", "Developer", "developer:atlus"),
            row("Sega", "Publisher", "publisher:sega"),
            row("RPG", "Genre", "genre:rpg"),
            row("ACTION", "Genre", "genre:action"),
        ]
    );
    assert!(clearable_choices(&empty_tab_filters(), |id| id.to_string()).is_empty());
}

#[test]
fn says_whether_a_choice_is_on() {
    let filters = choice_filters();
    assert!(has_tab_choice(Some(&filters), &developer("ATLUS")));
    assert!(!has_tab_choice(Some(&filters), &publisher("Atlus")));
    assert!(has_tab_choice(Some(&filters), &genre("action")));
    assert!(!has_tab_choice(None, &genre("action")));
}

// Controls filter in tabs

#[test]
fn controls_are_none_by_default_and_on_tabs_saved_before_them_compared_and_named_like_the_others() {
    assert!(empty_tab_filters().controls.is_empty());
    assert!(filters_of(genres(&["RPG"])).controls.is_empty());
    let a = filters_of(controls(&["vr", "keyboard"]));
    assert!(same_tab_filters(
        &a,
        &filters_of(controls(&["keyboard", "vr"]))
    ));
    assert!(!same_tab_filters(&a, &filters_of(controls(&["vr"]))));
    assert_eq!(
        name_of(LibraryTabFilters {
            genres: list(&["RPG"]),
            ..controls(&["vr", "controller"])
        }),
        "Role Playing Game (RPG) · VR + Controller"
    );
}

// Local Multiplayer filter in tabs

#[test]
fn local_multiplayer_is_none_by_default_and_on_older_tabs_compared_and_named_like_the_others() {
    let players = |ids: &[&str]| LibraryTabFilters {
        players: list(ids),
        ..Default::default()
    };
    assert!(empty_tab_filters().players.is_empty());
    assert!(filters_of(genres(&["RPG"])).players.is_empty());
    let a = filters_of(players(&["2", "local-all"]));
    assert!(same_tab_filters(
        &a,
        &filters_of(players(&["local-all", "2"]))
    ));
    assert!(!same_tab_filters(&a, &filters_of(players(&["2"]))));
    assert_eq!(name_of(players(&["5+"])), "5+ Players");
    // A tab saved before 0.9.88 with the old bands gets the bands that replaced them.
    assert_eq!(filters_of(players(&["2-4", "4+"])).players, ["3-4", "5+"]);
}

// Online Multiplayer filter in tabs

#[test]
fn online_multiplayer_is_none_by_default_and_on_older_tabs_compared_and_named_like_the_others() {
    let online = |ids: &[&str]| LibraryTabFilters {
        online: list(ids),
        ..Default::default()
    };
    assert!(empty_tab_filters().online.is_empty());
    assert!(filters_of(genres(&["RPG"])).online.is_empty());
    let a = filters_of(online(&["pvp", "coop"]));
    assert!(same_tab_filters(&a, &filters_of(online(&["coop", "pvp"]))));
    assert!(!same_tab_filters(&a, &filters_of(online(&["pvp"]))));
    assert_eq!(
        name_of(online(&["coop", "pvp"])),
        "All Cooperative + All Competitive"
    );
}

// another PC's tab filters (the Library tabs sync)

#[test]
fn names_a_tab_whose_platform_store_or_tag_only_the_other_pc_knows_by_its_id() {
    let filters = filters_of(LibraryTabFilters {
        platforms: list(&["other-pc-system"]),
        stores: list(&["other-pc-store"]),
        tags: list(&["other-pc-tag"]),
        ..Default::default()
    });
    let none: HashMap<String, Platform> = HashMap::new();
    let label = platform_label_of(&none);
    let name = tab_name(&filters, Some(&*label), None);
    assert!(name.contains("other-pc-system"));
    assert!(name.contains("other-pc-store"));
    assert!(name.contains("other-pc-tag"));
}

// Reviews filter in tabs

fn reviews(ids: &[&str]) -> LibraryTabFilters {
    LibraryTabFilters {
        reviews: Some(list(ids)),
        ..Default::default()
    }
}

#[test]
fn reviews_are_absent_by_default_and_on_tabs_saved_before_them_compared_and_named_like_difficulty()
{
    assert!(!has_property(&empty_tab_filters(), "reviews"));
    assert!(!has_property(&filters_of(genres(&["RPG"])), "reviews"));
    let a = filters_of(reviews(&["r95", "r0"]));
    assert_eq!(a.reviews, Some(list(&["r95", "r0"])));
    assert!(same_tab_filters(&a, &filters_of(reviews(&["r0", "r95"]))));
    assert!(!same_tab_filters(&a, &filters_of(reviews(&["r95"]))));
    assert!(same_tab_filters(
        &empty_tab_filters(),
        &filters_of(reviews(&[]))
    ));
    assert_eq!(name_of(reviews(&["r90", "r85"])), "90-95 + 85-90");
}

#[test]
fn keeps_known_bands_once_drops_unknown_ids_and_leaves_an_empty_list_out_of_a_saved_tab() {
    assert_eq!(
        filters_of(reviews(&["r95", "r95", "nope", "r40"])).reviews,
        Some(list(&["r95", "r40"]))
    );
    assert!(!has_property(&filters_of(reviews(&["nope"])), "reviews"));
    let def = LibraryTabDef {
        id: "t".to_string(),
        filters: reviews(&[]),
        sort: DEFAULT_TAB_SORT,
        sort_reversed: false,
        playable_first: true,
        query: None,
    };
    assert!(!has_property(&savable_tab_def(&def).filters, "reviews"));
    assert!(!has_property(&migrate_tab_def(&def).filters, "reviews"));
    let kept = LibraryTabDef {
        filters: reviews(&["r70"]),
        ..def
    };
    assert_eq!(savable_tab_def(&kept), kept);
    assert_eq!(migrate_tab_def(&kept), kept);
}

// Custom filter in tabs

fn custom(ids: &[&str]) -> LibraryTabFilters {
    LibraryTabFilters {
        custom: Some(list(ids)),
        ..Default::default()
    }
}

#[test]
fn keeps_the_picked_filters_each_once_compares_them_and_leaves_an_empty_list_out() {
    let filters = filters_of(custom(&["cf1", "cf1", "cf2"]));
    assert_eq!(filters.custom, Some(list(&["cf1", "cf2"])));
    assert!(!has_property(&filters_of(custom(&[])), "custom"));
    assert!(same_tab_filters(
        &filters,
        &filters_of(custom(&["cf2", "cf1"]))
    ));
    assert!(!same_tab_filters(&filters, &empty_tab_filters()));
    let def = tab_with(custom(&[]), "x");
    assert!(!has_property(&savable_tab_def(&def).filters, "custom"));
}

#[test]
fn names_a_tab_by_its_filters_names_leaving_out_one_with_no_filter_here() {
    let names = |id: &str| match id {
        "cf1" => Some("Hard".to_string()),
        "cf2" => Some("Cozy".to_string()),
        _ => None,
    };
    let filters = filters_of(custom(&["cf1", "cf2", "elsewhere"]));
    assert_eq!(tab_name(&filters, None, Some(&names)), "Hard + Cozy");
    assert_eq!(
        tab_name(&filters_of(custom(&["elsewhere"])), None, Some(&names)),
        all_games_name()
    );
    let tabs = strip_tabs(
        &[tab_with(filters, "x")],
        &|id| id.to_string(),
        Some(&names),
    );
    assert_eq!(tabs[1].label, "Hard + Cozy");
}

// tabRuns / cappedTabGroups. The original tested these only through the rendered strip (TabStrip.icons.test.tsx);
// here the choices are words, those in capitals drawn as icons.

fn is_icon(part: &&str) -> bool {
    part.chars().all(char::is_uppercase)
}

fn run(parts: &[&'static str], trio: bool) -> TabRun<&'static str> {
    TabRun {
        parts: parts.to_vec(),
        trio,
    }
}

#[test]
fn takes_icons_three_to_a_bubble_drawn_where_the_first_of_them_was() {
    let groups = vec![vec!["A", "x", "B"], vec!["y", "C", "D"], vec!["E"]];
    assert_eq!(
        tab_runs(&groups, Some(&is_icon)),
        vec![
            run(&["A", "B", "C"], true),
            run(&["x"], false),
            run(&["y", "D"], false),
            run(&["E"], false),
        ]
    );
    // Without a test every choice is an icon.
    assert_eq!(
        tab_runs(&[vec!["a", "b", "c", "d"]], None),
        vec![run(&["a", "b", "c"], true), run(&["d"], false)]
    );
}

#[test]
fn stops_at_the_last_icon_allowed_and_counts_the_choices_left() {
    let groups = vec![vec!["x", "A"], vec!["B", "y"], vec!["C"]];
    let capped = capped_tab_groups(&groups, Some(&is_icon), Some(2));
    assert_eq!(capped.groups, vec![vec!["x", "A"], vec!["B"]]);
    assert_eq!(capped.more, 2);
    // MAX_TAB_ICONS by default.
    let seven = vec![vec!["a"; 7]];
    let capped = capped_tab_groups(&seven, None, None);
    assert_eq!((capped.groups[0].len(), capped.more), (6, 1));
}
