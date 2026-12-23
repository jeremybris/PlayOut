//! The port of FiltersPill.test.tsx.
//!
//! Filters > Clear filters' sub-menu (more than one choice on): its rows remove one choice each, focus moving to the
//! next row (Clear filters, else the first row, once the last goes), and All turns every filter off. Then each filter's
//! own sub-menu.

mod page;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use dioxus::prelude::*;
use playout_shared::defaults::default_settings;
use playout_shared::types::CustomFilter;
use regex::Regex;

use self::page::{page_test, El, Node, Page};
use super::filters_pill::{menu_position, sub_menu_style, FiltersPill};
use super::keys::CATEGORY_KEY;
use crate::api::mock::{create_mock_api, MockOptions};
use crate::api_ctx::provide_api;
use crate::dom::DomRect;
use crate::input::focus::{does_focusable_exist, get_current_focus_key, init_focus};
use crate::lib::local_multiplayer::PLAYER_BANDS;
use crate::lib::platform_filters::PlatformFilter;
use crate::lib::platforms::base_collator;
use crate::lib::store_filters::{StoreFilter, STORE_FILTERS};
use crate::state::settings::SETTINGS_STORE;
use crate::state::ui::{CustomFilterFocus, Modal, UI_STORE};
use crate::store::Shared;
use crate::window_local::WindowLocal;

#[derive(Debug, Clone, Default, PartialEq)]
struct Start {
    developers: Vec<String>,
    publishers: Vec<String>,
    favorites: bool,
    difficulty: Vec<String>,
    reviews: Vec<String>,
    controls: Vec<String>,
    controls_options: Vec<String>,
    platforms: Vec<String>,
    platform_options: Vec<PlatformFilter>,
    stores: Vec<String>,
    store_options: Vec<StoreFilter>,
    custom: Vec<String>,
    custom_counts: Option<HashMap<String, usize>>,
}

