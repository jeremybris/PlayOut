//! The port of convert.test.ts.

use playout_shared::convert::{ConvertItem, ConvertItemState, ConvertRequest, ConvertStatus};
use playout_shared::types::{PlayOutEvent, TrimSkippedPayload, TrimStartedPayload};

use super::convert::{self, start_watched_conversion, trim_skipped_text, trim_started_text};
use super::install_queue_tests::api::TestApi;
use super::install_queue_tests::toasts;
use crate::hooks::use_park_hold::park_hold_count;
use crate::testing::ui_test;

fn titles(titles: &[&str]) -> Vec<String> {
    titles.iter().map(|title| title.to_string()).collect()
}

// describe('Trim Games toasts')

#[test]
fn names_one_game_counts_several_and_toasts_a_skip_as_an_error() {
    ui_test(async {
        let api = TestApi::provide();
        convert::init();
        assert_eq!(
            trim_started_text(1, &titles(&["Halo"]), None),
            "Trimming Halo… (Settings › Convert shows progress)"
        );
        api.emit(PlayOutEvent::TrimStarted(TrimStartedPayload {
            count: 3,
            titles: titles(&["A", "B", "C"]),
            from_library: None,
        }));
        api.emit(PlayOutEvent::TrimSkipped(TrimSkippedPayload {
            title: "Zelda".to_string(),
            reason: "no Wii key".to_string(),
            count: None,
        }));
        assert_eq!(
            toasts(),
            [
                "info:Trimming 3 new games… (Settings › Convert shows progress)",
                "error:Trim Games left Zelda as it is: no Wii key",
            ]
        );
    });
}

#[test]
fn says_games_not_new_for_the_switch_on_look_and_counts_a_summarised_skip() {
    ui_test(async {
        assert_eq!(
            trim_started_text(4, &titles(&["A", "B", "C", "D"]), Some(true)),
            "Trimming 4 games… (Settings › Convert shows progress)"
        );
        assert_eq!(
            trim_started_text(1, &titles(&["Halo"]), Some(true)),
            "Trimming Halo… (Settings › Convert shows progress)"
        );
        assert_eq!(
            trim_skipped_text("A, B, C", "no Wii key", Some(3)),
            "Trim Games left 3 games as they are: no Wii key"
        );
        assert_eq!(
            trim_skipped_text("A", "no Wii key", None),
            "Trim Games left A as it is: no Wii key"
        );
    });
}

// describe('a conversion started from the Play menu')

fn request() -> ConvertRequest {
    ConvertRequest {
        platform_id: "ps2".to_string(),
        pair_id: "iso-chd".to_string(),
        reversed: false,
        paths: titles(&["C:/g.iso"]),
    }
}

fn status(running: bool, state: ConvertItemState) -> ConvertStatus {
    ConvertStatus {
        tool: None,
        downloading: None,
        running,
        items: vec![ConvertItem {
            path: "C:/g.iso".to_string(),
            state,
            detail: None,
            output: None,
            progress: None,
        }],
        error: None,
    }
}

#[test]
fn holds_the_page_from_before_the_start_and_lets_it_go_when_the_run_ended_before_main_answered() {
    ui_test(async {
        let api = TestApi::provide();
        convert::init();
        let events = api.events();
        api.start_convert.always(move |_| {
            // Held while the core checks the paths; the run's end is reported before the answer.
            assert_eq!(park_hold_count(), 1);
            events.emit(&PlayOutEvent::ConvertProgress(status(
                false,
                ConvertItemState::Stopped,
            )));
            Ok(status(false, ConvertItemState::Stopped))
        });
        start_watched_conversion(request(), "C:/g.iso", "Game", "CHD")
            .await
            .expect("started");
        assert_eq!(api.start_convert.count(), 1);
        assert_eq!(park_hold_count(), 0);
        assert_eq!(toasts(), ["info:Converting Game was stopped"]);
    });
}

#[test]
fn keeps_the_hold_for_a_running_conversion_until_its_end_and_lets_it_go_when_the_start_fails() {
    ui_test(async {
        let api = TestApi::provide();
        convert::init();
        api.start_convert
            .resolve_once(status(true, ConvertItemState::Running));
        start_watched_conversion(request(), "C:/g.iso", "Game", "CHD")
            .await
            .expect("started");
        assert_eq!(park_hold_count(), 1);
        api.emit(PlayOutEvent::ConvertProgress(status(
            false,
            ConvertItemState::Done,
        )));
        assert_eq!(park_hold_count(), 0);
        assert_eq!(toasts().len(), 1);

        api.start_convert.reject_once("no");
        let failed = start_watched_conversion(request(), "C:/g.iso", "Game", "CHD").await;
        assert_eq!(failed.expect_err("no start").message, "no");
        assert_eq!(park_hold_count(), 0);
    });
}
