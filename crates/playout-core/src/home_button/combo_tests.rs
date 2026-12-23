use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use playout_shared::overlay::PadButton::{Guide, Lb, Lt, Menu, Rb, Rt, View, A, B, X, Y};
use playout_shared::overlay::{mask_of, ComboCaptureEvent, PadButton, PadInfo};

use super::combo::{
    create_combo_capture, create_combo_matcher, validate_combo, ComboMatcher,
    CreateComboMatcherOptions,
};

fn pad(id: &str, buttons: &[PadButton]) -> PadInfo {
    PadInfo {
        id: id.to_string(),
        name: id.to_string(),
        buttons: mask_of(buttons),
        axes: None,
        triggers: None,
    }
}

fn matcher(combo: &[PadButton], hold_ms: f64) -> ComboMatcher {
    create_combo_matcher(CreateComboMatcherOptions {
        combo: combo.to_vec(),
        hold_ms,
        now: None,
    })
}

/// `{ held }`.
fn held(buttons: &[PadButton]) -> Option<ComboCaptureEvent> {
    Some(ComboCaptureEvent {
        held: buttons.to_vec(),
        done: None,
    })
}

/// `{ held, done }`.
fn done(held: &[PadButton], done: &[PadButton]) -> Option<ComboCaptureEvent> {
    Some(ComboCaptureEvent {
        held: held.to_vec(),
        done: Some(done.to_vec()),
    })
}

const SINGLE: &str =
    "A single button other than Home is used by games: hold two or more buttons together.";

// --- createComboMatcher --------------------------------------------------------------------------------------------

#[test]
fn fires_once_on_the_press_that_completes_a_one_button_combo() {
    let mut m = create_combo_matcher(CreateComboMatcherOptions {
        combo: vec![Guide],
        hold_ms: 0.0,
        now: Some(Arc::new(|| 0)),
    });
    assert!(!m.update(&[pad("xinput:0", &[])], Some(0)));
    assert!(m.update(&[pad("xinput:0", &[Guide])], Some(10)));
    // Still held, or other buttons changing while held: no second fire.
    assert!(!m.update(&[pad("xinput:0", &[Guide])], Some(20)));
    assert!(!m.update(&[pad("xinput:0", &[Guide, A])], Some(30)));
    assert!(!m.update(&[pad("xinput:0", &[Guide])], Some(40)));
    // Released, pressed again: fires again.
    assert!(!m.update(&[pad("xinput:0", &[])], Some(50)));
    assert!(m.update(&[pad("xinput:0", &[Guide])], Some(60)));
}

#[test]
fn fires_a_multi_button_combo_when_the_last_button_goes_down_in_any_order() {
    let mut m = matcher(&[View, Menu], 0.0);
    m.update(&[pad("p", &[])], Some(0));
    assert!(!m.update(&[pad("p", &[Menu])], Some(1)));
    assert!(m.update(&[pad("p", &[Menu, View])], Some(2)));
    // Releasing one and pressing it again re-arms the combo.
    assert!(!m.update(&[pad("p", &[Menu])], Some(3)));
    assert!(m.update(&[pad("p", &[Menu, View])], Some(4)));
}

#[test]
fn fires_when_both_buttons_go_down_in_the_same_report() {
    let mut m = matcher(&[Lb, Rb], 0.0);
    m.update(&[pad("p", &[])], Some(0));
    assert!(m.update(&[pad("p", &[Lb, Rb])], Some(1)));
}

#[test]
fn allows_extra_buttons_held_with_the_combo() {
    let mut m = matcher(&[Guide], 0.0);
    m.update(&[pad("p", &[A])], Some(0));
    assert!(m.update(&[pad("p", &[A, Guide])], Some(1)));
}

#[test]
fn needs_every_button_on_one_pad() {
    let mut m = matcher(&[View, Menu], 0.0);
    m.update(&[pad("a", &[]), pad("b", &[])], Some(0));
    assert!(!m.update(&[pad("a", &[View]), pad("b", &[Menu])], Some(1)));
    assert!(m.update(&[pad("a", &[View, Menu]), pad("b", &[Menu])], Some(2)));
}