fn list(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

type Calls = WindowLocal<RefCell<Vec<Vec<String>>>>;
/// What each handler was called with, in this window (the original's `vi.fn()`s).
static ON_PLATFORMS: Calls = WindowLocal::new(|| RefCell::new(Vec::new()));
static ON_STORES: Calls = WindowLocal::new(|| RefCell::new(Vec::new()));
static ON_CUSTOM: Calls = WindowLocal::new(|| RefCell::new(Vec::new()));
static ON_CLEAR_FILTERS: WindowLocal<Cell<usize>> = WindowLocal::new(|| Cell::new(0));

/// The pill with its filters kept in state, as the Library keeps them in the tab.
#[component]
fn Harness(start: Start) -> Element {
    let mut developers = use_signal(|| start.developers.clone());
    let mut publishers = use_signal(|| start.publishers.clone());
    let mut tags = use_signal(Vec::<String>::new);
    let mut favorites = use_signal(|| start.favorites);
    let mut difficulty = use_signal(|| start.difficulty.clone());
    let mut reviews = use_signal(|| start.reviews.clone());
    let mut controls = use_signal(|| start.controls.clone());
    let mut platforms = use_signal(|| start.platforms.clone());
    let mut stores = use_signal(|| start.stores.clone());
    let mut custom = use_signal(|| start.custom.clone());
    let none = |_: Vec<String>| {};
    let empty = Vec::<String>::new;
    rsx! {
        FiltersPill {
            platforms: platforms(),
            platform_options: start.platform_options.clone(),
            on_platforms: move |next: Vec<String>| {
                ON_PLATFORMS.with_mut(|calls| calls.push(next.clone()));
                platforms.set(next);
            },
            eras: empty(),
            era_options: Vec::new(),
            controls_options: start.controls_options.clone(),
            on_eras: none,
            tags: tags(),
            tag_options: Vec::new(),
            on_tags: move |next: Vec<String>| tags.set(next),
            stores: stores(),
            store_options: start.store_options.clone(),
            on_stores: move |next: Vec<String>| {
                ON_STORES.with_mut(|calls| calls.push(next.clone()));
                stores.set(next);
            },
            sizes: empty(),
            on_sizes: none,
            hltb: empty(),
            on_hltb: none,
            difficulty: difficulty(),
            on_difficulty: move |next: Vec<String>| difficulty.set(next),
            reviews: reviews(),
            on_reviews: move |next: Vec<String>| reviews.set(next),
            controls: controls(),
            on_controls: move |next: Vec<String>| controls.set(next),
            players: empty(),
            on_players: none,
            online: empty(),
            on_online: none,
            hidden: false,
            on_hidden: |_: bool| {},
            hidden_count: 0,
            favorites: favorites(),
            on_favorites: move |next: bool| favorites.set(next),
            favorite_count: 0,
            recomp: false,
            on_recomp: |_: bool| {},
            recomp_count: 0,
            developers: developers(),
            on_developers: move |next: Vec<String>| developers.set(next),
            publishers: publishers(),
            on_publishers: move |next: Vec<String>| publishers.set(next),
            custom: custom(),
            on_custom: move |next: Vec<String>| {
                ON_CUSTOM.with_mut(|calls| calls.push(next.clone()));
                custom.set(next);
            },
            custom_counts: start.custom_counts.clone(),
            on_clear_filters: move |_: ()| {
                ON_CLEAR_FILTERS.set(ON_CLEAR_FILTERS.get() + 1);
                developers.set(Vec::new());
                publishers.set(Vec::new());
                tags.set(Vec::new());
                favorites.set(false);
                difficulty.set(Vec::new());
                reviews.set(Vec::new());
                custom.set(Vec::new());
            },
        }
    }
}

/// `root.render(<Harness start={start} />)` in a window of its own, whose settings hold `custom_filters`.
async fn render_with(start: Start, custom_filters: Vec<CustomFilter>) -> Page {
    let mut page = Page::new(move || rsx! { Harness { start: start.clone() } });
    page.run(|| {
        provide_api(create_mock_api(MockOptions {
            search: Some(String::new()),
        }));
        init_focus();
        let mut settings = default_settings();
        settings.library.custom_filters = custom_filters;
        SETTINGS_STORE.set_state(|s| s.settings = Some(Shared::new(settings)));
    });
    page.render();
    page.settle().await;
    page
}

async fn render(start: Start) -> Page {
    render_with(start, Vec::new()).await
}

/// `querySelector('[role=".."][aria-label=".."]')`.
fn labelled(page: &Page, role: &str, label: &str) -> Option<El> {
    page.host()
        .first(|el| el.attr("role") == Some(role) && el.attr("aria-label") == Some(label))
}

fn pill(page: &Page) -> El {
    labelled(page, "group", "Filters").expect("the pill")
}

fn filters_menu(page: &Page) -> Option<El> {
    labelled(page, "menu", "Filters")
}

fn sub_menu(page: &Page) -> Option<El> {
    labelled(page, "menu", "Clear filters")
}

/// A filter's own sub-menu.
fn list_menu(page: &Page, label: &str) -> Option<El> {
    labelled(page, "listbox", label)
}

fn rows_of(menu: Option<El>) -> Vec<El> {
    menu.map(|menu| menu.all(&|el| el.attr("role") == Some("menuitem")))
        .unwrap_or_default()
}

fn texts_of(menu: Option<El>) -> Vec<String> {
    rows_of(menu).iter().map(El::text).collect()
}

fn row(menu: Option<El>, label: &str) -> Option<El> {
    rows_of(menu)
        .into_iter()
        .find(|r| r.text().starts_with(label))
}

fn row_text(menu: Option<El>, label: &str) -> String {
    row(menu, label).expect("the row").text()
}

/// `parent > child`: the first element child of an element that `parent` takes, which `child` takes.
fn direct_child(el: &El, parent: impl Fn(&El) -> bool, child: impl Fn(&El) -> bool) -> Option<El> {
    el.all(&parent).into_iter().find_map(|found| {
        found.children.into_iter().find_map(|node| match node {
            Node::El(el) if child(&el) => Some(el),
            _ => None,
        })
    })
}

/// `span.console-icon > svg`'s class.
fn line_icon_class(row: &El) -> Option<String> {
    direct_child(
        row,
        |el| el.tag == "span" && el.has_class("console-icon"),
        |el| el.tag == "svg",
    )
    .and_then(|svg| svg.attr("class").map(str::to_string))
}

fn svg_with(el: &El, class: &str) -> Option<El> {
    el.first(|el| el.tag == "svg" && el.has_class(class))
}

fn focused(page: &Page) -> String {
    page.run(get_current_focus_key).unwrap_or_default()
}

fn clears(page: &Page) -> usize {
    page.run(|| ON_CLEAR_FILTERS.get())
}

fn calls(page: &Page, spy: &'static Calls) -> Vec<Vec<String>> {
    page.run(|| spy.cloned())
}

async fn open_menu(page: &mut Page) {
    page.click(Some(pill(page))).await;
    assert!(filters_menu(page).is_some());
}

/// A row of the Filters menu.
async fn click_row(page: &mut Page, label: &str) {
    page.click(row(filters_menu(page), label)).await;
}

/// A row of a filter's own sub-menu.
async fn pick(page: &mut Page, menu: &str, label: &str) {
    page.click(row(list_menu(page, menu), label)).await;
}

/// Open the Filters menu, then Clear filters' sub-menu.
async fn open_clear_sub_menu(start: Start) -> Page {
    let mut page = render(start).await;
    open_menu(&mut page).await;
    click_row(&mut page, "Clear filters").await;
    assert!(sub_menu(&page).is_some());
    page
}

fn menu_key(row: &str) -> String {
    format!("{CATEGORY_KEY}:menu:{row}")
}

// --- Filters menu with developers and publishers ----------------------------------------------------------------------

#[test]
fn counts_them_in_the_pill_and_shows_clear_filters_but_they_never_fill_the_menu() {
    page_test(async {
        let mut page = render(Start {
            developers: list(&["Atlus", "Sega", "Capcom"]),
            publishers: list(&["Sega"]),
            ..Default::default()
        })
        .await;
        assert!(pill(&page).text().contains("Filters (4)"));
        open_menu(&mut page).await;
        assert!(row(filters_menu(&page), "Clear filters").is_some());
        assert!(!filters_menu(&page)
            .expect("the menu")
            .text()
            .contains("filters at once"));
        let favorites = row(filters_menu(&page), "Favorites").expect("the row");
        assert_eq!(favorites.attr("aria-disabled"), None);
    });
}

// --- Filters > Clear filters sub-menu ---------------------------------------------------------------------------------

fn three_creators() -> Start {
    Start {
        developers: list(&["Atlus", "Sega"]),
        publishers: list(&["Sega"]),
        ..Default::default()
    }
}

#[test]
fn lists_all_then_each_developer_publisher_and_genre() {
    page_test(async {
        let page = open_clear_sub_menu(three_creators()).await;
        assert_eq!(
            texts_of(sub_menu(&page)),
            ["All", "AtlusDeveloper", "SegaDeveloper", "SegaPublisher"]
        );
    });
}

#[test]
fn removes_a_middle_row_focus_on_the_next_row() {
    page_test(async {
        let mut page = open_clear_sub_menu(three_creators()).await;
        // Sega, developer.
        let sega = rows_of(sub_menu(&page)).into_iter().nth(2);
        page.click(sega).await;
        assert_eq!(
            texts_of(sub_menu(&page)),
            ["All", "AtlusDeveloper", "SegaPublisher"]
        );
        assert_eq!(
            focused(&page),
            format!("{CATEGORY_KEY}:clear-filters:publisher:sega")
        );
        assert_eq!(clears(&page), 0);
    });
}

#[test]
fn removes_the_last_row_the_sub_menu_closes_focus_on_clear_filters_while_a_filter_is_left() {
    page_test(async {
        let mut page = open_clear_sub_menu(Start {
            developers: list(&["Atlus"]),
            favorites: true,
            ..Default::default()
        })
        .await;
        page.click(row(sub_menu(&page), "Atlus")).await;
        assert!(sub_menu(&page).is_none());
        // Favorites is still on: Clear filters stays, now a plain row.
        assert!(row(filters_menu(&page), "Clear filters").is_some());
        assert_eq!(focused(&page), menu_key("clear"));
    });
}

#[test]
fn with_one_filter_on_clear_filters_is_a_plain_row_no_arrow_that_clears_it_at_once() {
    page_test(async {
        let mut page = render(Start {
            difficulty: list(&["hard"]),
            ..Default::default()
        })
        .await;
        open_menu(&mut page).await;
        let clear = row(filters_menu(&page), "Clear filters").expect("the row");
        assert!(clear.class("filters-menu__clear-icons").is_none());
        page.click(Some(clear)).await;
        assert_eq!(clears(&page), 1);
        assert!(sub_menu(&page).is_none());
    });
}

#[test]
fn with_more_than_one_filter_on_lists_every_one_of_them_under_all_whatever_its_filter_arrow_on_the_left(
) {
    page_test(async {
        let page = open_clear_sub_menu(Start {
            difficulty: list(&["hard"]),
            reviews: list(&["r95"]),
            controls: list(&["vr"]),
            developers: list(&["Atlus"]),
            favorites: true,
            ..Default::default()
        })
        .await;
        let clear = row(filters_menu(&page), "Clear filters").expect("the row");
        // The arrow first, then the X, then the name.
        let first = direct_child(
            &clear,
            |el| el.has_class("filters-menu__clear-icons"),
            |_| true,
        )
        .expect("the arrow");
        assert!(first.has_class("filters-menu__arrow"));
        let labels = texts_of(sub_menu(&page));
        assert_eq!(labels[0], "All");
        for label in [
            "HardDifficulty",
            "95-100Reviews",
            "VRControls",
            "AtlusDeveloper",
            "FavoritesFilters",
        ] {
            assert!(labels.iter().any(|l| l == label), "{label}: {labels:?}");
        }
        assert_eq!(labels.len(), 6);
    });
}

#[test]
fn removing_one_of_two_leaves_a_plain_clear_filters_focus_on_it() {
    page_test(async {
        let mut page = open_clear_sub_menu(Start {
            difficulty: list(&["hard"]),
            reviews: list(&["r95"]),
            ..Default::default()
        })
        .await;
        page.click(row(sub_menu(&page), "Hard")).await;
        assert!(sub_menu(&page).is_none());
        assert!(row(filters_menu(&page), "Clear filters").is_some());
        assert_eq!(focused(&page), menu_key("clear"));
    });
}

#[test]
fn all_turns_every_filter_off_once_and_closes_the_sub_menu() {
    page_test(async {
        let mut page = open_clear_sub_menu(Start {
            developers: list(&["Atlus"]),
            publishers: list(&["Sega"]),
            favorites: true,
            ..Default::default()
        })
        .await;
        page.click(row(sub_menu(&page), "All")).await;
        assert_eq!(clears(&page), 1);
        assert!(sub_menu(&page).is_none());
        assert!(row(filters_menu(&page), "Clear filters").is_none());
        assert_eq!(focused(&page), menu_key("controls"));
    });
}

// --- Filters > Favorites ----------------------------------------------------------------------------------------------

/// PORT-NOTE: an icon's `fill` is the style property here, not the SVG attribute (see icons.rs).
#[test]
fn has_a_heart_where_the_other_rows_have_their_arrow_filled_while_it_is_on() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        let heart_fill = |page: &Page| {
            let row = row(filters_menu(page), "Favorites").expect("the row");
            let heart = svg_with(&row, "lucide-heart").expect("the heart");
            heart.attr("style:fill").map(str::to_string)
        };
        assert_eq!(heart_fill(&page).as_deref(), Some("none"));
        let hidden = row(filters_menu(&page), "Hidden").expect("the row");
        assert!(svg_with(&hidden, "lucide-heart").is_none());
        assert!(svg_with(&hidden, "lucide-eye-closed").is_some());
        click_row(&mut page, "Favorites").await;
        assert_eq!(heart_fill(&page).as_deref(), Some("currentColor"));
    });
}

