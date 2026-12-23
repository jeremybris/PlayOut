use std::cell::RefCell;

use super::use_park_hold::{park_hold_count, set_park_hold_for, SET_PARK_HOLD};
use crate::testing::{settle, ui_test};
use crate::window_local::WindowLocal;

/// What `api.setParkHold` was called with.
static CALLS: WindowLocal<RefCell<Vec<bool>>> = WindowLocal::new(|| RefCell::new(Vec::new()));

// describe('park holds')

#[test]
fn tells_main_when_the_first_hold_starts_and_the_last_one_ends_once_each() {
    ui_test(async {
        SET_PARK_HOLD.set(|hold| CALLS.with_mut(|calls| calls.push(hold)));
        set_park_hold_for("conversion", true);
        set_park_hold_for("conversion", true);
        set_park_hold_for("other", true);
        settle().await;
        assert_eq!(CALLS.cloned(), [true]);
        assert_eq!(park_hold_count(), 2);
        set_park_hold_for("conversion", false);
        settle().await;
        assert_eq!(CALLS.cloned(), [true]);
        set_park_hold_for("other", false);
        settle().await;
        assert_eq!(CALLS.cloned(), [true, false]);
        assert_eq!(park_hold_count(), 0);
    });
}
