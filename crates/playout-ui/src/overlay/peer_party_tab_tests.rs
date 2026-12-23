//! The port of PeerPartyTab.test.tsx. The tab is read right after its first render, before its effects run (what the
//! original's server render showed), so the store keeps what the test put in it.

/// The components' headless tree reader; `components` keeps it to itself, so it is compiled here a second time.
#[path = "../components/console_icon_tests/page.rs"]
#[allow(dead_code)]
mod page;

use dioxus::prelude::*;
use playout_shared::peerparty::{PeerPartyInviteResult, PeerPartyOverlayStatus};
use regex::Regex;
use serde_json::{json, Value};

use super::peer_party_store::PEER_PARTY_OVERLAY_STORE;
use super::peer_party_tab::PeerPartyTab;
use super::peerparty::{invite_text, players_text};
use page::{page_test, El, Page};

fn status(value: Value) -> PeerPartyOverlayStatus {
    serde_json::from_value(value).expect("a PeerPartyOverlayStatus")
}

fn invite(value: Value) -> PeerPartyInviteResult {
    serde_json::from_value(value).expect("a PeerPartyInviteResult")
}

fn on() -> Value {
    json!({ "active": true, "gameTitle": "Spelunky 2", "lan": "on", "players": 2 })
}

fn tab_with(value: Option<Value>, inviting: bool, answer: Option<PeerPartyInviteResult>) -> El {
    let mut page = Page::new(|| rsx! { PeerPartyTab {} });
    page.run(|| {
        PEER_PARTY_OVERLAY_STORE.set_state(|s| {
            s.status = value.map(status);
            s.inviting = inviting;
            s.invite = answer;
        });
    });
    page.render();
    page.host()
}

fn tab(value: Value) -> El {
    tab_with(Some(value), false, None)
}

#[track_caller]
fn assert_says(tab: &El, text: &str) {
    assert!(tab.text().contains(text), "{:?} in {:?}", text, tab.text());
}

#[track_caller]
fn assert_does_not_say(tab: &El, text: &str) {
    assert!(!tab.text().contains(text), "{:?} in {:?}", text, tab.text());
}

#[test]
fn shows_lan_play_the_players_and_the_invite_the_panel_header_names_peerparty_and_the_game() {
    page_test(async {
        let tab = tab(on());
        assert!(tab.first(|el| el.tag == "h3").is_none());
        assert!(tab.class("ov-peerparty__status--on").is_some());
        assert_says(&tab, "LAN play is on");
        assert_says(&tab, "Players of this game on your network: 2");
        assert_says(&tab, "Invite everyone on the LAN");
        assert_says(
            &tab,
            "Player names and invites to one player need a newer PeerParty.",
        );
        // No names, no addresses: only the count.
        let address = Regex::new(r"\d+\.\d+\.\d+\.\d+").expect("a pattern");
        assert!(!address.is_match(&tab.text()));
    });
}

#[test]
fn says_starting_and_lan_play_is_off_without_a_count() {
    page_test(async {
        let starting = tab(json!({ "active": true, "gameTitle": "Spelunky 2", "lan": "starting" }));
        assert_says(&starting, "Starting…");
        assert_does_not_say(&starting, "Players of this game");
        let off = tab(json!({
            "active": true, "gameTitle": "Spelunky 2", "lan": "off", "players": 3
        }));
        assert_says(&off, "LAN play is off");
        assert_does_not_say(&off, "Players of this game");
        assert_says(&off, "Invite everyone on the LAN");
    });
}

#[test]
fn shows_the_count_only_when_peerparty_gave_one() {
    page_test(async {
        let tab = tab(json!({ "active": true, "gameTitle": "X", "lan": "on" }));
        assert_does_not_say(&tab, "Players of this game");
    });
}

#[test]
fn says_what_the_invite_did() {
    page_test(async {
        let answered = |answer: Value| tab_with(Some(on()), false, Some(invite(answer)));
        assert_says(&answered(json!({ "result": "sent" })), "Invite sent");
        assert_says(
            &answered(json!({ "result": "none" })),
            "No PeerParty game took the invite",
        );
        assert_says(
            &answered(json!({ "result": "error", "message": "Access is denied" })),
            "Access is denied",
        );
        let inviting = tab_with(Some(on()), true, None);
        assert_says(&inviting, "Inviting…");
        assert!(inviting
            .first(|el| el.attr("aria-disabled") == Some("true"))
            .is_some());
    });
}

#[test]
fn shows_the_loading_and_no_session_states() {
    page_test(async {
        assert_says(&tab_with(None, false, None), "Checking PeerParty…");
        let none = tab(json!({ "active": false, "lan": "off" }));
        assert_says(&none, "No game runs through PeerParty now.");
        assert_does_not_say(&none, "Invite everyone");
    });
}

#[test]
fn shows_a_split_screen_sessions_players_and_peerpartys_keys_with_no_lan_state_or_invite() {
    page_test(async {
        let split = tab(json!({
            "active": true,
            "gameTitle": "Spelunky 2",
            "lan": "off",
            "mode": "split",
            "splitPlayers": 3
        }));
        assert_says(&split, "Split-screen: 3 players on this PC");
        assert_says(&split, "Ctrl+Alt+L");
        assert_says(&split, "Shift+Tab");
        assert_does_not_say(&split, "LAN play is off");
        assert_does_not_say(&split, "Invite everyone");
        let uncounted = tab(json!({ "active": true, "lan": "off", "mode": "split" }));
        assert_says(&uncounted, "Split-screen on this PC");
    });
}

#[test]
fn has_the_words_for_each_answer() {
    assert_eq!(
        players_text(&status(on())).as_deref(),
        Some("Players of this game on your network: 2")
    );
    let nobody = PeerPartyOverlayStatus {
        players: Some(0),
        ..status(on())
    };
    assert_eq!(players_text(&nobody), None);
    assert_eq!(
        invite_text(&invite(json!({ "result": "error" }))),
        "The invite could not be sent"
    );
}
