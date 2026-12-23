//! Settings > Library > Cover size: the slider (drag / tap snap to the steps, the wheel and − / + change one step and
//! are dimmed at the ends, left / right on the focused track change it without moving focus, up / down leave it as on
//! any row) and the cover preview shown while the size is adjusted. The port of CoverSizeSlider.test.tsx.

mod page;

use std::cell::RefCell;

use dioxus::prelude::*;
use playout_shared::types::Game;
use serde_json::{json, Value};

use self::page::{page_test, El, Page};
use super::cover_size::{cover_size_button_keys, preview_games, PREVIEW_LINGER_MS};
use super::cover_size_row::CoverSizeRow;
use super::cover_size_slider::CoverSizeSlider;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::input::focus::{
    focused_key, init_focus, press_arrow, press_enter, set_focus, Direction,
};
use crate::state::library::LIBRARY_STORE;
use crate::store::Shared;
use crate::window_local::WindowLocal;

const TRACK_KEY: &str = "test:cover-size";
const OTHER_KEY: &str = "test:other";

fn smaller_key() -> String {
    cover_size_button_keys(TRACK_KEY).smaller
}

fn larger_key() -> String {
    cover_size_button_keys(TRACK_KEY).larger
}

/// `onChange`: what it was called with.
static ON_CHANGE: WindowLocal<RefCell<Vec<f64>>> = WindowLocal::new(|| RefCell::new(Vec::new()));

/// The size, kept in state as the settings store keeps it.
static VALUE: GlobalSignal<f64> = Signal::global(|| 1.0);

/// `perRow` of the slider alone.
static PER_ROW: GlobalSignal<Option<Vec<u32>>> = Signal::global(|| None);

fn change(next: f64) {
    ON_CHANGE.with_mut(|calls| calls.push(next));
    *VALUE.write() = next;
}

/// Another settings row, to move the focus off the slider.
#[component]
fn Other() -> Element {
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(OTHER_KEY.to_string()),
        ..Default::default()
    });
    rsx! {
        button { "data-ref": "{control.node}", r#type: "button", ..control.props }
    }
}

#[allow(non_snake_case)]
fn Harness() -> Element {
    rsx! {
        CoverSizeSlider { value: VALUE(), focus_key: TRACK_KEY, on_change: change, per_row: PER_ROW() }
    }
}

/// The row as Settings > Library wires it, with another row to move the focus to.
#[allow(non_snake_case)]
fn RowHarness() -> Element {
    rsx! {
        Other {}
        CoverSizeRow { value: VALUE(), focus_key: TRACK_KEY, on_change: change }
    }
}

/// The settings page in its window.
struct Host(Page);

impl Host {
    /// The slider alone.
    async fn mount(start: f64) -> Self {
        Self::mount_with(start, None).await
    }

    async fn mount_with(start: f64, per_row: Option<Vec<u32>>) -> Self {
        let mut page = Page::new(Harness, 1024.0, 768.0);
        page.run(|| {
            init_focus();
            *VALUE.write() = start;
            *PER_ROW.write() = per_row;
        });
        page.render().await;
        Self(page)
    }

    /// The row in a 1920x1080 window (1u = 1px): the Library grid is 1920 - 2 * 88 = 1744px wide with 36px gaps.
    async fn mount_row(games: Vec<Game>) -> Self {
        let mut page = Page::new(RowHarness, 1920.0, 1080.0);
        page.run(|| {
            init_focus();
            LIBRARY_STORE.set_state(|s| {
                s.games = Shared::new(games);
                s.platforms_by_id = Default::default();
            });
        });
        page.render().await;
        Self(page)
    }

    fn slider(&self) -> El {
        self.0.find("[role=\"slider\"]")
    }

    fn smaller(&self) -> El {
        self.0.find("[aria-label=\"Smaller covers\"]")
    }

    fn larger(&self) -> El {
        self.0.find("[aria-label=\"Larger covers\"]")
    }

    /// The step the slider says it is at.
    fn now(&self) -> String {
        attr(&self.slider(), "aria-valuenow")
    }

    fn value_text(&self) -> String {
        self.0.find(".cover-size__value").text()
    }

    fn changes(&self) -> Vec<f64> {
        self.0.run(|| ON_CHANGE.cloned())
    }

