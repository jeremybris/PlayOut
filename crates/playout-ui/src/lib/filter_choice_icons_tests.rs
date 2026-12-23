//! The port of filterChoiceIcons.test.tsx.
//!
//! Settings > Library "Icons for tabs": each tab choice's icon is the one its Filters sub-menu shows; a choice without
//! one (developers, publishers, "All …" choices, a genre or system without a picture) keeps its words.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::types::LibraryTabFilters;

use self::page::{page_test, El, Node, Page};
use super::filter_choice_icons::tab_part_icon;
use super::library_tabs::{
    capped_tab_groups, empty_tab_filters, tab_filters_of, tab_name, tab_name_groups, tab_runs,
    CappedTabGroups, TabNameKind, TabNamePart, TabRun, MAX_TAB_ICONS,
};
use super::local_multiplayer::LOCAL_ALL;
use super::platform_filters::ALL_ROM_PLATFORMS;
use super::store_filters::{ALL_STORES, OTHER_PC};
use crate::testing::ui_test;

/// The headless window the components' tests render in.
#[path = "../components/console_icon_tests/page.rs"]
#[allow(dead_code)]
mod page;

fn part(kind: TabNameKind, id: &str) -> TabNamePart {
    TabNamePart {
        kind,
        id: id.to_string(),
        label: id.to_string(),
    }
}

fn parts(kind: TabNameKind, ids: &[&str]) -> Vec<TabNamePart> {
    ids.iter().map(|id| part(kind, id)).collect()
}

/// `renderToStaticMarkup`: the rendered elements as text.
fn html(node: &Node, out: &mut String) {
    match node {
        Node::Text(text) => out.push_str(text),
        Node::El(El {
            tag,
            attrs,
            children,
            ..
        }) => {
            out.push_str(&format!("<{tag}"));
            for (name, value) in attrs {
                out.push_str(&format!(" {name}=\"{value}\""));
            }
            out.push('>');
            for child in children {
                html(child, out);
            }
            out.push_str(&format!("</{tag}>"));
        }
    }
}

fn markup_with(
    part: TabNamePart,
    custom_icon: Option<fn(&str) -> Option<String>>,
) -> Option<String> {
    let has_icon = Rc::new(Cell::new(false));
    let seen = has_icon.clone();
    let page = Page::mount(move || {
        let custom_icon = custom_icon
            .as_ref()
            .map(|icon_of| icon_of as &dyn Fn(&str) -> Option<String>);
        let icon = tab_part_icon(&part, custom_icon);
        seen.set(icon.is_some());
        icon.unwrap_or_else(|| rsx! {})
    });
    let host = page.host();
    has_icon.get().then(|| {
        let mut out = String::new();
        for child in &host.children {
            html(child, &mut out);
        }
        out
    })
}

fn markup(kind: TabNameKind, id: &str) -> Option<String> {
    markup_with(part(kind, id), None)
}

fn ids(groups: &[Vec<TabNamePart>]) -> Vec<Vec<&str>> {
    groups
        .iter()
        .map(|g| g.iter().map(|p| p.id.as_str()).collect())
        .collect()
}

/// How many `<prefix><digit>` there are.
fn count_items(html: &str) -> usize {
    regex::Regex::new(r"tab-trio__item tab-trio__item--\d")
        .expect("a regex")
        .find_iter(html)
        .count()
}

// --- tab_part_icon ---------------------------------------------------------------------------------------------------

#[test]
fn draws_each_filter_kind_with_its_filters_sub_menu_icon() {
    page_test(async {
        for (kind, id, expected) in [
            (TabNameKind::Platform, "snes", "console-icon__img"),
            (TabNameKind::Store, "steam", "console-icon"),
            (TabNameKind::Era, "y-2000-2005", "console-icon__img"),
            // A line-icon genre, tinted by its filter colour.
            (TabNameKind::Genre, "rpg", "genre-icon"),
            (TabNameKind::Size, "gb-5-15", "size-pie"),
            (TabNameKind::Hltb, "h-0-3", "hltb-clock"),
            (TabNameKind::Difficulty, "hard", "console-icon__img"),
            (TabNameKind::Reviews, "r95", "review-star"),
            (TabNameKind::Controls, "touch", "controls-icon"),
            (
                TabNameKind::Controls,
                "lightgun",
                "data-controls=\"lightgun\"",
            ),
            (TabNameKind::Players, "3-4", "players-art"),
            (TabNameKind::Players, "party", "console-icon__generic"),
            (TabNameKind::Players, "lan-party", "console-icon__generic"),
            (TabNameKind::Online, "pvp", "console-icon__generic"),
            (TabNameKind::Hidden, "hidden", "library__tab-flag"),
            (
                TabNameKind::Favorites,
                "favorites",
                "filters-menu__icon--favorite",
            ),
            (TabNameKind::Recomp, "recomp", "filters-menu__icon--recomp"),
        ] {
            let html = markup(kind, id).unwrap_or_else(|| panic!("no icon for {id}"));
            assert!(html.contains(expected), "{id}: {html}");
        }
    });
}