#[test]
fn does_not_fire_for_buttons_a_pad_already_held_when_first_seen() {
    let mut m = matcher(&[Guide], 0.0);
    // The Guide press that turns the pad on connects it with Guide held.
    assert!(!m.update(&[pad("xinput:1", &[Guide])], Some(0)));
    assert!(!m.update(&[pad("xinput:1", &[Guide])], Some(5)));
    assert!(!m.update(&[pad("xinput:1", &[])], Some(10)));
    assert!(m.update(&[pad("xinput:1", &[Guide])], Some(15)));
}

#[test]
fn does_not_fire_when_a_non_combo_button_completes_the_hold_of_an_already_held_combo() {
    let mut m = matcher(&[View, Menu], 0.0);
    m.update(&[pad("p", &[View, Menu])], Some(0));
    assert!(!m.update(&[pad("p", &[View, Menu, A])], Some(1)));
}

#[test]
fn forgets_a_pad_that_disconnects() {
    let mut m = matcher(&[Guide], 0.0);
    m.update(&[pad("p", &[])], Some(0));
    assert!(m.update(&[pad("p", &[Guide])], Some(1)));
    assert!(!m.update(&[], Some(2)));
    // Back with Guide held: taken as it is (no fresh press), then a real press fires.
    assert!(!m.update(&[pad("p", &[Guide])], Some(3)));
    m.update(&[pad("p", &[])], Some(4));
    assert!(m.update(&[pad("p", &[Guide])], Some(5)));
}

#[test]
fn fires_once_even_when_two_pads_complete_the_combo_together() {
    let mut m = matcher(&[Guide], 0.0);
    m.update(&[pad("a", &[]), pad("b", &[])], Some(0));
    assert!(m.update(&[pad("a", &[Guide]), pad("b", &[Guide])], Some(1)));
    assert!(!m.update(&[pad("a", &[Guide]), pad("b", &[Guide])], Some(2)));
}

#[test]
fn never_fires_an_empty_combo() {
    let mut m = matcher(&[], 0.0);
    m.update(&[pad("p", &[])], Some(0));
    assert!(!m.update(&[pad("p", &[A, Guide])], Some(1)));
    assert_eq!(m.pending_until(), None);
}

// --- with a hold time ------------------------------------------------------------------------------------------------

#[test]
fn fires_only_after_the_combo_was_held_long_enough() {
    let mut m = matcher(&[View, Menu], 500.0);
    m.update(&[pad("p", &[])], Some(0));
    assert!(!m.update(&[pad("p", &[View, Menu])], Some(100)));
    assert_eq!(m.pending_until(), Some(600));
    assert!(!m.update(&[pad("p", &[View, Menu])], Some(599)));
    assert!(m.update(&[pad("p", &[View, Menu])], Some(600)));
    assert_eq!(m.pending_until(), None);
    assert!(!m.update(&[pad("p", &[View, Menu])], Some(2000)));
}

#[test]
fn starts_over_when_a_button_is_released_before_the_time() {
    let mut m = matcher(&[View, Menu], 500.0);
    m.update(&[pad("p", &[])], Some(0));
    m.update(&[pad("p", &[View, Menu])], Some(100));
    assert!(!m.update(&[pad("p", &[View])], Some(400)));
    assert_eq!(m.pending_until(), None);
    assert!(!m.update(&[pad("p", &[View, Menu])], Some(450)));
    assert!(!m.update(&[pad("p", &[View, Menu])], Some(900)));
    assert!(m.update(&[pad("p", &[View, Menu])], Some(950)));
}

#[test]
fn keeps_the_hold_start_while_other_buttons_change() {
    let mut m = matcher(&[Guide], 300.0);
    m.update(&[pad("p", &[])], Some(0));
    m.update(&[pad("p", &[Guide])], Some(10));
    m.update(&[pad("p", &[Guide, A])], Some(200));
    assert_eq!(m.pending_until(), Some(310));
    assert!(m.update(&[pad("p", &[Guide, A])], Some(310)));
}