// --- Filters > Difficulty ---------------------------------------------------------------------------------------------

#[test]
fn difficulty_sits_in_the_alphabetical_list_of_rows_after_controls_and_before_genre() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        let labels = texts_of(filters_menu(&page));
        let difficulty = labels.iter().position(|l| l == "Difficulty").expect("it");
        assert_eq!(labels[difficulty - 1], "Controls");
        assert_eq!(labels[difficulty + 1], "Genre");
    });
}

#[test]
fn opens_a_sub_menu_all_difficulties_then_the_five_levels_each_with_its_picture() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        click_row(&mut page, "Difficulty").await;
        let rows = rows_of(list_menu(&page, "Difficulty"));
        // N/A (Tools), the label of a game Steam tags Utilities, is not a level to filter by.
        assert_eq!(
            rows.iter().map(El::text).collect::<Vec<_>>(),
            [
                "All Difficulties",
                "Story",
                "Easy",
                "Medium",
                "Hard",
                "Impossible"
            ]
        );
        assert!(rows[0].class("console-icon__img").is_none());
        let mut sources: Vec<String> = rows[1..]
            .iter()
            .map(|row| {
                let img = direct_child(
                    row,
                    |el| el.tag == "span" && el.has_class("console-icon"),
                    |el| el.tag == "img" && el.has_class("console-icon__img"),
                );
                img.and_then(|img| img.attr("src").map(str::to_string))
                    .expect("the level's picture")
            })
            .collect();
        sources.sort();
        sources.dedup();
        assert_eq!(sources.len(), 5);
    });
}

