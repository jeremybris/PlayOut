use super::modal_closing::{modal_exit_fallback_ms, MODAL_EXIT_FALLBACK_MS, MODAL_EXIT_SLACK_MS};

// describe('modalExitFallbackMs')

#[test]
fn waits_just_over_the_real_exit_duration_not_the_generic_bound() {
    assert_eq!(
        modal_exit_fallback_ms(Some("180ms")),
        180 + MODAL_EXIT_SLACK_MS
    );
    assert_eq!(
        modal_exit_fallback_ms(Some(" 180ms ")),
        180 + MODAL_EXIT_SLACK_MS
    );
    assert_eq!(
        modal_exit_fallback_ms(Some("0.18s")),
        180 + MODAL_EXIT_SLACK_MS
    );
    assert_eq!(
        modal_exit_fallback_ms(Some(".18s")),
        180 + MODAL_EXIT_SLACK_MS
    );
    assert!(modal_exit_fallback_ms(Some("180ms")) < MODAL_EXIT_FALLBACK_MS);
}

#[test]
fn never_cuts_an_exit_animation_short() {
    assert!(modal_exit_fallback_ms(Some("180ms")) > 180);
    assert!(modal_exit_fallback_ms(Some("250.4ms")) as f64 > 250.4);
}

#[test]
fn does_not_wait_when_there_is_no_exit_animation_animations_off_reduced_motion() {
    assert_eq!(modal_exit_fallback_ms(Some("0ms")), 0);
    assert_eq!(modal_exit_fallback_ms(Some("0s")), 0);
}

#[test]
fn keeps_the_generic_bound_for_a_duration_it_cannot_read_and_never_exceeds_it() {
    // `undefined` and `null` are both `None` here.
    assert_eq!(modal_exit_fallback_ms(Some("")), MODAL_EXIT_FALLBACK_MS);
    assert_eq!(modal_exit_fallback_ms(None), MODAL_EXIT_FALLBACK_MS);
    assert_eq!(
        modal_exit_fallback_ms(Some("var(--x)")),
        MODAL_EXIT_FALLBACK_MS
    );
    assert_eq!(modal_exit_fallback_ms(Some("2s")), MODAL_EXIT_FALLBACK_MS);
}
