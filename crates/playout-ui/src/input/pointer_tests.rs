//! The tests of input/pointer.test.ts.

use super::pointer::{
    is_stationary_move, is_synthetic_mouse_enter, note_mouse_position, reset_pointer_state,
    MouseMovement, MousePosition,
};

fn at(client_x: f64, client_y: f64) -> MousePosition {
    MousePosition { client_x, client_y }
}

fn moved(movement_x: f64, movement_y: f64) -> MouseMovement {
    MouseMovement {
        movement_x,
        movement_y,
    }
}

// describe('isSyntheticMouseEnter')

#[test]
fn treats_the_first_enter_window_shown_under_a_parked_cursor_as_synthetic_and_records_the_spot() {
    reset_pointer_state();
    assert!(is_synthetic_mouse_enter(at(100.0, 50.0)));
    // The same position again: a card slid under the parked cursor (scroll / translate), not a hover.
    assert!(is_synthetic_mouse_enter(at(100.0, 50.0)));
    // Elsewhere: the cursor must have moved.
    assert!(!is_synthetic_mouse_enter(at(140.0, 50.0)));
}

#[test]
fn accepts_an_enter_at_a_position_the_cursor_has_not_been_seen_at_pointerenter_precedes_pointermove(
) {
    reset_pointer_state();
    note_mouse_position(at(10.0, 10.0));
    assert!(!is_synthetic_mouse_enter(at(120.0, 60.0)));
}

#[test]
fn ignores_enters_at_the_last_real_cursor_position_after_a_move_or_press() {
    reset_pointer_state();
    note_mouse_position(at(300.0, 200.0));
    assert!(is_synthetic_mouse_enter(at(300.0, 200.0)));
    note_mouse_position(at(301.0, 200.0));
    assert!(is_synthetic_mouse_enter(at(301.0, 200.0)));
    assert!(!is_synthetic_mouse_enter(at(340.0, 200.0)));
}

#[test]
fn forgets_the_position_on_reset_so_the_next_enter_is_the_first_one_again() {
    reset_pointer_state();
    note_mouse_position(at(5.0, 5.0));
    reset_pointer_state();
    assert!(is_synthetic_mouse_enter(at(5.0, 5.0)));
    assert!(!is_synthetic_mouse_enter(at(6.0, 5.0)));
}

// describe('isStationaryMove')

#[test]
fn is_true_only_when_both_movement_deltas_are_zero() {
    assert!(is_stationary_move(moved(0.0, 0.0)));
    assert!(!is_stationary_move(moved(1.0, 0.0)));
    assert!(!is_stationary_move(moved(0.0, -2.0)));
}