#[test]
fn draws_a_custom_filter_with_its_own_icon_by_its_id() {
    page_test(async {
        let icons: fn(&str) -> Option<String> = |id| (id == "cf1").then(|| "skull".to_string());
        assert!(markup_with(part(TabNameKind::Custom, "cf1"), Some(icons))
            .is_some_and(|html| html.contains("console-icon__generic")));
        assert_eq!(
            markup_with(part(TabNameKind::Custom, "cf-unknown"), Some(icons)),
            None
        );
    });
}

#[test]
fn draws_all_stores_and_all_platforms_as_three_icons_in_one_bubble() {
    page_test(async {
        let stores = markup(TabNameKind::Store, ALL_STORES).expect("a bubble");
        assert!(stores.contains("tab-trio tab-trio--store"));
        assert_eq!(count_items(&stores), 3);
        let order = regex::Regex::new(r"(?s)Steam.*GOG.*Epic").expect("a regex");
        assert!(order.is_match(&stores), "{stores}");
        let platforms = markup(TabNameKind::Platform, ALL_ROM_PLATFORMS).expect("a bubble");
        assert!(platforms.contains("tab-trio tab-trio--platform"));
        assert_eq!(count_items(&platforms), 3);
    });
}

#[test]
fn keeps_the_words_of_choices_without_an_icon() {
    page_test(async {
        for (kind, id) in [
            (TabNameKind::Developer, "FromSoftware"),
            (TabNameKind::Publisher, "Capcom"),
            (TabNameKind::GenreName, "Action"),
            // A system without a console picture: the sub-menu's generic controller would not say which one it is.
            (TabNameKind::Platform, "no-such-system"),
            (TabNameKind::Genre, "no-such-genre"),
            (TabNameKind::Players, LOCAL_ALL),
            (TabNameKind::Online, "no-such-choice"),
            (TabNameKind::Size, "no-such-band"),
        ] {
            assert_eq!(markup(kind, id), None, "{id}");
        }
    });
}

// --- tab_name_groups -------------------------------------------------------------------------------------------------

#[test]
fn lists_the_choices_per_filter_in_the_order_tab_name_names_them() {
    ui_test(async {
        let strings =
            |names: &[&str]| -> Vec<String> { names.iter().map(|name| name.to_string()).collect() };
        let filters = tab_filters_of(&LibraryTabFilters {
            stores: strings(&["epic", "gog"]),
            tags: strings(&["rpg"]),
            developers: Some(strings(&["FromSoftware"])),
            favorites: true,
            ..Default::default()
        });
        let groups = tab_name_groups(&filters, None, None);
        let shown: Vec<Vec<String>> = groups
            .iter()
            .map(|g| {
                g.iter()
                    .map(|p| format!("{}:{}", p.kind.as_str(), p.id))
                    .collect()
            })
            .collect();
        assert_eq!(
            shown,
            [
                vec!["store:epic", "store:gog"],
                vec!["genre:rpg"],
                vec!["developer:FromSoftware"],
                vec!["favorites:favorites"]
            ]
        );
        let joined: Vec<String> = groups
            .iter()
            .map(|g| {
                let labels: Vec<&str> = g.iter().map(|p| p.label.as_str()).collect();
                labels.join(" + ")
            })
            .collect();
        assert_eq!(joined.join(" · "), tab_name(&filters, None, None));
    });
}

#[test]
fn is_empty_for_all_games() {
    ui_test(async {
        assert_eq!(tab_name_groups(&empty_tab_filters(), None, None).len(), 0);
    });
}

// --- capped_tab_groups -----------------------------------------------------------------------------------------------

#[test]
fn keeps_the_first_max_tab_icons_choices_and_counts_the_rest() {
    assert_eq!(MAX_TAB_ICONS, 6);
    let groups = [
        parts(TabNameKind::Store, &["a", "b", "c"]),
        parts(TabNameKind::Genre, &["d", "e", "f", "g"]),
        parts(TabNameKind::Favorites, &["favorites"]),
    ];
    let capped = capped_tab_groups(&groups, None, None);
    assert_eq!(
        ids(&capped.groups),
        [vec!["a", "b", "c"], vec!["d", "e", "f"]]
    );
    assert_eq!(capped.more, 2);
}

