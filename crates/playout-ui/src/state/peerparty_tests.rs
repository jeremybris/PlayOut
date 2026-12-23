//! The port of peerparty.test.ts.

use std::sync::Arc;

use playout_shared::peerparty::{
    PeerPartyMode, PeerPartyPlayOptions, PeerPartyProgress, PeerPartyProgressPhase,
    PeerPartySession, PeerPartySessionMode, PeerPartyStatus,
};
use playout_shared::types::Game;
use serde_json::json;

use super::install_queue_tests;
use super::local_delete_tests::api::TestApi;
use super::peerparty::{
    peer_party_busy, peer_party_progress_text, peer_party_title, session_mode, start_peer_party,
    TEST_PADS,
};
use crate::dom::GamepadSnapshot;
use crate::testing::{advance, settle, ui_test};

const DUALSENSE: &str =
    "DualSense Wireless Controller (STANDARD GAMEPAD Vendor: 054c Product: 0ce6)";
const XINPUT: &str = "Xbox 360 Controller (XInput STANDARD GAMEPAD)";

fn progress(phase: PeerPartyProgressPhase) -> PeerPartyProgress {
    PeerPartyProgress {
        game_id: Some("g".into()),
        mode: None,
        phase,
        percent: None,
        bytes_done: None,
        bytes_total: None,
        message: None,
    }
}

fn status(services: &[&str]) -> PeerPartyStatus {
    serde_json::from_value(json!({
        "gameId": "g",
        "supported": true,
        "checking": false,
        "services": services,
        "blocked": null,
        "reason": null,
        "antiCheat": [],
        "exe": null,
        "installedVersion": null,
        "busy": null,
        "running": false
    }))
    .expect("a status")
}

// describe('PeerParty square text')

#[test]
fn says_how_far_a_download_or_start_got() {
    ui_test(async {
        assert_eq!(
            peer_party_progress_text(&PeerPartyProgress {
                percent: Some(41.6),
                ..progress(PeerPartyProgressPhase::Downloading)
            }),
            "Downloading PeerParty… 42%"
        );
        assert_eq!(
            peer_party_progress_text(&progress(PeerPartyProgressPhase::Downloading)),
            "Downloading PeerParty…"
        );
        assert_eq!(
            peer_party_progress_text(&progress(PeerPartyProgressPhase::Checking)),
            "Checking PeerParty…"
        );
        assert_eq!(
            peer_party_progress_text(&progress(PeerPartyProgressPhase::Verifying)),
            "Checking PeerParty…"
        );
        assert_eq!(
            peer_party_progress_text(&progress(PeerPartyProgressPhase::Starting)),
            "Starting with PeerParty…"
        );
    });
}

#[test]
fn names_the_services_found_in_its_tooltip() {
    ui_test(async {
        assert_eq!(
            peer_party_title(&status(&["steamworks", "eos"])),
            "PeerParty: LAN play (Steamworks, Epic Online Services)"
        );
        assert_eq!(peer_party_title(&status(&[])), "PeerParty: LAN play");
    });
}

#[test]
fn counts_only_an_unfinished_progress_as_busy() {
    assert!(!peer_party_busy(None));
    assert!(!peer_party_busy(Some(&progress(
        PeerPartyProgressPhase::Done
    ))));
    assert!(!peer_party_busy(Some(&progress(
        PeerPartyProgressPhase::Failed
    ))));
    assert!(peer_party_busy(Some(&PeerPartyProgress {
        game_id: None,
        ..progress(PeerPartyProgressPhase::Downloading)
    })));
}

// describe('startPeerParty')

fn game() -> Game {
    install_queue_tests::game("steam:620", "Portal 2", json!({}))
}

fn set_up() -> Arc<TestApi> {
    let api = TestApi::provide();
    api.peer_party_session.always(|_| Ok(None));
    api.play_with_peer_party.always(|_| {
        Ok(
            serde_json::from_value(json!({ "ok": true, "startedAt": "2026-12-19T00:00:00.000Z" }))
                .expect("a launch result"),
        )
    });
    api
}

/// `navigator.getGamepads()` answers these from now on.
fn show_pads(ids: &[Option<&str>]) {
    let pads = ids
        .iter()
        .map(|id| {
            id.map(|id| GamepadSnapshot {
                id: id.to_string(),
                connected: true,
                ..Default::default()
            })
        })
        .collect();
    TEST_PADS.set(Some(pads));
}

/// What playWithPeerParty was called with last.
fn last_play(api: &TestApi) -> Option<(String, Option<PeerPartyPlayOptions>)> {
    api.play_with_peer_party.calls().pop()
}

fn played(
    mode: PeerPartyMode,
    pads: Option<i64>,
) -> Option<(String, Option<PeerPartyPlayOptions>)> {
    Some((
        "steam:620".into(),
        Some(PeerPartyPlayOptions { mode, pads }),
    ))
}

#[test]
fn asks_for_lan_play_or_split_screen_with_the_controllers_counted_once_each() {
    ui_test(async {
        let api = set_up();
        start_peer_party(&game(), None);
        settle().await;
        assert_eq!(last_play(&api), played(PeerPartyMode::Lan, None));
        show_pads(&[Some(DUALSENSE), Some(XINPUT), Some(XINPUT), None]);
        start_peer_party(&game(), Some(PeerPartyMode::Split));
        settle().await;
        assert_eq!(last_play(&api), played(PeerPartyMode::Split, Some(2)));
    });
}

#[test]
fn waits_for_a_controller_press_when_the_window_shows_no_pad_yet_then_counts_them() {
    ui_test(async {
        let api = set_up();
        show_pads(&[None, None]);
        start_peer_party(&game(), Some(PeerPartyMode::Split));
        start_peer_party(&game(), Some(PeerPartyMode::Split));
        advance(1000).await;
        assert_eq!(api.play_with_peer_party.count(), 0);
        // One press shows every pad (Chromium hides them all until then).
        show_pads(&[Some(XINPUT); 4]);
        advance(1000).await;
        assert_eq!(api.play_with_peer_party.count(), 1);
        assert_eq!(last_play(&api), played(PeerPartyMode::Split, Some(4)));
    });
}

#[test]
fn starts_with_no_controller_after_the_wait_when_none_is_pressed() {
    ui_test(async {
        let api = set_up();
        show_pads(&[]);
        start_peer_party(&game(), Some(PeerPartyMode::Split));
        advance(5000).await;
        assert_eq!(api.play_with_peer_party.count(), 0);
        advance(2000).await;
        assert_eq!(last_play(&api), played(PeerPartyMode::Split, Some(0)));
    });
}

#[test]
fn reads_a_session_from_before_split_screen_as_lan_play() {
    assert_eq!(session_mode(None), PeerPartySessionMode::Lan);
    assert_eq!(
        session_mode(Some(&PeerPartySession::default())),
        PeerPartySessionMode::Lan
    );
    assert_eq!(
        session_mode(Some(&PeerPartySession {
            mode: Some(PeerPartySessionMode::Split),
            ..Default::default()
        })),
        PeerPartySessionMode::Split
    );
}