#[test]
fn picks_a_level_the_row_shows_it_and_the_pill_counts_it() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        click_row(&mut page, "Difficulty").await;
        pick(&mut page, "Difficulty", "Hard").await;
        assert!(pill(&page).text().contains("Filters (1)"));
        assert_eq!(
            row_text(filters_menu(&page), "Difficulty"),
            "DifficultyHard"
        );
        pick(&mut page, "Difficulty", "Story").await;
        assert_eq!(
            row_text(filters_menu(&page), "Difficulty"),
            "DifficultyHard +1"
        );
        // All Difficulties clears the list.
        pick(&mut page, "Difficulty", "All Difficulties").await;
        assert!(!pill(&page).text().contains('('));
    });
}

#[test]
fn counts_toward_the_filters_at_once_and_clear_filters_turns_it_off() {
    page_test(async {
        let mut page = render(Start {
            difficulty: list(&["story", "easy", "medium", "hard", "impossible"]),
            favorites: true,
            ..Default::default()
        })
        .await;
        assert!(pill(&page).text().contains("Filters (6)"));
        open_menu(&mut page).await;
        assert!(filters_menu(&page)
            .expect("the menu")
            .text()
            .contains("filters at once"));
        click_row(&mut page, "Clear filters").await;
        page.click(row(sub_menu(&page), "All")).await;
        assert_eq!(clears(&page), 1);
        assert!(!pill(&page).text().contains('('));
    });
}

// --- Filters > Reviews ------------------------------------------------------------------------------------------------

#[test]
fn reviews_sits_in_the_alphabetical_list_of_rows_after_release_and_before_size() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        let labels = texts_of(filters_menu(&page));
        let reviews = labels.iter().position(|l| l == "Reviews").expect("it");
        assert!(reviews > 0);
        assert!(labels[reviews + 1].starts_with("Size"));
    });
}

#[test]
fn opens_a_sub_menu_all_reviews_then_the_nine_bands_best_first_each_with_a_star() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        click_row(&mut page, "Reviews").await;
        let rows = rows_of(list_menu(&page, "Reviews"));
        assert_eq!(
            rows.iter().map(El::text).collect::<Vec<_>>(),
            [
                "All Reviews",
                "95-100",
                "90-95",
                "85-90",
                "80-85",
                "75-80",
                "70-75",
                "60-70",
                "40-60",
                "0-40"
            ]
        );
        assert!(svg_with(&rows[0], "review-star").is_none());
        let stars: Vec<El> = rows[1..]
            .iter()
            .map(|row| {
                direct_child(
                    row,
                    |el| {
                        el.tag == "span"
                            && el.has_class("console-icon")
                            && el.attr("aria-hidden") == Some("true")
                    },
                    |el| el.tag == "svg" && el.has_class("review-star"),
                )
                .expect("the band's star")
            })
            .collect();
        // Full for 95-100, one ninth less for each band below, a sliver for 0-40.
        for (star, k) in stars.iter().zip((1..=9).rev()) {
            let fill = format!("{:.3}", f64::from(k) / 9.0);
            assert_eq!(star.attr("data-fill"), Some(fill.as_str()));
        }
        // Each star's fill has a clip of its own.
        let mut clip_ids: Vec<String> = stars
            .iter()
            .map(|star| {
                let clip = star.first(|el| el.tag == "clipPath").expect("a clip path");
                let id = clip.attr("id").expect("its id").to_string();
                let clipped = star
                    .first(|el| el.tag == "path" && el.attr("clip-path").is_some())
                    .expect("the clipped path");
                assert_eq!(
                    clipped.attr("clip-path"),
                    Some(format!("url(#{id})").as_str())
                );
                id
            })
            .collect();
        clip_ids.sort();
        clip_ids.dedup();
        assert_eq!(clip_ids.len(), 9);
        // The icon sits before the band's text.
        let elements = rows[1].all(&|_| true);
        let icon = elements
            .iter()
            .position(|el| el.tag == "svg" && el.has_class("review-star"))
            .expect("the star");
        let text = elements
            .iter()
            .position(|el| {
                el.text() == "95-100" && !el.children.iter().any(|c| matches!(c, Node::El(_)))
            })
            .expect("the text");
        assert!(icon < text);
    });
}

