use super::h_scroll::*;

const METRICS: ScrollMetrics = ScrollMetrics {
    scroll_width: 2000.0,
    client_width: 500.0,
    scroll_left: 0.0,
};

fn wide(scroll_width: f64) -> ScrollMetrics {
    ScrollMetrics {
        scroll_width,
        ..METRICS
    }
}

fn at(scroll_left: f64) -> ScrollMetrics {
    ScrollMetrics {
        scroll_left,
        ..METRICS
    }
}

/// vitest's `toBeCloseTo` (two decimals).
#[track_caller]
fn assert_close(value: f64, expected: f64) {
    assert!((value - expected).abs() < 0.005, "{value} != {expected}");
}

// overflows

#[test]
fn is_true_only_when_the_content_is_wider_than_its_box_beyond_a_pixel_of_rounding() {
    assert!(!overflows(1000.0, 1000.0));
    assert!(!overflows(1000.8, 1000.0));
    assert!(overflows(1002.0, 1000.0));
    assert!(!overflows(800.0, 1000.0));
}

// thumbGeometry

#[test]
fn is_as_wide_as_the_visible_share_of_the_content() {
    assert_eq!(thumb_geometry(&METRICS, 400.0, 20.0).width, 100.0);
    assert_eq!(thumb_geometry(&wide(1000.0), 400.0, 20.0).width, 200.0);
    assert_eq!(thumb_geometry(&wide(4000.0), 400.0, 20.0).width, 50.0);
}

#[test]
fn never_goes_under_the_minimum_nor_over_the_track() {
    assert_eq!(thumb_geometry(&wide(100000.0), 400.0, 30.0).width, 30.0);
    assert_eq!(thumb_geometry(&wide(400.0), 400.0, 30.0).width, 400.0);
    assert_eq!(thumb_geometry(&METRICS, 20.0, 30.0).width, 20.0);
}

#[test]
fn sits_at_the_scrolled_fraction_the_start_the_middle_and_the_end_of_the_track() {
    let left = |scroll_left: f64| thumb_geometry(&at(scroll_left), 400.0, 20.0).left;
    assert_eq!(left(0.0), 0.0);
    assert_eq!(left(750.0), 150.0);
    assert_eq!(left(1500.0), 300.0);
    // Overscrolled (rounding) stays on the track.
    assert_eq!(left(1600.0), 300.0);
    assert_eq!(left(-5.0), 0.0);
}

#[test]
fn fills_the_track_at_0_when_nothing_scrolls() {
    assert_eq!(
        thumb_geometry(&wide(500.0), 400.0, 20.0),
        ThumbGeometry {
            width: 400.0,
            left: 0.0
        }
    );
}

// scrollLeftForThumb

#[test]
fn maps_the_pill_position_back_to_the_scroll_position_clamped_to_the_ends() {
    let left = |thumb_left: f64| scroll_left_for_thumb(thumb_left, &METRICS, 400.0, 100.0);
    assert_eq!(left(0.0), 0.0);
    assert_eq!(left(150.0), 750.0);
    assert_eq!(left(300.0), 1500.0);
    assert_eq!(left(900.0), 1500.0);
    assert_eq!(left(-40.0), 0.0);
}

#[test]
fn round_trips_with_thumb_geometry() {
    let thumb = thumb_geometry(&at(420.0), 400.0, 20.0);
    assert_close(
        scroll_left_for_thumb(thumb.left, &METRICS, 400.0, thumb.width),
        420.0,
    );
}

#[test]
fn is_0_when_the_pill_fills_the_track() {
    assert_eq!(scroll_left_for_thumb(10.0, &METRICS, 400.0, 400.0), 0.0);
}

// pageTarget

#[test]
fn pages_toward_a_press_beside_the_pill_and_not_at_all_on_it() {
    let metrics = at(600.0);
    let thumb = thumb_geometry(&metrics, 400.0, 20.0);
    assert_eq!(
        page_target(0.0, &thumb, &metrics),
        600.0 - 500.0 * PAGE_FRACTION
    );
    assert_eq!(
        page_target(399.0, &thumb, &metrics),
        600.0 + 500.0 * PAGE_FRACTION
    );
    assert_eq!(
        page_target(thumb.left + thumb.width / 2.0, &thumb, &metrics),
        600.0
    );
}