    fn focused(&self) -> Option<String> {
        self.0.run(focused_key)
    }

    async fn focus(&mut self, key: &str) {
        self.0.run(|| set_focus(key));
        self.0.settle().await;
        // A frame, for what the focus brings up.
        self.0.advance(20).await;
    }

    /// `act(() => pressArrow(direction))`: whether the control took it.
    async fn press(&mut self, direction: Direction) -> bool {
        let taken = self.0.run(|| press_arrow(direction));
        self.0.settle().await;
        taken
    }

    async fn press_enter(&mut self) {
        self.0.run(press_enter);
        self.0.settle().await;
    }

    async fn pointer(&mut self, event: &str, client_x: f64) {
        let slider = self.slider();
        self.0.pointer(event, &slider, client_x).await;
    }

    async fn click_smaller(&mut self) {
        let button = self.smaller();
        self.0.click(&button).await;
    }

    async fn click_larger(&mut self) {
        let button = self.larger();
        self.0.click(&button).await;
    }

    /// Turn the wheel over the control: the event's `defaultPrevented`.
    async fn wheel(&mut self, delta_y: f64) -> bool {
        let group = self.0.find(".cover-size");
        self.0.wheel(&group, delta_y).await
    }

    fn preview(&self) -> Option<El> {
        self.0.query("[data-testid=\"cover-size-preview\"]")
    }

    fn shown_preview(&self) -> El {
        self.preview().expect("the cover preview")
    }

    fn is_open(&self) -> bool {
        self.preview()
            .is_some_and(|preview| preview.has_class("cover-size-preview--open"))
    }
}

fn attr(el: &El, name: &str) -> String {
    el.attr(name).unwrap_or_default().to_string()
}

fn close_to(value: f64, expected: f64, digits: i32) {
    assert!(
        (value - expected).abs() < 10f64.powi(-digits) / 2.0,
        "{value} is not {expected}"
    );
}

// ---- CoverSizeSlider ---------------------------------------------------------------------------------------------

#[test]
fn is_a_horizontal_slider_of_seven_steps_labelled_with_the_covers_per_row_todays_size_six() {
    page_test(async {
        let host = Host::mount(1.0).await;
        let slider = host.slider();
        assert_eq!(slider.attr("aria-orientation"), Some("horizontal"));
        assert_eq!(slider.attr("aria-valuemin"), Some("1"));
        assert_eq!(slider.attr("aria-valuemax"), Some("7"));
        assert_eq!(host.now(), "5");
        assert_eq!(slider.attr("aria-valuetext"), Some("6 per row"));
        assert_eq!(host.value_text(), "6 per row");
        // the diamond sits on the default step (index 4 of 0..6), which has the long tick
        let thumb = host.0.find(".cover-size__thumb");
        let left = thumb.style("left").expect("the diamond's place");
        close_to(
            left.trim_end_matches('%').parse().expect("a percentage"),
            4.0 / 6.0 * 100.0,
            3,
        );
        let page = host.0.host();
        let ticks = page.all(".cover-size__tick");
        assert_eq!(ticks.len(), 7);
        assert!(ticks[4].has_class("cover-size__tick--default"));
        assert_eq!(ticks[0].style("left"), Some("0%"));
        assert_eq!(ticks[6].style("left"), Some("100%"));
    });
}

#[test]
fn shows_the_covers_per_row_it_is_given_for_each_step() {
    page_test(async {
        let mut host = Host::mount_with(1.5, Some(vec![15, 13, 12, 10, 9, 8, 1])).await;
        assert_eq!(host.slider().attr("aria-valuetext"), Some("1 per row"));
        assert_eq!(host.value_text(), "1 per row");
        host.0.run(|| {
            *VALUE.write() = 1.0;
            *PER_ROW.write() = Some(vec![15, 13, 12, 10, 9, 8, 6]);
        });
        host.0.settle().await;
        assert_eq!(host.value_text(), "9 per row");
    });
}

