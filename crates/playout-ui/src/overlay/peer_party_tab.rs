//! The overlay's PeerParty tab: the port of overlay/PeerPartyTab.tsx.

use dioxus::prelude::*;
use playout_shared::peerparty::PeerPartyMode;

use super::peer_party_store::{use_peer_party_overlay_store, PEER_PARTY_OVERLAY_STORE};
use super::peerparty::{
    invite_text, lan_word, peer_party_limits_note, players_text, split_keys, split_players_text,
};
use crate::components::button::{Button, ButtonVariant};
use crate::cx;
use crate::i18n::use_t;
use crate::icons::Send as SendIcon;
use crate::react::use_mount;
use crate::rt;

/// PeerParty tab (docs/home-overlay.md, "PeerParty"), in Friends' place while the game under the overlay runs through
/// PeerParty: whether LAN play is on, how many players of the game PeerParty sees on the network, and one invite to all
/// of them. PeerParty shares no list of players, so there are no names and no invite to one player. A split-screen
/// session shows how many players share this PC and PeerParty's own keys instead (no LAN state, no invite). Read when
/// the tab opens and every 5 s while it stays open, never otherwise.
#[component]
pub fn PeerPartyTab() -> Element {
    let status = use_peer_party_overlay_store(|s| s.status.clone());
    let inviting = use_peer_party_overlay_store(|s| s.inviting);
    let invite = use_peer_party_overlay_store(|s| s.invite.clone());
    let t = use_t();
    use_mount(|| PEER_PARTY_OVERLAY_STORE.watch());

    let Some(status) = status else {
        return rsx! {
            p { class: "ov-hint", {t.t("overlay.peerParty.checking")} }
        };
    };
    if !status.active {
        return rsx! {
            p { class: "ov-hint", {t.t("overlay.peerParty.noGame")} }
        };
    }

    if status.mode == Some(PeerPartyMode::Split) {
        return rsx! {
            div { class: "ov-peerparty ov-peerparty--split",
                p { class: "ov-peerparty__status ov-peerparty__status--on",
                    span { class: "ov-peerparty__dot", aria_hidden: "true" }
                    {split_players_text(&status)}
                }
                ul { class: "ov-peerparty__keys",
                    for line in split_keys() {
                        li { key: "{line}", "{line}" }
                    }
                }
                p { class: "ov-hint", {t.t("overlay.peerParty.splitClose")} }
            }
        };
    }

    let invite_label = if inviting {
        t.t("overlay.peerParty.inviting")
    } else {
        t.t("overlay.peerParty.invite")
    };
    rsx! {
        div { class: "ov-peerparty",
            // No heading of its own: the panel header above already says PeerParty and the game.
            p {
                class: cx!(
                    "ov-peerparty__status",
                    format!("ov-peerparty__status--{}", status.lan.as_str())
                ),
                span { class: "ov-peerparty__dot", aria_hidden: "true" }
                {lan_word(status.lan)}
            }
            if let Some(players) = players_text(&status) {
                p { class: "ov-peerparty__players", "{players}" }
            }
            div { class: "ov-peerparty__actions",
                Button {
                    focus_key: "overlay:peerparty:invite",
                    variant: ButtonVariant::Primary,
                    icon: rsx! { SendIcon {} },
                    aria_disabled: inviting.then_some(true),
                    on_press: move |_: ()| {
                        if !inviting {
                            rt::spawn_detached(PEER_PARTY_OVERLAY_STORE.send_invite());
                        }
                    },
                    "{invite_label}"
                }
                p {
                    class: cx!(
                        "ov-peerparty__result",
                        invite
                            .as_ref()
                            .map(|invite| format!("ov-peerparty__result--{}", invite.result.as_str()))
                    ),
                    role: "status",
                    aria_live: "polite",
                    if let Some(invite) = &invite {
                        {invite_text(invite)}
                    }
                }
            }
            p { class: "ov-hint", {peer_party_limits_note()} }
        }
    }
}
