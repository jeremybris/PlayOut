//! The focused card moves in the list (a download takes it to the top of the Library, or a finished one goes back
//! among the games): the grid scrolls its row into view only when the user was looking at it, never after they
//! wheel-scrolled away from it. The port of LibraryGrid.followFocus.test.tsx.

use std::collections::HashMap;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::types::{Game, Platform};

use super::library_grid::{followed_scroll_top, LibraryGrid, Metrics, ViewportReading};
use super::library_grid_cover_scale_tests::{game, grid_page};
use super::tab_strip_tests::page::{page_test, El, Page, Px};
use crate::input::focus::get_current_focus_key;
use crate::lib::library_sections::LibrarySection;
use crate::lib::library_view::LibrarySort;
use crate::store::Shared;

/// 60 games.
fn games() -> Vec<Game> {
    (0..60).map(game).collect()
}

/// g0 moved to index 30 (row 5 at six columns): the rest keep their order.
fn moved_games() -> Vec<Game> {
    let mut games = games();
    let focused = games.remove(0);
    games.insert(30, focused);
    games
}

static MOVED: GlobalSignal<bool> = Signal::global(|| false);

#[allow(non_snake_case)]
fn Grid() -> Element {
    let before = use_hook(|| Shared::new(games()));
    let after = use_hook(|| Shared::new(moved_games()));
    let platforms_by_id = use_hook(|| Shared::new(IndexMap::<String, Platform>::new()));
    let copies = use_hook(|| Shared::new(HashMap::<String, usize>::new()));
    let sections = use_hook(|| Shared::new(Vec::<LibrarySection>::new()));
    let games = if MOVED() { after } else { before };
    rsx! {
        LibraryGrid {
            games,
            platforms_by_id,
            initial_game_id: Some("manual:g0".to_string()),
            auto_focus: true,
            direction: 0,
            on_open: |_| {},
            on_card_focus: |_| {},
            on_empty: |_| {},
            copies,
            sections,
            sort: LibrarySort::TitleAsc,
            sort_reversed: false,
            active: true,
            cover_scale: 1.0,
        }
    }
}

/// The grid in a 1440x900 viewport at 1u = 1px: six 240x360 covers a row, no gap. Its first card has the focus.
async fn mount() -> (Page, El) {
    let mut page = grid_page(Grid, &Px::new(1440.0));
    page.render().await;
    let viewport = page.find(".library__viewport").expect("the viewport");
    assert_focused(&page);
    (page, viewport)
}

#[track_caller]
fn assert_focused(page: &Page) {
    let key = page.run(get_current_focus_key).unwrap_or_default();
    assert!(key.contains("manual:g0"), "{key}");
}

async fn move_the_focused_card(page: &mut Page) {
    page.run(|| *MOVED.write() = true);
    page.settle().await;
}

#[test]
fn scrolls_to_the_focused_card_when_it_moves_out_of_view_while_the_user_looked_at_it() {
    page_test(async {
        let (mut page, _) = mount().await;
        move_the_focused_card(&mut page).await;
        // row 5 of 360px rows
        assert_eq!(page.scrolled_to(), [1800.0]);
        assert_focused(&page);
    });
}

#[test]
fn keeps_the_place_a_user_wheel_scrolled_to_away_from_the_focused_card() {
    page_test(async {
        let (mut page, viewport) = mount().await;
        // a wheel scroll: neither focus nor the pin moves
        page.put_scroll_top(&viewport, 4000.0);
        move_the_focused_card(&mut page).await;
        assert!(page.scrolled_to().is_empty());
        assert_eq!(page.scroll_top(&viewport), 4000.0);
    });
}

/// The same decision without a page (an addition).
#[test]
fn followed_scroll_top_is_for_a_card_whose_old_row_was_in_view() {
    let metrics = Metrics {
        row_stride: 360.0,
        card_width: 240.0,
        gap: 0.0,
        padding_top: 0.0,
    };
    let scrolled_to = |scroll_top: f64| {
        let viewport = ViewportReading {
            scroll_top,
            client_height: 900.0,
            ..Default::default()
        };
        followed_scroll_top(0, 30, 6, &metrics, &viewport)
    };
    assert_eq!(scrolled_to(0.0), Some(1800.0));
    assert_eq!(scrolled_to(4000.0), None);
}
