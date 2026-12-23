//! The port of emulatorUpdateText.test.ts.

use playout_shared::types::{EmulatorUpdateItem, EmulatorUpdateItemResult, EmulatorUpdateReport};

use super::emulator_update_text::{update_line, update_summary, UpdateReportTone, UpdateSummary};
use crate::state::ui::ToastKind;
use crate::testing::ui_test;

fn item(result: EmulatorUpdateItemResult) -> EmulatorUpdateItem {
    EmulatorUpdateItem {
        id: "DOLPHIN".to_string(),
        name: "Dolphin".to_string(),
        result,
        from: None,
        to: None,
        channel: None,
        error: None,
    }
}

fn report(results: &[EmulatorUpdateItemResult]) -> EmulatorUpdateReport {
    EmulatorUpdateReport {
        at: String::new(),
        items: results.iter().copied().map(item).collect(),
    }
}

mod update_line_ {
    use super::*;

    #[test]
    fn says_what_changed_with_the_channel() {
        ui_test(async {
            let line = update_line(&EmulatorUpdateItem {
                from: Some("2509".to_string()),
                to: Some("2512-41".to_string()),
                channel: Some("dev".to_string()),
                ..item(EmulatorUpdateItemResult::Updated)
            });
            assert_eq!(line.text, "Updated from 2509 to 2512-41 (dev)");
        });
    }

    #[test]
    fn cuts_long_versions_and_leaves_the_stable_channel_out() {
        ui_test(async {
            let line = update_line(&EmulatorUpdateItem {
                to: Some("0123456789abcdef0123456789abcdef".to_string()),
                channel: Some("stable".to_string()),
                ..item(EmulatorUpdateItemResult::Current)
            });
            assert_eq!(line.text, "Up to date: 0123456789abcdef0123456…");
        });
    }

    #[test]
    fn warns_about_open_and_failed_emulators() {
        ui_test(async {
            assert_eq!(
                update_line(&item(EmulatorUpdateItemResult::Running)).tone,
                UpdateReportTone::Warn
            );
            let failed = update_line(&EmulatorUpdateItem {
                error: Some("offline".to_string()),
                ..item(EmulatorUpdateItemResult::Failed)
            });
            assert_eq!(
                failed.text,
                "Could not be updated: offline (the installed build is kept)"
            );
        });
    }
}

mod update_summary_ {
    use super::*;

    #[test]
    fn counts_each_outcome() {
        ui_test(async {
            assert_eq!(
                update_summary(&report(&[
                    EmulatorUpdateItemResult::Updated,
                    EmulatorUpdateItemResult::Updated,
                    EmulatorUpdateItemResult::Current,
                    EmulatorUpdateItemResult::Running,
                    EmulatorUpdateItemResult::Unavailable,
                ])),
                UpdateSummary {
                    text: "2 emulators updated · 1 already up to date · 1 open, left alone"
                        .to_string(),
                    tone: ToastKind::Success,
                }
            );
        });
    }

    #[test]
    fn is_a_warning_when_one_failed() {
        ui_test(async {
            let summary = update_summary(&report(&[EmulatorUpdateItemResult::Failed]));
            assert_eq!(summary.tone, ToastKind::Warning);
        });
    }

    #[test]
    fn says_when_nothing_has_a_newer_build() {
        ui_test(async {
            let summary = update_summary(&report(&[EmulatorUpdateItemResult::Unavailable]));
            assert_eq!(summary.text, "No emulator has a newer build");
        });
    }
}
