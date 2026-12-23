//! Keeps the main window's page while something on it must not be lost (the core's window_park): an editor with the
//! user's changes, a dialog that follows a move, an import or a scan, the home-button capture. The app does not unload a
//! held page; it parks it later if the window is still away when the last hold goes. The port of hooks/useParkHold.ts.

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};

use crate::api::client::api;
use crate::lib::overlay_page::is_overlay_page;
use crate::react::*;
use crate::rt;
use crate::window_local::WindowLocal;

static HOLDS: WindowLocal<Cell<usize>> = WindowLocal::new(|| Cell::new(0));
/// Holds outside components (a state module's own work), by name.
static NAMED: WindowLocal<RefCell<HashSet<String>>> =
    WindowLocal::new(|| RefCell::new(HashSet::new()));
static SENT: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// How a change is told to the core. A test puts its own here (what the mocked `api.setParkHold` was).
pub(super) static SET_PARK_HOLD: WindowLocal<Cell<fn(bool)>> =
    WindowLocal::new(|| Cell::new(set_park_hold));

/// Changes the core has not been told yet, oldest first, and whether a task is telling them.
static UNSENT: WindowLocal<RefCell<VecDeque<bool>>> =
    WindowLocal::new(|| RefCell::new(VecDeque::new()));
static SENDING: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// Never in the way of the page: a failure is only logged.
///
/// PORT-NOTE: one call after the other. Electron delivered the invokes in the order they were made; here each is a task
/// of its own on the backend runtime, where two could swap and leave a page that is held marked as free to unload.
fn set_park_hold(hold: bool) {
    UNSENT.with_mut(|unsent| unsent.push_back(hold));
    if SENDING.replace(true) {
        return;
    }
    rt::spawn_detached(async {
        while let Some(hold) = UNSENT.with_mut(|unsent| unsent.pop_front()) {
            if let Err(err) = api().set_park_hold(hold).await {
                tracing::warn!("[playout:park-hold] setParkHold failed: {err}");
            }
        }
        SENDING.set(false);
    });
}

fn send() {
    let hold = park_hold_count() > 0;
    if SENT.replace(hold) == hold {
        return;
    }
    let tell = SET_PARK_HOLD.get();
    tell(hold);
}

/// Hold the page while mounted (and `active`, default true). The overlay pages are never parked: nothing is sent there.
pub fn use_park_hold(active: Option<bool>) {
    use_effect_with(active.unwrap_or(true), |active| {
        if !*active || is_overlay_page() {
            return no_cleanup();
        }
        HOLDS.set(HOLDS.get() + 1);
        send();
        cleanup(|| {
            HOLDS.set(HOLDS.get().saturating_sub(1));
            send();
        })
    });
}

/// Hold the page (`on`) or let it go, under `key`, from outside a component. Never on the overlay pages.
pub fn set_park_hold_for(key: &str, on: bool) {
    if is_overlay_page() {
        return;
    }
    NAMED.with_mut(|named| {
        if on {
            named.insert(key.to_string());
        } else {
            named.remove(key);
        }
    });
    send();
}

/// Tests: how many holds are on now.
pub fn park_hold_count() -> usize {
    HOLDS.get() + NAMED.with_ref(HashSet::len)
}