#[test]
fn reports_the_earliest_pending_pad_and_drops_a_pad_that_leaves() {
    let mut m = matcher(&[Guide], 300.0);
    m.update(&[pad("a", &[]), pad("b", &[])], Some(0));
    m.update(&[pad("a", &[]), pad("b", &[Guide])], Some(50));
    m.update(&[pad("a", &[Guide]), pad("b", &[Guide])], Some(100));
    assert_eq!(m.pending_until(), Some(350));
    m.update(&[pad("a", &[Guide])], Some(120));
    assert_eq!(m.pending_until(), Some(400));
}

#[test]
fn uses_the_injected_clock_when_no_time_is_given() {
    let t = Arc::new(AtomicI64::new(0));
    let clock = Arc::clone(&t);
    let mut m = create_combo_matcher(CreateComboMatcherOptions {
        combo: vec![Guide],
        hold_ms: 100.0,
        now: Some(Arc::new(move || clock.load(Ordering::SeqCst))),
    });
    m.update(&[pad("p", &[])], None);
    t.store(10, Ordering::SeqCst);
    assert!(!m.update(&[pad("p", &[Guide])], None));
    t.store(110, Ordering::SeqCst);
    assert!(m.update(&[pad("p", &[Guide])], None));
}

#[test]
fn treats_a_negative_or_invalid_hold_time_as_none() {
    let mut m = matcher(&[Guide], f64::NAN);
    m.update(&[pad("p", &[])], Some(0));
    assert!(m.update(&[pad("p", &[Guide])], Some(1)));
    let mut n = matcher(&[Guide], -5.0);
    n.update(&[pad("p", &[])], Some(0));
    assert!(n.update(&[pad("p", &[Guide])], Some(1)));
}

// --- createComboCapture --------------------------------------------------------------------------------------------

#[test]
fn records_the_buttons_held_together_and_finishes_when_all_are_released() {
    let mut c = create_combo_capture();
    assert_eq!(c.feed(&[pad("p", &[])]), None);
    assert_eq!(c.feed(&[pad("p", &[Lb])]), held(&[Lb]));
    assert_eq!(c.feed(&[pad("p", &[Lb, Rb])]), held(&[Lb, Rb]));
    // Releasing one keeps the union; nothing new to show.
    assert_eq!(c.feed(&[pad("p", &[Rb])]), None);
    assert_eq!(c.feed(&[pad("p", &[])]), done(&[Lb, Rb], &[Lb, Rb]));
    assert!(c.finished());
    assert_eq!(c.feed(&[pad("p", &[A])]), None);
}

#[test]
fn adds_a_button_pressed_after_another_was_released_while_one_is_still_held() {
    let mut c = create_combo_capture();
    c.feed(&[pad("p", &[])]);
    c.feed(&[pad("p", &[View])]);
    c.feed(&[pad("p", &[View, Menu])]);
    c.feed(&[pad("p", &[Menu])]);
    assert_eq!(c.feed(&[pad("p", &[Menu, A])]), held(&[A, View, Menu]));
}

#[test]
fn ignores_a_pad_that_starts_with_buttons_held_until_it_releases_them() {
    let mut c = create_combo_capture();
    assert_eq!(c.feed(&[pad("p", &[A])]), None);
    assert_eq!(c.feed(&[pad("p", &[A, B])]), None);
    assert_eq!(c.feed(&[pad("p", &[])]), None);
    assert_eq!(c.feed(&[pad("p", &[Guide])]), held(&[Guide]));
    assert_eq!(c.feed(&[pad("p", &[])]), done(&[Guide], &[Guide]));
}

#[test]
fn records_only_the_pad_that_pressed_first() {
    let mut c = create_combo_capture();
    c.feed(&[pad("a", &[]), pad("b", &[])]);
    assert_eq!(c.feed(&[pad("a", &[X]), pad("b", &[])]), held(&[X]));
    assert_eq!(c.feed(&[pad("a", &[X]), pad("b", &[Y])]), None);
    // The other pad still holding does not keep the capture open.
    assert_eq!(c.feed(&[pad("a", &[]), pad("b", &[Y])]), done(&[], &[]));
    assert!(c.rejected().is_some_and(|r| r.contains("single button")));
}

#[test]
fn a_pad_connected_during_the_capture_with_buttons_held_is_ignored() {
    let mut c = create_combo_capture();
    c.feed(&[pad("a", &[])]);
    assert_eq!(c.feed(&[pad("a", &[]), pad("b", &[Guide])]), None);
    assert_eq!(c.feed(&[pad("a", &[Lb]), pad("b", &[Guide])]), held(&[Lb]));
}