#[test]
fn picks_bands_the_row_shows_them_and_the_pill_counts_them_all_reviews_clears_them() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        click_row(&mut page, "Reviews").await;
        pick(&mut page, "Reviews", "90-95").await;
        assert!(pill(&page).text().contains("Filters (1)"));
        assert_eq!(row_text(filters_menu(&page), "Reviews"), "Reviews90-95");
        pick(&mut page, "Reviews", "0-40").await;
        assert_eq!(row_text(filters_menu(&page), "Reviews"), "Reviews90-95 +1");
        pick(&mut page, "Reviews", "All Reviews").await;
        assert!(!pill(&page).text().contains('('));
    });
}

#[test]
fn clear_filters_turns_reviews_off() {
    page_test(async {
        let mut page = render(Start {
            reviews: list(&["r95", "r40"]),
            ..Default::default()
        })
        .await;
        assert!(pill(&page).text().contains("Filters (2)"));
        open_menu(&mut page).await;
        click_row(&mut page, "Clear filters").await;
        page.click(row(sub_menu(&page), "All")).await;
        assert_eq!(clears(&page), 1);
        assert!(!pill(&page).text().contains('('));
    });
}

// --- Filters > Recompilations -----------------------------------------------------------------------------------------

#[test]
fn has_the_recompilation_up_arrow_where_the_other_rows_have_their_arrow_filled_while_it_is_on() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        let row = row(filters_menu(&page), "Recompilations").expect("the row");
        let arrow = svg_with(&row, "lucide-arrow-big-up").expect("the arrow");
        assert_eq!(arrow.attr("style:fill"), Some("none"));
    });
}

// --- Filters > Local Multiplayer --------------------------------------------------------------------------------------

/// PORT-NOTE: the original looked for the player counts by names two of which are not in the list any more (and passed
/// without them); every count that is in the list is checked here.
#[test]
fn gives_each_choice_but_all_local_multiplayer_an_icon_the_player_counts_keep_their_picture_beside_their_words(
) {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        click_row(&mut page, "Multiplayer - Local").await;
        let rows = rows_of(list_menu(&page, "Multiplayer - Local"));
        let icon = |label: &str| {
            rows.iter()
                .find(|r| r.text() == label)
                .and_then(line_icon_class)
                .unwrap_or_default()
        };
        assert!(rows[0]
            .first(|el| el.tag == "span" && el.has_class("console-icon"))
            .is_none());
        assert!(icon("Party Games").contains("lucide-party-popper"));
        assert!(icon("S.O. Games").contains("lucide-heart-handshake"));
        assert!(icon("L.A.N. Party").contains("lucide-network"));
        for band in PLAYER_BANDS {
            let label = page.run(|| band.label());
            let art = rows
                .iter()
                .find(|r| r.text().ends_with(&label))
                .and_then(|r| r.class("console-icon"))
                .and_then(|icon| icon.class("players-art"));
            assert!(art.is_some(), "{label}");
        }
    });
}

// --- Filters > Online Multiplayer -------------------------------------------------------------------------------------

#[test]
fn gives_each_choice_but_all_online_multiplayer_an_icon() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        click_row(&mut page, "Multiplayer - Online").await;
        let rows = rows_of(list_menu(&page, "Multiplayer - Online"));
        assert_eq!(rows[0].text(), "All Online Multiplayer");
        assert!(rows[0].class("console-icon").is_none());
        for (label, class) in [
            ("All Competitive", "lucide-swords"),
            ("All Cooperative", "lucide-handshake"),
            ("eSports", "lucide-trophy"),
            ("Massively Multiplayer", "lucide-globe"),
            ("PvP", "lucide-sword"),
            ("Team Based", "lucide-users"),
        ] {
            let icon = rows
                .iter()
                .find(|r| r.text() == label)
                .and_then(line_icon_class)
                .unwrap_or_default();
            assert!(icon.contains(class), "{label}: {icon}");
        }
    });
}

// --- Filters > Controls -----------------------------------------------------------------------------------------------

/// Open Filters > Controls: each row's words (the VR picture has the letters VR in it).
async fn open_controls(options: &[&str], picked: &[&str]) -> (Page, Vec<String>) {
    let mut page = render(Start {
        controls_options: list(options),
        controls: list(picked),
        ..Default::default()
    })
    .await;
    open_menu(&mut page).await;
    click_row(&mut page, "Controls").await;
    let labels = rows_of(list_menu(&page, "Controls"))
        .iter()
        .map(|r| {
            let picture = r
                .first(|el| el.tag == "svg")
                .map(|svg| svg.text())
                .unwrap_or_default();
            r.text().chars().skip(picture.chars().count()).collect()
        })
        .collect();
    (page, labels)
}

