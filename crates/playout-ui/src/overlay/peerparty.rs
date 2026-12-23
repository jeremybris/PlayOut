//! The PeerParty tab's words (docs/home-overlay.md, "PeerParty"): pure, so they are tested without a component. Each is
//! read in the current language at the call. The port of overlay/peerparty.ts.

use playout_shared::peerparty::{
    PeerPartyInviteResult, PeerPartyInviteResultResult, PeerPartyOverlayStatus,
    PeerPartyOverlayStatusLan,
};
use playout_shared::translate_vars;

use crate::i18n::{t, tv};

/// Whether LAN play is on, in a few words.
pub fn lan_word(lan: PeerPartyOverlayStatusLan) -> String {
    match lan {
        PeerPartyOverlayStatusLan::On => t("overlay.peerParty.lan.on"),
        PeerPartyOverlayStatusLan::Starting => t("overlay.peerParty.lan.starting"),
        PeerPartyOverlayStatusLan::Off => t("overlay.peerParty.lan.off"),
    }
}

/// "Players of this game on your network: 2", or None when PeerParty's files gave no count (or LAN play is not on).
pub fn players_text(status: &PeerPartyOverlayStatus) -> Option<String> {
    let players = status.players.filter(|players| *players >= 1)?;
    (status.lan == PeerPartyOverlayStatusLan::On).then(|| {
        tv(
            "overlay.peerParty.players",
            translate_vars! { "count" => players },
        )
    })
}

/// What the tab says after "Invite everyone on the LAN".
pub fn invite_text(result: &PeerPartyInviteResult) -> String {
    match result.result {
        PeerPartyInviteResultResult::Sent => t("overlay.peerParty.inviteSent"),
        PeerPartyInviteResultResult::None => t("overlay.peerParty.inviteNone"),
        PeerPartyInviteResultResult::Error => result
            .message
            .clone()
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| t("overlay.peerParty.inviteFailed")),
    }
}

/// What PeerParty cannot do yet (it shares no list of players).
pub fn peer_party_limits_note() -> String {
    t("overlay.peerParty.limitsNote")
}

/// "Split-screen: 3 players on this PC" (a split-screen session), or the words without a count when it is not known.
pub fn split_players_text(status: &PeerPartyOverlayStatus) -> String {
    match status.split_players {
        Some(players) if players > 0 => tv(
            "overlay.peerParty.splitPlayers",
            translate_vars! { "count" => players },
        ),
        _ => t("overlay.peerParty.split"),
    }
}

/// PeerParty's own split-screen keys, as the tab lists them.
pub fn split_keys() -> Vec<String> {
    vec![
        t("overlay.peerParty.splitKeys.move"),
        t("overlay.peerParty.splitKeys.layout"),
        t("overlay.peerParty.splitKeys.shell"),
    ]
}
