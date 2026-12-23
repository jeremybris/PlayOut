//! The PeerParty tab's status and its last invite (docs/home-overlay.md, "PeerParty"). Nothing is read unless the tab
//! is open: `watch` runs only while it is mounted. The port of overlay/peerPartyStore.ts.

use std::cell::Cell;
use std::future::Future;

use playout_shared::peerparty::{
    PeerPartyInviteResult, PeerPartyInviteResultResult, PeerPartyOverlayStatus,
};

use crate::api::client::api;
use crate::i18n::t;
use crate::lib::log::{create_log, Log};
use crate::react::Unsubscribe;
use crate::rt;
use crate::store::{create, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("overlay-peerparty");

/// How often the open PeerParty tab reads the LAN status and the player count again.
pub const PEERPARTY_POLL_MS: u64 = 5000;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PeerPartyStoreState {
    pub status: Option<PeerPartyOverlayStatus>,
    /// An invite is waiting for its answer.
    pub inviting: bool,
    /// The last invite's answer, shown under the button until the tab is opened again.
    pub invite: Option<PeerPartyInviteResult>,
}

/// Each read's number: only the newest one's answer is kept.
static CALLS: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));

fn next_call() -> u64 {
    let call = CALLS.get() + 1;
    CALLS.set(call);
    call
}

/// `usePeerPartyOverlayStore`.
pub static PEER_PARTY_OVERLAY_STORE: StoreApi<PeerPartyStoreState> =
    create(PeerPartyStoreState::default);

/// `usePeerPartyOverlayStore(selector)`.
pub fn use_peer_party_overlay_store<S: PartialEq + 'static>(
    selector: impl Fn(&PeerPartyStoreState) -> S + 'static,
) -> S {
    PEER_PARTY_OVERLAY_STORE.use_select(selector)
}

// `refresh` and `send_invite` are not `async fn`s: like the originals they do their first, synchronous part when they
// are called (the read's number, the `inviting` flag), not when the answer is first awaited.
impl StoreApi<PeerPartyStoreState> {
    /// Read the status now.
    pub fn refresh(&'static self) -> impl Future<Output = ()> + 'static {
        let call = next_call();
        async move {
            match api().peer_party_overlay().await {
                Ok(status) => {
                    if call == CALLS.get() {
                        self.set_state(|s| s.status = Some(status));
                    }
                }
                // The status shown stays; the next tick tries again.
                Err(err) => LOG.error(format_args!("peerPartyOverlay failed: {err}")),
            }
        }
    }

    /// Read now and every PEERPARTY_POLL_MS until the returned stop is called (the tab unmounting).
    pub fn watch(&'static self) -> Unsubscribe {
        // A new open starts at "Checking PeerParty…", never with the last open's game, LAN state or count.
        self.set_state(|s| {
            s.invite = None;
            s.status = None;
        });
        rt::spawn_detached(self.refresh());
        let timer = rt::set_interval(PEERPARTY_POLL_MS, move || {
            rt::spawn_detached(self.refresh());
        });
        Box::new(move || {
            rt::clear_interval(timer);
            // Cleared on close too, so the next open's first paint (before its watch runs) shows nothing old, and a
            // read still in flight cannot land after it.
            next_call();
            self.set_state(|s| s.status = None);
        })
    }

    /// "Invite everyone on the LAN".
    pub fn send_invite(&'static self) -> impl Future<Output = ()> + 'static {
        let busy = self.with(|s| s.inviting);
        if !busy {
            self.set_state(|s| {
                s.inviting = true;
                s.invite = None;
            });
        }
        async move {
            if busy {
                return;
            }
            let invite = match api().peer_party_invite().await {
                Ok(invite) => invite,
                Err(err) => {
                    LOG.error(format_args!("peerPartyInvite failed: {err}"));
                    PeerPartyInviteResult {
                        result: PeerPartyInviteResultResult::Error,
                        message: Some(t("overlay.peerParty.inviteFailed")),
                    }
                }
            };
            self.set_state(|s| {
                s.invite = Some(invite);
                s.inviting = false;
            });
        }
    }
}
