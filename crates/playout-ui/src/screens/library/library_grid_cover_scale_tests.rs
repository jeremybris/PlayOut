//! The Library grid follows the cover size (settings.ui.library_cover_scale, set in Settings > Library): more columns
//! for smaller covers, fewer for bigger ones, the same in every tab, the covers sized so the row fills the width.
//! The port of LibraryGrid.coverScale.test.tsx.
//!
//! The page gives the probe and the viewport the sizes the original gave jsdom's elements. The `size_tracker_` tests are
//! additions: the same numbers, straight into [`SizeTracker`], which the grid works its columns and scale out with.

use std::collections::HashMap;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::cover_scale::COVER_SCALE_STEPS;
use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, Platform};
use serde_json::json;

use super::library_grid::{GridReading, LibraryGrid, SizeTracker};
use super::tab_strip_tests::page::{page_test, El, Layout, Page, Px};
use crate::api::mock::{create_mock_api, MockOptions};
use crate::api_ctx;
use crate::input::focus::init_focus;
use crate::lib::library_sections::LibrarySection;
use crate::lib::library_view::LibrarySort;
use crate::state::settings::{use_settings_store, SETTINGS_STORE};
use crate::store::Shared;

pub(super) fn game(i: usize) -> Game {
    serde_json::from_value(json!({
        "id": format!("manual:g{i}"),
        "source": "manual",
        "externalId": format!("g{i}"),
        "platformId": "pc",
        "title": format!("Game {i}"),
        "sortTitle": format!("game {i}"),
        "installed": true,
        // PORT-NOTE: the original wrote `{ kind: 'exe', path }`, which no LaunchSpec is (it cast the game).
        "launch": { "kind": "exec", "file": "C:/g.exe", "args": [] },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-11-01T00:00:00.000Z",
        "metadataStatus": "done",
        "metadata": {},
        "media": {},
        "user": {},
    }))
    .expect("a game")
}

/// The grid in a viewport `width` px wide with no gap, at 1u = 1px: six 240px covers fill 1440px at today's size. The
/// probe is a 240x360 card times the scale the viewport has.
struct Measured {
    tracker: SizeTracker,
    width: f64,
    step: f64,
    columns: f64,
    scale: f64,
}

impl Measured {
    /// Mounted at `step` and measured.
    fn mount(width: f64, step: f64) -> Self {
        let mut grid = Self {
            tracker: SizeTracker::new(step),
            width,
            step,
            columns: 0.0,
            scale: 1.0,
        };
        grid.settle();
        // A mount is not a size change.
        assert!(!grid.tracker.take_rescaled());
        grid
    }

    /// Measure, and again once a new size is applied, until nothing changes. How many measurements changed something.
    fn settle(&mut self) -> usize {
        for changes in 0..5 {
            let reading = GridReading {
                probe_width: 240.0 * self.scale,
                applied_scale: self.scale,
                client_width: self.width,
                ..Default::default()
            };
            let Some(next) = self.tracker.read(&reading, self.step) else {
                return changes;
            };
            self.columns = f64::from(next.layout.columns);
            self.scale = next.layout.effective_scale;
        }
        panic!("the size never comes to rest");
    }

    fn set_step(&mut self, step: f64) {
        self.step = step;
        self.settle();
    }

    #[track_caller]
    fn assert_shows(&self, columns: f64, scale: f64) {
        assert_eq!(self.columns, columns);
        assert!((self.scale - scale).abs() < 5e-7, "{}", self.scale);
    }
}

static TAB: GlobalSignal<&'static str> = Signal::global(|| "a");