#[test]
fn snaps_a_drag_to_the_nearest_step_while_dragging_and_on_release_the_left_end_is_the_smallest() {
    page_test(async {
        let mut host = Host::mount(1.0).await;
        host.pointer("pointerdown", 367.0).await; // step 4 (no change)
        host.pointer("pointermove", 160.0).await; // nearest step 1 (166.7)
        assert_eq!(host.now(), "2");
        host.pointer("pointermove", 140.0).await; // nearer step 1 than 0
        assert_eq!(host.now(), "2");
        host.pointer("pointerup", 95.0).await; // left of the rail: the left end
        assert_eq!(host.now(), "1");
        assert_eq!(host.changes(), [0.67, 0.6]);
        // released: moving no longer changes it
        host.pointer("pointermove", 480.0).await;
        assert_eq!(host.now(), "1");
        assert_eq!(host.value_text(), "10 per row");
    });
}

#[test]
fn jumps_to_the_step_under_a_tap_on_the_track() {
    page_test(async {
        let mut host = Host::mount(1.0).await;
        host.pointer("pointerdown", 490.0).await;
        host.pointer("pointerup", 490.0).await;
        assert_eq!(host.now(), "7");
    });
}

#[test]
fn changes_one_step_per_wheel_turn_down_bigger_up_smaller_and_keeps_the_page_from_scrolling() {
    page_test(async {
        let mut host = Host::mount(1.0).await;
        assert!(host.wheel(100.0).await);
        assert_eq!(host.now(), "6");
        // a burst of trackpad events right after counts once
        host.wheel(100.0).await;
        assert_eq!(host.now(), "6");
        host.0.advance(200).await;
        host.wheel(-100.0).await;
        assert_eq!(host.now(), "5");
    });
}

#[test]
fn steps_with_minus_and_plus_which_are_dimmed_and_do_nothing_at_the_ends() {
    page_test(async {
        let mut host = Host::mount(0.67).await;
        assert_eq!(host.smaller().attr("aria-disabled"), None);
        host.click_smaller().await;
        assert_eq!(host.now(), "1");
        assert_eq!(host.smaller().attr("aria-disabled"), Some("true"));
        host.click_smaller().await;
        assert_eq!(host.now(), "1");
        host.click_larger().await;
        assert_eq!(host.now(), "2");

        let mut host = Host::mount(1.2).await;
        host.click_larger().await;
        assert_eq!(host.now(), "7");
        assert_eq!(host.larger().attr("aria-disabled"), Some("true"));
        host.click_larger().await;
        assert_eq!(host.now(), "7");
        assert_eq!(host.changes(), [1.5]);
    });
}

/// Not in the original's tests: a click on the end button is not taken (`onClick={undefined}`), so the focus stays.
#[test]
fn a_click_on_a_button_at_its_end_does_not_take_the_focus() {
    page_test(async {
        let mut host = Host::mount(1.5).await;
        host.focus(TRACK_KEY).await;
        host.click_larger().await;
        assert_eq!(host.focused().as_deref(), Some(TRACK_KEY));
        host.click_smaller().await;
        assert_eq!(host.focused(), Some(smaller_key()));
        assert_eq!(host.now(), "6");
        // Off the end, it is a button again.
        host.click_larger().await;
        assert_eq!(host.focused(), Some(larger_key()));
        assert_eq!(host.now(), "7");
    });
}

#[test]
fn changes_with_left_right_on_the_focused_track_without_moving_focus_up_down_are_left_to_the_page()
{
    page_test(async {
        let mut host = Host::mount(1.0).await;
        host.focus(TRACK_KEY).await;
        assert_eq!(host.focused().as_deref(), Some(TRACK_KEY));
        assert_eq!(host.slider().attr("data-focused"), Some("true"));
        assert!(host.press(Direction::Right).await);
        assert_eq!(host.now(), "6");
        // Two presses before the page is drawn again.
        host.0.run(|| {
            press_arrow(Direction::Left);
            press_arrow(Direction::Left);
        });
        host.0.settle().await;
        assert_eq!(host.now(), "4");
        // at the end left is still taken (focus does not leave for −)
        for _ in 0..6 {
            host.press(Direction::Left).await;
        }
        assert_eq!(host.now(), "1");
        assert_eq!(host.focused().as_deref(), Some(TRACK_KEY));

        // up / down are not the slider's: the settings rows above and below get them
        assert!(!host.press(Direction::Up).await);
        assert!(!host.press(Direction::Down).await);
        assert_eq!(host.now(), "1");
    });
}