#[test]
fn offers_only_the_choices_with_games_after_all_controls() {
    page_test(async {
        let (_page, labels) = open_controls(&["controller", "keyboard"], &[]).await;
        assert_eq!(labels, ["All Controls", "Controller", "Mouse and Keyboard"]);
    });
}

#[test]
fn shows_only_all_controls_when_no_choice_has_games() {
    page_test(async {
        let (_page, labels) = open_controls(&[], &[]).await;
        assert_eq!(labels, ["All Controls"]);
    });
}

#[test]
fn keeps_a_picked_choice_without_games_so_it_can_be_un_picked() {
    page_test(async {
        let (_page, labels) = open_controls(&["controller"], &["vr"]).await;
        assert_eq!(labels, ["All Controls", "VR", "Controller"]);
    });
}

#[test]
fn shows_touch_with_its_picture_once_a_game_has_touch_support() {
    page_test(async {
        let (page, labels) = open_controls(&["vr", "controller", "keyboard", "touch"], &[]).await;
        assert_eq!(
            labels,
            [
                "All Controls",
                "VR",
                "Controller",
                "Mouse and Keyboard",
                "Touch"
            ]
        );
        let touch = row(list_menu(&page, "Controls"), "Touch").expect("the row");
        let icon = svg_with(&touch, "controls-icon").expect("the picture");
        assert_eq!(icon.attr("data-controls"), Some("touch"));
    });
}

// --- Filters > Platform (the stores, a line, then the systems) --------------------------------------------------------

fn systems() -> Vec<PlatformFilter> {
    [("ps2", "PS2"), ("xbox", "Xbox (console)")]
        .into_iter()
        .map(|(id, label)| PlatformFilter {
            id: id.to_string(),
            label: label.to_string(),
        })
        .collect()
}

fn both() -> Start {
    Start {
        platform_options: systems(),
        store_options: ["steam", "xbox"]
            .into_iter()
            .map(|id| {
                *STORE_FILTERS
                    .iter()
                    .find(|store| store.id == id)
                    .expect("the store")
            })
            .collect(),
        ..Default::default()
    }
}

async fn open_platform(start: Start) -> Page {
    let mut page = render(start).await;
    open_menu(&mut page).await;
    click_row(&mut page, "Platform").await;
    assert!(list_menu(&page, "Platform").is_some());
    page
}

/// The sub-menu's rows and its line, top to bottom.
fn layout(page: &Page) -> Vec<String> {
    list_menu(page, "Platform")
        .expect("the sub-menu")
        .all(&|el| matches!(el.attr("role"), Some("menuitem" | "separator")))
        .iter()
        .map(|el| {
            if el.attr("role") == Some("separator") {
                "---".to_string()
            } else {
                el.text()
            }
        })
        .collect()
}

fn separator(page: &Page) -> Option<El> {
    list_menu(page, "Platform")
        .expect("the sub-menu")
        .first(|el| el.attr("role") == Some("separator"))
}

/// The row of the Platform sub-menu with exactly this text.
fn platform_row(page: &Page, text: &str) -> Option<El> {
    rows_of(list_menu(page, "Platform"))
        .into_iter()
        .find(|r| r.text() == text)
}

#[test]
fn has_no_pc_row_any_more() {
    page_test(async {
        let mut page = render(both()).await;
        open_menu(&mut page).await;
        let labels = texts_of(filters_menu(&page));
        assert!(!labels.iter().any(|l| l.starts_with("PC")));
        assert!(labels.iter().any(|l| l.starts_with("Platform")));
    });
}

#[test]
fn lists_all_stores_and_the_stores_a_line_then_all_platforms_and_the_systems() {
    page_test(async {
        let page = open_platform(both()).await;
        assert_eq!(
            layout(&page),
            [
                "All Stores",
                "Steam",
                "Xbox",
                "---",
                "All Platforms",
                "PS2",
                "Xbox (console)"
            ]
        );
        // The line is not a choice (nothing to focus); the Xbox system and the Xbox store each keep their own focus
        // key.
        let line = separator(&page).expect("the line");
        assert_eq!(line.attr("tabindex"), None);
        assert!(line
            .first(|el| el.attr("role") == Some("menuitem"))
            .is_none());
        let exists = |key: &str| {
            page.run(|| does_focusable_exist(&format!("{CATEGORY_KEY}:platforms:{key}")))
        };
        for key in [
            "*roms",
            "ps2",
            "xbox",
            "store:*stores",
            "store:steam",
            "store:xbox",
        ] {
            assert!(exists(key), "{key}");
        }
        assert!(!exists("--separator"));
    });
}

#[test]
fn leaves_out_the_line_and_the_stores_when_there_are_none() {
    page_test(async {
        let page = open_platform(Start {
            platform_options: systems(),
            ..Default::default()
        })
        .await;
        assert!(separator(&page).is_none());
        assert_eq!(layout(&page), ["All Platforms", "PS2", "Xbox (console)"]);
    });
}