/// Library's wiring: the size comes from settings, one value for every tab.
#[allow(non_snake_case)]
fn GridHarness() -> Element {
    let cover_scale = use_settings_store(|s| {
        s.settings
            .as_deref()
            .map_or(1.0, |settings| settings.ui.library_cover_scale)
    });
    let games = use_hook(|| Shared::new((0..40).map(game).collect::<Vec<Game>>()));
    let platforms_by_id = use_hook(|| Shared::new(IndexMap::<String, Platform>::new()));
    let copies = use_hook(|| Shared::new(HashMap::<String, usize>::new()));
    let sections = use_hook(|| Shared::new(Vec::<LibrarySection>::new()));
    let tab = TAB();
    // Keyed on its own, as in library.rs: the key of a component's whole output does not make it mount again.
    let grid = rsx! {
        LibraryGrid {
            key: "{tab}",
            games,
            platforms_by_id,
            initial_game_id: None::<String>,
            auto_focus: false,
            direction: 0,
            on_open: |_| {},
            on_card_focus: |_| {},
            on_empty: |_| {},
            copies,
            sections,
            sort: LibrarySort::TitleAsc,
            sort_reversed: false,
            active: true,
            cover_scale,
        }
    };
    rsx! {
        {grid}
    }
}

fn set_scale(scale: f64) {
    let mut settings = default_settings();
    settings.ui.library_cover_scale = scale;
    SETTINGS_STORE.set_state(|s| s.settings = Some(Shared::new(settings)));
}

/// The value of the one declaration in an element's `style`.
fn drawn(host: &El, class: &str, property: &str) -> Option<String> {
    let style = host.first(class)?.attr("style")?;
    let value = style.strip_prefix(property)?.strip_prefix(": ")?;
    Some(value.strip_suffix(';')?.to_string())
}

fn viewport_scale(host: &El) -> String {
    drawn(host, ".library__viewport", "--library-cover-scale").expect("the viewport's scale")
}

fn cols(page: &Page) -> String {
    drawn(&page.host(), ".library__grid", "--cols").expect("the grid's columns")
}

/// `root` in a viewport `width` px wide and 900px high with no gap, at 1u = 1px: six 240px covers fill 1440px at today's
/// size. The probe is a 240x360 card times the scale the viewport has.
pub(super) fn grid_page(root: fn() -> Element, width: &Px) -> Page {
    let width = width.clone();
    let page = Page::new(root, move |el: &El, host: &El| {
        let mut layout = Layout::default();
        if el.has_class("library__probe") {
            let scale: f64 = viewport_scale(host).parse().expect("a number");
            layout.offset_width = 240.0 * scale;
        } else if el.has_class("library__viewport") {
            layout.client_width = width.get();
            layout.client_height = 900.0;
        }
        layout
    });
    page.run(|| {
        api_ctx::provide_api(create_mock_api(MockOptions {
            search: Some(String::new()),
        }));
        init_focus();
        set_scale(1.0);
    });
    page
}

async fn rescale(page: &mut Page, scale: f64) {
    page.run(|| set_scale(scale));
    page.settle().await;
}

#[track_caller]
fn assert_drawn(page: &Page, columns: &str, scale: &str) {
    assert_eq!(viewport_scale(&page.host()), scale);
    assert_eq!(cols(page), columns);
}

#[test]
fn uses_todays_size_by_default_and_more_or_fewer_columns_with_the_setting_in_every_tab() {
    page_test(async {
        let width = Px::new(1440.0);
        let mut page = grid_page(GridHarness, &width);
        page.render().await;
        assert_drawn(&page, "6", "1");
        // no cover-size control in the Library any more (it is in Settings > Library)
        assert!(page.find("[role=\"slider\"]").is_none());

        // the smallest step: ten 144px columns fill the width
        rescale(&mut page, 0.6).await;
        assert_drawn(&page, "10", "0.6");

        // another tab shows the same size
        page.run(|| *TAB.write() = "b");
        page.settle().await;
        assert_drawn(&page, "10", "0.6");

        // the biggest step: four 360px columns
        rescale(&mut page, COVER_SCALE_STEPS[6]).await;
        assert_drawn(&page, "4", "1.5");

        // a step between: seven columns stretched to fill the row (1440 / 7 = 205.7px, 0.857 of 240px)
        rescale(&mut page, 0.86).await;
        assert_eq!(cols(&page), "7");
        let scale: f64 = viewport_scale(&page.host()).parse().expect("a number");
        assert!((scale - 6.0 / 7.0).abs() < 5e-7, "{scale}");

        // a narrower window: fewer columns at the same step, the row still filled
        width.set(960.0);
        // (960px fits four 240px covers, so today's step keeps four at 240px; the next bigger step takes three, and the
        // biggest stays at three too, as two would be wider than 450px)
        rescale(&mut page, 1.0).await;
        assert_drawn(&page, "4", "1");
        rescale(&mut page, 1.2).await;
        assert_eq!(cols(&page), "3");
        rescale(&mut page, 1.5).await;
        assert_eq!(cols(&page), "3");
    });
}

