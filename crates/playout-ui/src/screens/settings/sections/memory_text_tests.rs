//! The port of memoryText.test.ts: Settings > System > Memory text.

use chrono::DateTime;
use playout_shared::memory::{
    MemoryPassReason, MemoryPassResult, MemoryPassSteps, MemoryStatus, MemoryStep, MemoryStepState,
    MemorySystemTier, MemoryTier,
};

use super::memory_text::{
    ago_text, memory_description, memory_result_line, memory_tier_hint, pass_text,
};
use crate::testing::ui_test;

/// `Date.parse('2026-11-22T12:00:00.000Z')`.
fn now() -> i64 {
    DateTime::parse_from_rfc3339("2026-11-22T12:00:00.000Z")
        .expect("a date")
        .timestamp_millis()
}

/// `new Date(NOW - msAgo).toISOString()`.
fn at(ms_ago: i64) -> String {
    DateTime::from_timestamp_millis(now() - ms_ago)
        .expect("a date")
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn pass() -> MemoryPassResult {
    MemoryPassResult {
        at: at(2 * 60_000),
        reason: MemoryPassReason::Manual,
        tier: MemoryTier::System,
        before_available_mb: 2140.0,
        after_available_mb: 3983.0,
        freed_mb: 1843.0,
        trimmed: 96,
        skipped: 118,
        denied: 7,
        steps: MemoryPassSteps {
            working_sets: MemoryStep {
                state: MemoryStepState::Done,
                detail: None,
                ms: None,
            },
            modified_list: None,
            low_priority_standby: None,
            standby: None,
            combine: None,
        },
        duration_ms: None,
        error: None,
    }
}

fn pass_of(duration_ms: i64) -> MemoryPassResult {
    MemoryPassResult {
        duration_ms: Some(duration_ms),
        ..pass()
    }
}

fn status() -> MemoryStatus {
    MemoryStatus {
        enabled: true,
        running: false,
        system_wide: MemorySystemTier::Ready,
        last: Some(pass()),
    }
}

fn status_with(last: MemoryPassResult) -> MemoryStatus {
    MemoryStatus {
        last: Some(last),
        ..status()
    }
}

#[track_caller]
fn assert_contains(text: &str, part: &str) {
    assert!(text.contains(part), "{text:?} does not contain {part:?}");
}

#[test]
fn says_honestly_what_the_switch_does() {
    ui_test(async {
        assert_contains(&memory_description(), "Temporary");
        assert_contains(&memory_description(), "Windows refills its cache");
        assert_contains(&memory_description(), "slow for a moment");
    });
}

#[test]
fn tells_how_long_ago_the_last_pass_was() {
    ui_test(async {
        let now = now();
        assert_eq!(ago_text(&at(0), now), "just now");
        assert_eq!(ago_text(&at(59_000), now), "just now");
        assert_eq!(ago_text(&at(60_000), now), "1 minute ago");
        assert_eq!(ago_text(&at(2 * 60_000 + 30_000), now), "2 minutes ago");
        assert_eq!(ago_text(&at(60 * 60_000), now), "1 hour ago");
        assert_eq!(ago_text(&at(5 * 3_600_000), now), "5 hours ago");
        assert_eq!(ago_text(&at(49 * 3_600_000), now), "2 days ago");
        // A clock that went back never gives a negative time.
        assert_eq!(ago_text(&at(-5_000), now), "just now");
        assert_eq!(ago_text("not a date", now), "");
    });
}

#[test]
fn shows_the_last_result_as_freed_1_8_gb_2_minutes_ago() {
    ui_test(async {
        let now = now();
        assert_eq!(
            memory_result_line(Some(&status()), now),
            "Freed 1.8 GB · 2 minutes ago"
        );
        let freed_640 = MemoryPassResult {
            freed_mb: 640.0,
            ..pass()
        };
        assert_eq!(
            memory_result_line(Some(&status_with(freed_640)), now),
            "Freed 640 MB · 2 minutes ago"
        );
        let nothing = MemoryPassResult {
            freed_mb: 0.0,
            ..pass()
        };
        assert_eq!(pass_text(&nothing), "Nothing could be freed this time");
        let failed = MemoryPassResult {
            error: Some("It did not finish in time.".to_string()),
            ..nothing
        };
        assert_eq!(
            memory_result_line(Some(&status_with(failed)), now),
            "It did not finish in time. · 2 minutes ago"
        );
    });
}

#[test]
fn adds_how_long_the_cleanup_took_once_it_took_a_second_and_only_to_what_was_freed() {
    ui_test(async {
        assert_eq!(
            memory_result_line(Some(&status_with(pass_of(4547))), now()),
            "Freed 1.8 GB in 5 s · 2 minutes ago"
        );
        assert_eq!(pass_text(&pass_of(1000)), "Freed 1.8 GB in 1 s");
        assert_eq!(pass_text(&pass_of(1499)), "Freed 1.8 GB in 1 s");
        // Under a second is not worth a word (never rounded up to "in 1 s"); an unknown time says nothing. (A broken
        // one, the original's NaN, cannot be in the Rust type.)
        assert_eq!(pass_text(&pass_of(412)), "Freed 1.8 GB");
        assert_eq!(pass_text(&pass_of(500)), "Freed 1.8 GB");
        assert_eq!(pass_text(&pass_of(999)), "Freed 1.8 GB");
        assert_eq!(pass_text(&pass_of(0)), "Freed 1.8 GB");
        assert_eq!(pass_text(&pass()), "Freed 1.8 GB");
        assert_eq!(
            pass_text(&MemoryPassResult {
                freed_mb: 0.0,
                ..pass_of(4547)
            }),
            "Nothing could be freed this time"
        );
        assert_eq!(
            pass_text(&MemoryPassResult {
                error: Some("It did not finish in time.".to_string()),
                ..pass_of(4547)
            }),
            "It did not finish in time."
        );
    });
}

#[test]
fn shows_a_running_pass_and_the_state_before_the_first_one() {
    ui_test(async {
        assert_eq!(memory_result_line(None, now()), "Checking…");
        let running = MemoryStatus {
            running: true,
            ..status()
        };
        assert_eq!(memory_result_line(Some(&running), now()), "Freeing memory…");
        let before = MemoryStatus {
            last: None,
            ..status()
        };
        assert_contains(&memory_result_line(Some(&before), now()), "never touched");
    });
}

#[test]
fn says_when_the_system_wide_part_needs_the_power_helper() {
    ui_test(async {
        let hint = |tier| memory_tier_hint(Some(tier)).expect("a hint");
        assert_eq!(memory_tier_hint(Some(MemorySystemTier::Ready)), None);
        assert_eq!(memory_tier_hint(None), None);
        assert_contains(
            &hint(MemorySystemTier::Missing),
            "install it from the Power helper row",
        );
        // The row's button reads Install (watts off) or Update (watts on) for an outdated helper: both are named.
        assert_contains(
            &hint(MemorySystemTier::Outdated),
            "press Install or Update in the Power helper row",
        );
        // A helper that does not answer has only Remove in its row: the hint never says "install it" alone.
        assert_contains(
            &hint(MemorySystemTier::NotAnswering),
            "not answering: remove it and install it again from the Power helper row",
        );
        assert_contains(
            &hint(MemorySystemTier::Unavailable),
            "not available on this PC",
        );
        // Before the PC has been looked at nothing is claimed.
        assert_eq!(memory_tier_hint(Some(MemorySystemTier::Unknown)), None);
        for tier in [
            MemorySystemTier::Missing,
            MemorySystemTier::Outdated,
            MemorySystemTier::NotAnswering,
            MemorySystemTier::Unavailable,
        ] {
            let text = hint(tier);
            assert!(
                text.starts_with("Only your own apps are trimmed"),
                "{text:?}"
            );
        }
    });
}
