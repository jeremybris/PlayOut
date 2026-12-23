//! The port of upgrades.test.ts.

use playout_shared::types::PlayOutEvent;
use playout_shared::upgrades::{UpgradeId, UpgradeProgress, UpgradeProgressState};

use super::install_queue_tests::{api::TestApi, toasts};
use super::upgrades::start_upgrade_progress;
use crate::testing::ui_test;

fn progress(state: UpgradeProgressState, message: &str) -> UpgradeProgress {
    UpgradeProgress {
        game_id: "steam:620".to_string(),
        upgrade: UpgradeId::Compress,
        state,
        progress: None,
        message: message.to_string(),
    }
}

// describe('upgrade toasts')

#[test]
fn toast_an_automatic_compress_that_ends_with_no_upgrade_menu_ever_opened() {
    ui_test(async {
        let api = TestApi::provide();
        start_upgrade_progress();
        api.emit(PlayOutEvent::UpgradesProgress(UpgradeProgress {
            progress: Some(1.0),
            ..progress(
                UpgradeProgressState::Done,
                "Portal 2 compressed: 10 GB → 6 GB",
            )
        }));
        api.emit(PlayOutEvent::UpgradesProgress(progress(
            UpgradeProgressState::Failed,
            "Some files could not be compressed.",
        )));
        assert_eq!(
            toasts(),
            [
                "success:Portal 2 compressed: 10 GB → 6 GB",
                "error:Some files could not be compressed."
            ]
        );
    });
}

#[test]
fn the_app_starts_listening_when_it_starts_not_when_an_upgrade_menu_opens() {
    let app = include_str!("../app.rs");
    assert!(app.contains("start_upgrade_progress()"));
}