#[test]
fn a_steps_on_minus_plus_left_right_there_move_to_the_track_and_step_up_down_are_left_to_the_page()
{
    page_test(async {
        let mut host = Host::mount(1.0).await;
        host.focus(&larger_key()).await;
        host.press_enter().await;
        assert_eq!(host.now(), "6");
        assert!(host.press(Direction::Right).await);
        assert_eq!(host.now(), "7");
        assert_eq!(host.focused().as_deref(), Some(TRACK_KEY));

        host.focus(&smaller_key()).await;
        host.press_enter().await;
        assert_eq!(host.now(), "6");
        host.press(Direction::Left).await;
        assert_eq!(host.now(), "5");
        assert_eq!(host.focused().as_deref(), Some(TRACK_KEY));

        host.focus(&smaller_key()).await;
        assert!(!host.press(Direction::Up).await);
        assert!(!host.press(Direction::Down).await);
        assert_eq!(host.now(), "5");

        // at an end the press still moves to the track, without a change
        let mut host = Host::mount(0.6).await;
        host.focus(&smaller_key()).await;
        host.press(Direction::Left).await;
        assert_eq!(host.now(), "1");
        assert_eq!(host.focused().as_deref(), Some(TRACK_KEY));
    });
}

// ---- the preview -------------------------------------------------------------------------------------------------

fn game_with(i: usize, extra: Value) -> Game {
    let mut game = json!({
        "id": format!("manual:g{i}"),
        "source": "manual",
        "externalId": format!("g{i}"),
        "platformId": "pc",
        "title": format!("Game {i}"),
        "sortTitle": format!("game {i}"),
        "installed": true,
        "launch": { "kind": "uri", "uri": "test://" },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "addedAt": "2026-11-01T00:00:00.000Z",
        "playtimeMinutes": 0,
        "playCount": 0,
        "metadataStatus": "done",
        "metadata": {},
        "media": { "cover": format!("https://covers.test/{i}.jpg") },
        "user": {},
    });
    if let (Some(game), Value::Object(extra)) = (game.as_object_mut(), extra) {
        game.extend(extra);
    }
    serde_json::from_value(game).expect("a game")
}

fn game(i: usize) -> Game {
    game_with(i, json!({}))
}

#[test]
fn takes_the_most_recently_played_games_with_art_first_then_the_others_in_order_never_hidden_ones()
{
    let games = [
        game(0),
        game_with(1, json!({ "media": {} })),
        game_with(2, json!({ "lastPlayed": "2026-10-01T00:00:00.000Z" })),
        game_with(
            3,
            json!({ "hidden": true, "lastPlayed": "2026-12-01T00:00:00.000Z" }),
        ),
        game_with(4, json!({ "lastPlayed": "2026-11-01T00:00:00.000Z" })),
        game(5),
    ];
    let ids = |games: Vec<Game>| games.into_iter().map(|g| g.id).collect::<Vec<_>>();
    assert_eq!(
        ids(preview_games(&games, None)),
        ["manual:g4", "manual:g2", "manual:g0", "manual:g5"]
    );
    assert_eq!(
        ids(preview_games(&games, Some(2))),
        ["manual:g4", "manual:g2"]
    );
    assert!(preview_games(&[game_with(1, json!({ "media": {} }))], None).is_empty());
}

// ---- CoverSizeRow preview ----------------------------------------------------------------------------------------

fn scale_of(preview: &El) -> f64 {
    preview
        .style("--library-cover-scale")
        .and_then(|scale| scale.parse().ok())
        .expect("the preview's cover scale")
}

