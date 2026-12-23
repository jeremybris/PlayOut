//! The port of controllerWakeText.test.ts.

use playout_shared::controller_wake::{ControllerWakeStatus, ControllerWakeStep};
use regex::Regex;

use super::controller_wake_text::{controller_wake_text, show_controller_wake_text};
use crate::testing::ui_test;

const A: &str = "Xbox Wireless Adapter for Windows";

fn status() -> ControllerWakeStatus {
    ControllerWakeStatus {
        enabled: true,
        capable: Vec::new(),
        armed: Vec::new(),
        programmable: Vec::new(),
        readable: true,
        adapter: false,
        step: ControllerWakeStep::Idle,
    }
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// `expect(text).toMatch(pattern)`.
#[track_caller]
fn assert_match(text: &str, pattern: &str) {
    let found = Regex::new(pattern).expect("a pattern").is_match(text);
    assert!(found, "{text:?} does not match {pattern:?}");
}

#[test]
fn names_the_devices_that_wake_the_pc_and_one_windows_did_not_allow_beside_them() {
    ui_test(async {
        assert_eq!(
            controller_wake_text(&ControllerWakeStatus {
                armed: names(&[A]),
                programmable: names(&[A]),
                ..status()
            }),
            format!("Wakes the PC: {A}.")
        );
        assert_match(
            &controller_wake_text(&ControllerWakeStatus {
                armed: names(&[A]),
                programmable: names(&[A, "Xbox Controller"]),
                step: ControllerWakeStep::Failed,
                ..status()
            }),
            "^Wakes the PC: .*Windows did not allow Xbox Controller",
        );
    });
}

#[test]
fn says_what_to_do_when_nothing_can_wake_it_the_lists_are_unknown_or_a_prompt_was_declined() {
    ui_test(async {
        assert_match(&controller_wake_text(&status()), "No Xbox Wireless Adapter");
        assert_match(
            &controller_wake_text(&ControllerWakeStatus {
                adapter: true,
                ..status()
            }),
            "does not list it as able",
        );
        assert_match(
            &controller_wake_text(&ControllerWakeStatus {
                readable: false,
                ..status()
            }),
            "could not be read",
        );
        assert_match(
            &controller_wake_text(&ControllerWakeStatus {
                step: ControllerWakeStep::Declined,
                ..status()
            }),
            "off and on again",
        );
        assert_match(
            &controller_wake_text(&ControllerWakeStatus {
                step: ControllerWakeStep::Working,
                ..status()
            }),
            "approval",
        );
    });
}

#[test]
fn while_off_shows_only_a_step_to_report() {
    ui_test(async {
        let off = || ControllerWakeStatus {
            enabled: false,
            ..status()
        };
        assert!(!show_controller_wake_text(&off()));
        assert!(show_controller_wake_text(&ControllerWakeStatus {
            step: ControllerWakeStep::Failed,
            ..off()
        }));
        assert_match(
            &controller_wake_text(&ControllerWakeStatus {
                step: ControllerWakeStep::Declined,
                ..off()
            }),
            "on and off again",
        );
    });
}
