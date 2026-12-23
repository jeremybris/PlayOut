//! The port of screenshots.test.ts.

use super::screenshots::step_screenshot;

#[test]
fn steps_through_the_screenshots_and_wraps_round_at_both_ends() {
    assert_eq!(step_screenshot(0, 1, 3), 1);
    assert_eq!(step_screenshot(2, 1, 3), 0);
    assert_eq!(step_screenshot(0, -1, 3), 2);
    assert_eq!(step_screenshot(5, 0, 3), 2);
    assert_eq!(step_screenshot(0, 1, 0), 0);
}