#[test]
fn paging_stops_at_the_ends() {
    let thumb = thumb_geometry(&at(600.0), 400.0, 20.0);
    assert_eq!(page_target(0.0, &thumb, &at(100.0)), 0.0);
    assert_eq!(page_target(399.0, &thumb, &at(1400.0)), 1500.0);
}

// isDrag

#[test]
fn is_a_click_until_the_pointer_moves_past_the_threshold_mostly_sideways() {
    assert!(!is_drag(0.0, 0.0, None));
    assert!(!is_drag(DRAG_THRESHOLD_PX - 1.0, 0.0, None));
    assert!(is_drag(DRAG_THRESHOLD_PX, 0.0, None));
    assert!(is_drag(-DRAG_THRESHOLD_PX - 4.0, 2.0, None));
    // Mostly up / down: a vertical swipe (the grid's own scroll), not a drag of the tabs.
    assert!(!is_drag(10.0, 30.0, None));
}

// wheelDeltaX

fn wheel(delta_x: f64, delta_y: f64, delta_mode: i32) -> WheelDelta {
    WheelDelta {
        delta_x,
        delta_y,
        delta_mode,
    }
}

#[test]
fn takes_the_larger_axis_so_a_vertical_wheel_scrolls_sideways_too() {
    assert_eq!(wheel_delta_x(wheel(0.0, 100.0, 0), 500.0), 100.0);
    assert_eq!(wheel_delta_x(wheel(-60.0, 10.0, 0), 500.0), -60.0);
}

#[test]
fn turns_lines_and_pages_into_pixels() {
    assert_eq!(
        wheel_delta_x(wheel(0.0, 3.0, 1), 500.0),
        3.0 * WHEEL_LINE_PX
    );
    assert_eq!(wheel_delta_x(wheel(0.0, -1.0, 2), 500.0), -500.0);
}

// stickStepX

#[test]
fn scrolls_gently_near_the_centre_and_quickly_at_the_edge_both_ways() {
    assert_close(stick_step_x(1.0, 16.0), STICK_X_SPEED * 0.016);
    assert_close(stick_step_x(-1.0, 16.0), -STICK_X_SPEED * 0.016);
    assert_close(stick_step_x(0.5, 16.0), STICK_X_SPEED * 0.016 * 0.25);
    assert_eq!(stick_step_x(0.0, 16.0), 0.0);
}

#[test]
fn caps_a_long_frame_gap_a_stalled_frame_does_not_jump() {
    assert_close(stick_step_x(1.0, 1000.0), STICK_X_SPEED * 0.05);
}

// revealLeft

#[test]
fn leaves_an_item_already_clear_of_the_fades_where_it_is() {
    assert_eq!(reveal_left(700.0, 200.0, &at(600.0), 24.0), 600.0);
}

#[test]
fn brings_an_item_past_either_edge_in_a_fade_away_from_that_edge() {
    assert_eq!(
        reveal_left(1000.0, 200.0, &at(600.0), 24.0),
        1000.0 + 200.0 + 24.0 - 500.0
    );
    assert_eq!(reveal_left(610.0, 200.0, &at(600.0), 24.0), 586.0);
}

#[test]
fn revealing_stops_at_the_ends_and_lines_up_an_item_wider_than_the_room_with_the_start_fade() {
    assert_eq!(reveal_left(10.0, 100.0, &at(600.0), 24.0), 0.0);
    assert_eq!(reveal_left(1900.0, 100.0, &at(600.0), 24.0), 1500.0);
    assert_eq!(reveal_left(900.0, 480.0, &at(600.0), 24.0), 876.0);
}

// carryStep

#[test]
fn adds_sub_pixel_steps_up_into_whole_pixels() {
    let mut carry = 0.0;
    let mut moved = 0.0;
    for _ in 0..10 {
        let step = carry_step(carry, 0.25);
        carry = step.carry;
        moved += step.px;
    }
    assert_eq!(moved, 2.0);
    assert_close(carry, 0.5);
}

#[test]
fn drops_the_remainder_when_the_direction_changes() {
    assert_eq!(
        carry_step(0.9, -0.3),
        CarryStep {
            px: 0.0,
            carry: -0.3
        }
    );
    assert_eq!(
        carry_step(0.5, 1.75),
        CarryStep {
            px: 2.0,
            carry: 0.25
        }
    );
}