fn assert_all_kept(capped: CappedTabGroups<TabNamePart>, groups: &[Vec<TabNamePart>]) {
    assert!(capped.groups == groups, "{:?}", ids(&capped.groups));
    assert_eq!(capped.more, 0);
}

#[test]
fn keeps_everything_under_the_cap() {
    let groups = [
        parts(TabNameKind::Store, &["a"]),
        parts(TabNameKind::Genre, &["b"]),
    ];
    assert_all_kept(capped_tab_groups(&groups, None, None), &groups);
}

fn is_icon(part: &TabNamePart) -> bool {
    part.kind != TabNameKind::Developer
}

#[test]
fn counts_only_choices_drawn_as_icons_toward_the_cap() {
    // Six developers: all words, none hidden behind a "+N".
    let devs = [parts(
        TabNameKind::Developer,
        &["a", "b", "c", "d", "e", "f"],
    )];
    assert_all_kept(capped_tab_groups(&devs, Some(&is_icon), None), &devs);
    // Words before the sixth icon stay; what follows it is counted.
    let mixed = [
        parts(TabNameKind::Developer, &["x", "y"]),
        parts(TabNameKind::Genre, &["a", "b", "c", "d", "e", "f", "g"]),
        parts(TabNameKind::Developer, &["z"]),
    ];
    let capped = capped_tab_groups(&mixed, Some(&is_icon), None);
    assert_eq!(
        ids(&capped.groups),
        [vec!["x", "y"], vec!["a", "b", "c", "d", "e", "f"]]
    );
    assert_eq!(capped.more, 2);
}

// --- store_choice_icon -----------------------------------------------------------------------------------------------

#[test]
fn draws_a_known_store_and_other_words_for_an_id_that_is_no_longer_a_store() {
    page_test(async {
        for id in ["epic", OTHER_PC] {
            assert!(
                markup(TabNameKind::Store, id).is_some_and(|html| html.contains("badge")),
                "{id}"
            );
        }
        assert_eq!(markup(TabNameKind::Store, "removed-store"), None);
    });
}

// --- tab_runs --------------------------------------------------------------------------------------------------------

fn show(runs: Vec<TabRun<TabNamePart>>) -> Vec<String> {
    runs.iter()
        .map(|run| {
            let ids: Vec<&str> = run.parts.iter().map(|p| p.id.as_str()).collect();
            let ids = ids.join(" ");
            if run.trio {
                format!("[{ids}]")
            } else {
                ids
            }
        })
        .collect()
}

#[test]
fn keeps_the_filters_as_they_are_with_fewer_than_three_icons() {
    let groups = [
        parts(TabNameKind::Store, &["a"]),
        vec![
            part(TabNameKind::Developer, "x"),
            part(TabNameKind::Genre, "b"),
        ],
    ];
    assert_eq!(show(tab_runs(&groups, Some(&is_icon))), ["a", "x b"]);
}

#[test]
fn puts_the_first_three_icons_in_one_bubble_across_filters_the_rest_after_it() {
    let groups = [
        parts(TabNameKind::Store, &["a", "b"]),
        parts(TabNameKind::Genre, &["c", "d"]),
        parts(TabNameKind::Favorites, &["favorites"]),
    ];
    assert_eq!(
        show(tab_runs(&groups, Some(&is_icon))),
        ["[a b c]", "d", "favorites"]
    );
}

#[test]
fn makes_two_bubbles_of_six_icons_the_second_with_the_last_three() {
    let groups = [
        parts(TabNameKind::Store, &["a", "b"]),
        parts(TabNameKind::Genre, &["c", "d", "e"]),
        parts(TabNameKind::Favorites, &["f"]),
    ];
    assert_eq!(
        show(tab_runs(&groups, Some(&is_icon))),
        ["[a b c]", "[d e f]"]
    );
}

#[test]
fn draws_a_bubble_where_its_first_icon_was_words_before_it_staying_before_it() {
    let groups = [
        parts(TabNameKind::Developer, &["w"]),
        vec![
            part(TabNameKind::Developer, "v"),
            part(TabNameKind::Genre, "a"),
            part(TabNameKind::Developer, "x"),
            part(TabNameKind::Genre, "b"),
        ],
        parts(TabNameKind::Genre, &["c", "d"]),
    ];
    assert_eq!(
        show(tab_runs(&groups, Some(&is_icon))),
        ["w", "v", "[a b c]", "x", "d"]
    );
}