#[test]
fn a_store_picks_the_stores_only_a_system_the_systems_only() {
    page_test(async {
        let mut page = open_platform(both()).await;
        page.click(platform_row(&page, "Xbox")).await;
        assert_eq!(calls(&page, &ON_STORES), [["xbox"]]);
        assert!(calls(&page, &ON_PLATFORMS).is_empty());
        page.click(platform_row(&page, "PS2")).await;
        assert_eq!(calls(&page, &ON_PLATFORMS), [["ps2"]]);
        assert_eq!(calls(&page, &ON_STORES).len(), 1);
        // The Xbox store is ticked, the Xbox system is not.
        let ticked = |text: &str| {
            let row = platform_row(&page, text).expect("the row");
            row.attr("aria-current") == Some("true")
        };
        assert!(ticked("Xbox"));
        assert!(!ticked("Xbox (console)"));
        // Both parts in the row's summary.
        assert_eq!(
            row_text(filters_menu(&page), "Platform"),
            "PlatformXbox, PS2"
        );
    });
}

#[test]
fn all_platforms_and_all_stores_each_change_only_their_own_part() {
    page_test(async {
        let mut page = open_platform(Start {
            platforms: list(&["ps2"]),
            stores: list(&["steam"]),
            ..both()
        })
        .await;
        pick(&mut page, "Platform", "All Stores").await;
        assert_eq!(calls(&page, &ON_STORES).last(), Some(&list(&["*stores"])));
        assert!(calls(&page, &ON_PLATFORMS).is_empty());
        pick(&mut page, "Platform", "All Stores").await;
        assert_eq!(calls(&page, &ON_STORES).last(), Some(&Vec::new()));
        pick(&mut page, "Platform", "All Platforms").await;
        assert_eq!(calls(&page, &ON_PLATFORMS).last(), Some(&list(&["*roms"])));
        assert_eq!(calls(&page, &ON_STORES).len(), 2);
        assert_eq!(
            row_text(filters_menu(&page), "Platform"),
            "PlatformAll Platforms"
        );
    });
}

#[test]
fn shows_no_summary_with_nothing_picked() {
    page_test(async {
        let mut page = render(both()).await;
        open_menu(&mut page).await;
        assert_eq!(row_text(filters_menu(&page), "Platform"), "Platform");
    });
}

// --- Filters > Custom -------------------------------------------------------------------------------------------------

fn two_filters() -> Vec<CustomFilter> {
    [
        ("cf1", "Couch", "users", vec!["a", "b"]),
        ("cf2", "Hard", "skull", vec!["c"]),
    ]
    .into_iter()
    .map(|(id, name, icon, game_ids)| CustomFilter {
        id: id.to_string(),
        name: name.to_string(),
        icon: icon.to_string(),
        game_ids: list(&game_ids),
        ..Default::default()
    })
    .collect()
}

/// The harness with the two filters, Filters > Custom open.
async fn open_custom(start: Start) -> Page {
    let mut page = render_with(start, two_filters()).await;
    open_menu(&mut page).await;
    click_row(&mut page, "Custom").await;
    page
}

/// Right click on a filter: its actions.
async fn open_actions(page: &mut Page, name: &str) {
    page.context_menu(row(list_menu(page, "Custom"), name))
        .await;
}

fn actions_menu(page: &Page, name: &str) -> Option<El> {
    labelled(page, "menu", name)
}

#[test]
fn is_not_offered_while_the_user_has_no_filter() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        assert!(row(filters_menu(&page), "Custom").is_none());
    });
}

#[test]
fn lists_all_custom_then_each_filter_with_its_icon_in_its_colour_and_its_count() {
    page_test(async {
        let page = open_custom(Start {
            custom_counts: Some(HashMap::from([("cf1".to_string(), 7)])),
            ..Default::default()
        })
        .await;
        let labels = texts_of(filters_menu(&page));
        // In alphabetical order: after Controls, before Difficulty.
        let custom = labels.iter().position(|l| l == "Custom").expect("the row");
        assert_eq!(labels[custom - 1], "Controls");
        assert_eq!(labels[custom + 1], "Difficulty");
        let rows = rows_of(list_menu(&page, "Custom"));
        assert_eq!(
            rows.iter().map(El::text).collect::<Vec<_>>(),
            ["All Custom", "Couch7", "Hard1"]
        );
        let icon = svg_with(&rows[1], "lucide-users").expect("the icon");
        assert!(icon
            .attr("style")
            .and_then(|style| style.strip_prefix("color: "))
            .is_some_and(|color| color.len() > 1));
        assert!(svg_with(&rows[2], "lucide-skull").is_some());
    });
}

#[test]
fn picks_filters_like_the_other_sub_menus_row_text_pill_count_all_custom_clears() {
    page_test(async {
        let mut page = open_custom(Start::default()).await;
        pick(&mut page, "Custom", "Couch").await;
        assert_eq!(calls(&page, &ON_CUSTOM).last(), Some(&list(&["cf1"])));
        assert!(pill(&page).text().contains("Filters (1)"));
        assert_eq!(row_text(filters_menu(&page), "Custom"), "CustomCouch");
        pick(&mut page, "Custom", "Hard").await;
        assert_eq!(
            calls(&page, &ON_CUSTOM).last(),
            Some(&list(&["cf1", "cf2"]))
        );
        assert_eq!(row_text(filters_menu(&page), "Custom"), "CustomCouch +1");
        pick(&mut page, "Custom", "Couch").await;
        assert_eq!(calls(&page, &ON_CUSTOM).last(), Some(&list(&["cf2"])));
        pick(&mut page, "Custom", "All Custom").await;
        assert_eq!(calls(&page, &ON_CUSTOM).last(), Some(&Vec::new()));
        assert!(!pill(&page).text().contains('('));
    });
}