#[test]
fn keeps_the_scroll_on_a_later_resize_after_a_step_that_changed_nothing() {
    page_test(async {
        // A 400px viewport: steps 0.6 and 0.67 both give four columns (the 96px floor), so a change between them moves
        // nothing. A resize after it must not re-centre the remembered card as if the size had just changed.
        let width = Px::new(400.0);
        let mut page = grid_page(GridHarness, &width);
        page.run(|| set_scale(0.6));
        page.render().await;
        assert_eq!(cols(&page), "4");
        let viewport = page.find(".library__viewport").expect("the viewport");
        page.put_scroll_top(&viewport, 450.0);

        rescale(&mut page, 0.67).await;
        assert_eq!(cols(&page), "4");
        assert_eq!(page.scroll_top(&viewport), 450.0);

        // narrower: three columns at 0.67 now, measured by the resize observer
        width.set(380.0);
        page.tell_resize_observers().await;
        assert_eq!(cols(&page), "3");
        assert_eq!(page.scroll_top(&viewport), 450.0);
    });
}

// ---- the same numbers, without a page ----------------------------------------------------------------------------

#[test]
fn size_tracker_gives_the_columns_and_scale_of_every_step() {
    let mut grid = Measured::mount(1440.0, 1.0);
    grid.assert_shows(6.0, 1.0);

    // the smallest step: ten 144px columns fill the width
    grid.set_step(0.6);
    grid.assert_shows(10.0, 0.6);

    // another tab shows the same size
    let mut grid = Measured::mount(1440.0, 0.6);
    grid.assert_shows(10.0, 0.6);

    // the biggest step: four 360px columns
    grid.set_step(COVER_SCALE_STEPS[6]);
    grid.assert_shows(4.0, 1.5);

    // a step between: seven columns stretched to fill the row (1440 / 7 = 205.7px, 0.857 of 240px)
    grid.set_step(0.86);
    grid.assert_shows(7.0, 6.0 / 7.0);

    // a narrower window: fewer columns at the same step, the row still filled
    // (960px fits four 240px covers, so today's step keeps four at 240px; the next bigger step takes three, and the
    // biggest stays at three too, as two would be wider than 450px)
    grid.width = 960.0;
    grid.set_step(1.0);
    grid.assert_shows(4.0, 1.0);
    grid.set_step(1.2);
    assert_eq!(grid.columns, 3.0);
    grid.set_step(1.5);
    assert_eq!(grid.columns, 3.0);
}

#[test]
fn size_tracker_marks_only_a_step_that_moves_the_cards() {
    // A 400px viewport: steps 0.6 and 0.67 both give four columns (the 96px floor), so a change between them moves
    // nothing. A resize after it must not re-centre the remembered card as if the size had just changed: the grid
    // re-centres (writes its scroll) only when take_rescaled says so.
    let mut grid = Measured::mount(400.0, 0.6);
    assert_eq!(grid.columns, 4.0);

    grid.step = 0.67;
    assert_eq!(grid.settle(), 0);
    assert_eq!(grid.columns, 4.0);
    assert!(!grid.tracker.take_rescaled());

    // narrower: three columns at 0.67 now, measured by the resize observer
    grid.width = 380.0;
    assert_ne!(grid.settle(), 0);
    assert_eq!(grid.columns, 3.0);
    assert!(!grid.tracker.take_rescaled());

    // (a step that does move the cards is marked, once)
    grid.set_step(1.5);
    assert!(grid.tracker.take_rescaled());
    assert!(!grid.tracker.take_rescaled());
}