#[test]
fn shows_the_covers_at_the_new_size_after_a_change_and_hides_them_1_5_s_after_the_last_one() {
    page_test(async {
        let mut host = Host::mount_row((0..12).map(game).collect()).await;
        host.focus(OTHER_KEY).await;
        assert!(host.preview().is_none());

        // the wheel changes the size without taking the focus
        host.wheel(100.0).await;
        host.0.advance(20).await;
        assert!(host.is_open());
        let preview = host.shown_preview();
        // five covers per row: each (1744 - 4 * 36) / 5 = 320px wide, 320 / 240 of the original size
        close_to(scale_of(&preview), 320.0 / 240.0, 6);
        assert_eq!(preview.attr("aria-label"), Some("Cover preview, 5 per row"));
        // real covers, all twelve (up to 24, more than a row holds; the strip clips the rest)
        let covers = preview.all(".card__cover");
        assert_eq!(covers.len(), 12);
        assert_eq!(covers[0].tag, "img");
        assert_eq!(covers[0].attr("src"), Some("https://covers.test/0.jpg"));
        // never a focus stop or a launcher
        assert!(preview
            .first("[tabindex], button, [role=\"button\"]")
            .is_none());

        // another change restarts the wait
        host.0.advance(PREVIEW_LINGER_MS - 200).await;
        host.wheel(100.0).await;
        host.0.advance(PREVIEW_LINGER_MS - 200).await;
        assert!(host.is_open());
        // four per row: (1744 - 3 * 36) / 4 = 409px
        let preview = host.shown_preview();
        close_to(scale_of(&preview), 409.0 / 240.0, 6);
        assert_eq!(preview.attr("aria-label"), Some("Cover preview, 4 per row"));

        host.0.advance(250).await;
        assert!(!host.is_open());
        // faded out, then gone
        host.0.advance(250).await;
        assert!(host.preview().is_none());
    });
}

#[test]
fn stays_while_a_part_of_the_slider_has_the_focus_and_goes_when_the_focus_leaves() {
    page_test(async {
        let mut host = Host::mount_row(vec![game(0), game(1)]).await;
        host.focus(TRACK_KEY).await;
        assert!(host.is_open());
        host.0.advance(5000).await;
        assert!(host.is_open());
        host.focus(&larger_key()).await;
        assert!(host.is_open());

        host.focus(OTHER_KEY).await;
        host.0.advance(500).await;
        assert!(host.preview().is_none());
    });
}

#[test]
fn goes_at_once_when_the_focus_moves_to_another_row_after_a_change_without_the_1_5_s_wait() {
    page_test(async {
        let mut host = Host::mount_row(vec![game(0), game(1)]).await;
        host.focus(TRACK_KEY).await;
        host.press(Direction::Right).await;
        assert_eq!(host.changes().last(), Some(&1.2));
        assert!(host.is_open());

        host.focus(OTHER_KEY).await;
        assert!(!host.is_open());
        host.0.advance(250).await;
        assert!(host.preview().is_none());
    });
}

#[test]
fn draws_the_card_shape_for_a_cover_whose_picture_fails_to_load() {
    page_test(async {
        let mut host = Host::mount_row(vec![game(0), game(1)]).await;
        host.focus(TRACK_KEY).await;
        let first = host
            .shown_preview()
            .first(".card__cover")
            .cloned()
            .expect("a cover");
        host.0.image_error(&first).await;
        let preview = host.shown_preview();
        assert_eq!(preview.all(".card__cover").len(), 1);
        assert_eq!(preview.all(".card__placeholder").len(), 1);
    });
}

#[test]
fn shows_while_dragging_the_diamond() {
    page_test(async {
        let mut host = Host::mount_row(vec![game(0)]).await;
        host.focus(OTHER_KEY).await;
        host.pointer("pointerdown", 0.0).await;
        host.0.advance(20).await;
        assert!(host.is_open());
    });
}

#[test]
fn draws_card_shapes_when_no_game_has_cover_art() {
    page_test(async {
        let mut host = Host::mount_row(vec![game_with(0, json!({ "media": {} }))]).await;
        host.focus(TRACK_KEY).await;
        let preview = host.shown_preview();
        assert!(preview.all("img").is_empty());
        assert!(!preview.all(".card__placeholder").is_empty());
    });
}

// ---- CoverSizeRow value ------------------------------------------------------------------------------------------

#[test]
fn counts_the_covers_per_row_at_the_windows_width_and_again_when_it_is_resized() {
    page_test(async {
        let mut host = Host::mount_row(Vec::new()).await;
        assert_eq!(host.value_text(), "6 per row");
        assert_eq!(host.slider().attr("aria-valuetext"), Some("6 per row"));

        // a 21:9 window fits more
        host.0.resize(2560.0, 1080.0).await;
        assert_eq!(host.value_text(), "9 per row");
    });
}