#[test]
fn ignores_a_picked_id_with_no_filter_here_another_pcs_tab() {
    page_test(async {
        let page = render_with(
            Start {
                custom: list(&["elsewhere"]),
                ..Default::default()
            },
            two_filters(),
        )
        .await;
        assert!(!pill(&page).text().contains('('));
    });
}

#[test]
fn clear_filters_turns_custom_off() {
    page_test(async {
        let start = Start {
            custom: list(&["cf1", "cf2"]),
            ..Default::default()
        };
        let mut page = render_with(start, two_filters()).await;
        assert!(pill(&page).text().contains("Filters (2)"));
        open_menu(&mut page).await;
        click_row(&mut page, "Clear filters").await;
        page.click(row(sub_menu(&page), "All")).await;
        assert_eq!(clears(&page), 1);
        assert!(!pill(&page).text().contains('('));
    });
}

/// PORT-NOTE: the original put a spy in place of the store's `openModal`; here the store's open modals are looked at.
#[test]
fn a_right_click_on_a_filter_shows_rename_change_icon_and_delete_delete_asks_first() {
    page_test(async {
        let mut page = open_custom(Start::default()).await;
        open_actions(&mut page, "Hard").await;
        assert_eq!(
            texts_of(actions_menu(&page, "Hard")),
            ["Rename", "Change icon", "Delete"]
        );
        page.click(row(actions_menu(&page, "Hard"), "Delete")).await;
        // The Filters menu closes and the question opens.
        assert!(filters_menu(&page).is_none());
        page.run(|| {
            let state = UI_STORE.get_state();
            assert!(matches!(
                state.modals.last().map(|entry| &entry.modal),
                Some(Modal::Confirm { title, danger: Some(true), .. }) if title == "Delete Hard?"
            ));
        });
    });
}

#[test]
fn rename_and_change_icon_open_the_filters_dialog() {
    page_test(async {
        let mut page = open_custom(Start::default()).await;
        open_actions(&mut page, "Couch").await;
        page.click(row(actions_menu(&page, "Couch"), "Change icon"))
            .await;
        page.run(|| {
            let state = UI_STORE.get_state();
            assert!(matches!(
                state.modals.last().map(|entry| &entry.modal),
                Some(Modal::CustomFilter {
                    game_id: None,
                    filter_id: Some(id),
                    focus: Some(CustomFilterFocus::Icon),
                }) if id == "cf1"
            ));
        });
    });
}

// --- Filters menu order -----------------------------------------------------------------------------------------------

#[test]
fn lists_clear_filters_first_the_sub_menu_rows_a_to_z_then_hidden_favorites_and_recompilations() {
    page_test(async {
        let mut page = render(Start::default()).await;
        open_menu(&mut page).await;
        let labels = texts_of(filters_menu(&page));
        let bottom = ["Hidden", "Favorites", "Recompilations"];
        let (rows, tail) = labels.split_at(labels.len() - 3);
        for (label, name) in tail.iter().zip(bottom) {
            assert!(label.starts_with(name), "{label}: {name}");
        }
        let name =
            Regex::new(r"(Multiplayer - (?:Local|Online)|H\.L\.T\.B\.|[A-Z][a-z]+).*").unwrap();
        let names: Vec<String> = rows
            .iter()
            .filter(|l| !l.starts_with("Clear"))
            .map(|l| name.replace(l, "$1").into_owned())
            .collect();
        let punctuation = Regex::new(r"[^A-Za-z0-9\s-]").unwrap();
        let plain = |s: &str| punctuation.replace_all(s, "").into_owned();
        let collator = base_collator(Some("en"));
        let mut sorted = names.clone();
        sorted.sort_by(|a, b| collator.compare(&plain(a), &plain(b)));
        assert_eq!(names, sorted);
        assert!(names.iter().any(|n| n == "Multiplayer - Local"));
        assert!(names.iter().any(|n| n == "Multiplayer - Online"));
    });
}

// --- Placement --------------------------------------------------------------------------------------------------------

// PORT-NOTE: jsdom has no layout, so the original did not test where the menus go; these check the arithmetic split
// from the page's answers.
fn rect(left: f64, top: f64, width: f64, height: f64) -> DomRect {
    DomRect {
        x: left,
        y: top,
        left,
        top,
        width,
        height,
        right: left + width,
        bottom: top + height,
    }
}

#[test]
fn the_menu_goes_below_the_pill_and_above_one_low_in_the_window() {
    let below = menu_position(&rect(1500.4, 60.0, 220.0, 56.0), 1080.0);
    assert!(!below.above);
    assert_eq!((below.left, below.min_width), (1500.0, 220.0));
    assert_eq!((below.edge, below.max_height), (124.0, 948.0));
    let above = menu_position(&rect(1500.0, 900.0, 220.0, 56.0), 1080.0);
    assert!(above.above);
    assert_eq!((above.edge, above.max_height), (188.0, 884.0));
}

#[test]
fn a_sub_menu_goes_left_of_the_menu_level_with_its_top() {
    assert_eq!(
        sub_menu_style(&rect(1500.0, 124.0, 220.0, 800.0), 1920.0, 1080.0),
        "right: 428px; top: 124px; max-height: 948px;"
    );
}
