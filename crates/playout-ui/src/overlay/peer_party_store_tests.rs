//! The port of peerPartyStore.test.ts.

use playout_shared::peerparty::{
    PeerPartyInviteResult, PeerPartyInviteResultResult, PeerPartyOverlayStatus,
};
use serde_json::{json, Value};

use super::overlay_store_tests::api::TestApi;
use super::peer_party_store::{PEERPARTY_POLL_MS, PEER_PARTY_OVERLAY_STORE};
use crate::rt;
use crate::testing::{advance, settle, ui_test};

fn status(value: Value) -> PeerPartyOverlayStatus {
    serde_json::from_value(value).expect("a PeerPartyOverlayStatus")
}

fn game_a() -> PeerPartyOverlayStatus {
    status(json!({ "active": true, "gameTitle": "Game A", "lan": "on", "players": 3 }))
}

fn shown() -> Option<PeerPartyOverlayStatus> {
    PEER_PARTY_OVERLAY_STORE.with(|s| s.status.clone())
}

fn invite() -> Option<PeerPartyInviteResult> {
    PEER_PARTY_OVERLAY_STORE.with(|s| s.invite.clone())
}

#[test]
fn reads_on_open_and_every_5_s_while_the_tab_is_open_and_never_after() {
    ui_test(async {
        let api = TestApi::provide();
        let on = status(json!({ "active": true, "lan": "on", "players": 2 }));
        let answer = on.clone();
        api.peer_party_overlay.always(move |_| Ok(answer.clone()));
        let stop = PEER_PARTY_OVERLAY_STORE.watch();
        settle().await;
        assert_eq!(api.peer_party_overlay.count(), 1);
        assert_eq!(shown(), Some(on));
        advance(PEERPARTY_POLL_MS).await;
        assert_eq!(api.peer_party_overlay.count(), 2);
        stop();
        advance(PEERPARTY_POLL_MS * 10).await;
        assert_eq!(api.peer_party_overlay.count(), 2);
    });
}

#[test]
fn never_shows_the_last_open_status_when_the_tab_opens_again_nor_a_late_answer_after_it_closed() {
    ui_test(async {
        let api = TestApi::provide();
        api.peer_party_overlay.always(|_| Ok(game_a()));
        let stop_a = PEER_PARTY_OVERLAY_STORE.watch();
        settle().await;
        assert_eq!(
            shown().and_then(|status| status.game_title).as_deref(),
            Some("Game A")
        );
        // A read still in flight when the tab closes is dropped.
        let late = api.peer_party_overlay.answer_later();
        advance(PEERPARTY_POLL_MS).await;
        assert_eq!(api.peer_party_overlay.count(), 2);
        stop_a();
        assert_eq!(shown(), None);
        let _ = late.send(Ok(game_a()));
        settle().await;
        assert_eq!(shown(), None);
        // Opening again (even if the store was left with something) starts at "Checking PeerParty…".
        PEER_PARTY_OVERLAY_STORE
            .set_state(|s| s.status = Some(status(json!({ "active": false, "lan": "off" }))));
        let _never = api.peer_party_overlay.answer_later();
        let stop_b = PEER_PARTY_OVERLAY_STORE.watch();
        assert_eq!(shown(), None);
        stop_b();
    });
}

#[test]
fn keeps_the_invite_answer_one_invite_at_a_time_and_an_ipc_failure_as_an_error() {
    ui_test(async {
        let api = TestApi::provide();
        let inviting = || PEER_PARTY_OVERLAY_STORE.with(|s| s.inviting);
        let answer = api.peer_party_invite.answer_later();
        rt::spawn_detached(PEER_PARTY_OVERLAY_STORE.send_invite());
        rt::spawn_detached(PEER_PARTY_OVERLAY_STORE.send_invite());
        assert!(inviting());
        settle().await;
        assert_eq!(api.peer_party_invite.count(), 1);
        let sent = PeerPartyInviteResult {
            result: PeerPartyInviteResultResult::Sent,
            message: None,
        };
        let _ = answer.send(Ok(sent.clone()));
        settle().await;
        assert!(!inviting());
        assert_eq!(invite(), Some(sent));

        api.peer_party_invite.reject_once("ipc");
        PEER_PARTY_OVERLAY_STORE.send_invite().await;
        assert_eq!(
            invite(),
            Some(PeerPartyInviteResult {
                result: PeerPartyInviteResultResult::Error,
                message: Some("The invite could not be sent".to_string()),
            })
        );
        // Opening the tab again starts without the old answer.
        api.peer_party_overlay
            .always(|_| Ok(status(json!({ "active": false, "lan": "off" }))));
        PEER_PARTY_OVERLAY_STORE.watch()();
        assert_eq!(invite(), None);
    });
}