#[test]
fn starts_over_when_the_recording_pad_disconnects() {
    let mut c = create_combo_capture();
    c.feed(&[pad("a", &[]), pad("b", &[])]);
    c.feed(&[pad("a", &[Lb]), pad("b", &[])]);
    assert_eq!(c.feed(&[pad("b", &[])]), held(&[]));
    assert_eq!(c.feed(&[pad("b", &[Rb])]), held(&[Rb]));
    assert_eq!(c.feed(&[pad("b", &[Rb, Lb])]), held(&[Lb, Rb]));
    assert_eq!(c.feed(&[pad("b", &[])]), done(&[Lb, Rb], &[Lb, Rb]));
}

// --- combo capture limits --------------------------------------------------------------------------------------------

#[test]
fn keeps_the_first_four_buttons_pressed_and_ignores_more() {
    let mut c = create_combo_capture();
    c.feed(&[pad("p", &[])]);
    c.feed(&[pad("p", &[Lb])]);
    c.feed(&[pad("p", &[Lb, Rb])]);
    c.feed(&[pad("p", &[Lb, Rb, Lt])]);
    assert_eq!(
        c.feed(&[pad("p", &[Lb, Rb, Lt, Rt])]),
        held(&[Lb, Rb, Lt, Rt])
    );
    // A fifth button changes nothing.
    assert_eq!(c.feed(&[pad("p", &[Lb, Rb, Lt, Rt, View])]), None);
    let end = c.feed(&[pad("p", &[])]).expect("the capture ends");
    assert_eq!(end.done, Some(vec![Lb, Rb, Lt, Rt]));
    assert_eq!(validate_combo(&end.done.expect("a recorded combo")), Ok(()));
}

#[test]
fn caps_several_buttons_pressed_in_one_report_at_four() {
    let mut c = create_combo_capture();
    c.feed(&[pad("p", &[])]);
    let ev = c.feed(&[pad("p", &[A, B, X, Y, Lb, Rb])]);
    assert_eq!(ev.map(|e| e.held.len()), Some(4));
    let end = c.feed(&[pad("p", &[])]);
    assert_eq!(end.and_then(|e| e.done).map(|d| d.len()), Some(4));
}

#[test]
fn rejects_a_single_non_home_button_b_pressed_to_back_out_with_an_empty_done() {
    let mut c = create_combo_capture();
    c.feed(&[pad("p", &[])]);
    assert_eq!(c.feed(&[pad("p", &[B])]), held(&[B]));
    assert_eq!(c.feed(&[pad("p", &[])]), done(&[], &[]));
    assert!(c.finished());
    assert_eq!(c.rejected(), Some(SINGLE));
    assert_eq!(c.feed(&[pad("p", &[A])]), None);
}

#[test]
fn accepts_guide_alone() {
    let mut c = create_combo_capture();
    c.feed(&[pad("p", &[])]);
    c.feed(&[pad("p", &[Guide])]);
    assert_eq!(c.feed(&[pad("p", &[])]), done(&[Guide], &[Guide]));
    assert_eq!(c.rejected(), None);
}

// --- validateCombo ---------------------------------------------------------------------------------------------------

#[test]
fn accepts_guide_alone_and_2_to_4_buttons() {
    assert_eq!(validate_combo(&[Guide]), Ok(()));
    assert_eq!(validate_combo(&[View, Menu]), Ok(()));
    assert_eq!(validate_combo(&[Lb, Rb, Lt, Rt]), Ok(()));
}

#[test]
fn refuses_more_than_4_buttons() {
    assert_eq!(
        validate_combo(&[Lb, Rb, Lt, Rt, View]),
        Err("Use at most 4 buttons.".to_string())
    );
}

#[test]
fn refuses_a_single_button_other_than_home() {
    for b in [A, B, X, Y, Menu] {
        assert_eq!(validate_combo(&[b]), Err(SINGLE.to_string()));
    }
}

#[test]
fn refuses_nothing_pressed() {
    assert!(validate_combo(&[]).is_err());
}
