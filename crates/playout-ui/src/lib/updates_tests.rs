//! The port of updates.test.ts.

use playout_shared::types::{UpdateState, UpdateStatus};

use super::updates::{update_view, UpdateAction, UpdateProgress, UpdateView};
use crate::testing::ui_test;

fn base(state: UpdateState) -> UpdateStatus {
    UpdateStatus {
        state,
        current_version: "0.1.0".to_string(),
        version: None,
        manual: false,
        release_url: "https://github.com/o/r/releases/latest".to_string(),
        percent: None,
        bytes_done: None,
        bytes_total: None,
        bytes_per_second: None,
        message: None,
    }
}

#[test]
fn offers_the_check_when_nothing_is_going_on() {
    ui_test(async {
        let idle = update_view(&base(UpdateState::Idle));
        assert_eq!(idle.label, "Check for Updates");
        assert_eq!(idle.action, Some(UpdateAction::Check));
        assert_eq!(
            update_view(&base(UpdateState::UpToDate)).text,
            "PlayOut 0.1.0 is the latest version."
        );
        let error = update_view(&UpdateStatus {
            message: Some("Could not".to_string()),
            ..base(UpdateState::Error)
        });
        assert_eq!(error.action, Some(UpdateAction::Check));
        assert_eq!(error.text, "Could not");
        assert_eq!(error.progress, None);
    });
}

#[test]
fn shows_the_bar_with_the_download_figures_and_takes_no_action_meanwhile() {
    ui_test(async {
        assert_eq!(
            update_view(&UpdateStatus {
                version: Some("0.2.0".to_string()),
                percent: Some(41.6),
                bytes_done: Some(50 * 1024 * 1024),
                bytes_total: Some(120 * 1024 * 1024),
                bytes_per_second: Some(3.0 * 1024.0 * 1024.0),
                ..base(UpdateState::Downloading)
            }),
            UpdateView {
                label: "Downloading 42%".to_string(),
                action: None,
                text: "Downloading version 0.2.0 · 50.0 MB of 120.0 MB · 3.0 MB/s".to_string(),
                progress: Some(UpdateProgress::Percent(41.6)),
            }
        );
        assert_eq!(
            update_view(&base(UpdateState::Checking)).progress,
            Some(UpdateProgress::Indeterminate)
        );
    });
}

#[test]
fn follows_the_steps_of_an_update() {
    ui_test(async {
        let with_version = |state: UpdateState| UpdateStatus {
            version: Some("0.2.0".to_string()),
            ..base(state)
        };
        assert_eq!(
            update_view(&with_version(UpdateState::Available)).action,
            Some(UpdateAction::Download)
        );
        let downloaded = update_view(&with_version(UpdateState::Downloaded));
        assert_eq!(downloaded.action, Some(UpdateAction::Install));
        assert_eq!(downloaded.progress, Some(UpdateProgress::Percent(100.0)));
        assert_eq!(
            update_view(&UpdateStatus {
                manual: true,
                ..with_version(UpdateState::Available)
            })
            .action,
            Some(UpdateAction::Release)
        );
    });
}

// Not in updates.test.ts: `toFixed(1)` rounds an exact tie up, Rust's `{:.1}` rounds it to even.
#[test]
fn rounds_sizes_as_to_fixed_does() {
    ui_test(async {
        let text = |done: i64, total: i64| {
            update_view(&UpdateStatus {
                version: Some("0.2.0".to_string()),
                bytes_done: Some(done),
                bytes_total: Some(total),
                ..base(UpdateState::Downloading)
            })
            .text
        };
        const MB: i64 = 1024 * 1024;
        assert_eq!(
            text(MB / 4, 5 * MB / 4),
            "Downloading version 0.2.0 · 0.3 MB of 1.3 MB"
        );
        assert_eq!(
            text(3 * MB / 4, 2304 * MB),
            "Downloading version 0.2.0 · 0.8 MB of 2.3 GB"
        );
    });
}
