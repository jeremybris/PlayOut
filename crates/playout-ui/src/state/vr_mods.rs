//! VR mods as the core reports them: downloads in progress ('vr-mods:progress', by mod id; a finished one stays until
//! replaced, so its warning or error can be shown), and a counter bumped on 'vr-mods:changed' that views re-read
//! their data on. The port of state/vrMods.ts.
//!
//! Importing the module subscribed to both events: [`init`].

use std::cell::Cell;

use indexmap::IndexMap;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use playout_shared::vr_mods::{VrModProgress, VrModProgressPhase};

use crate::api_ctx;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

#[derive(Debug, Clone, Default)]
pub struct VrModsState {
    pub progress: Shared<IndexMap<String, VrModProgress>>,
    pub version: u64,
}

pub static VR_MODS_STORE: StoreApi<VrModsState> = create(VrModsState::default);

/// `useVrModsStore(selector)`.
pub fn use_vr_mods_store<S: PartialEq + 'static>(
    selector: impl Fn(&VrModsState) -> S + 'static,
) -> S {
    VR_MODS_STORE.use_select(selector)
}

/// What importing the module did: the core's two events go into the store. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: they live as long as the window.
    let _ = api_ctx::on(PlayOutEventName::VrModsProgress, |event| {
        let PlayOutEvent::VrModsProgress(progress) = event else {
            return;
        };
        VR_MODS_STORE.set_state(|s| {
            s.progress = s.progress.updated(|all| {
                all.insert(progress.id.clone(), progress.clone());
            });
        });
    });
    let _ = api_ctx::on(PlayOutEventName::VrModsChanged, |_event| {
        VR_MODS_STORE.set_state(|s| s.version += 1);
    });
}

/// Whether a mod's download is queued or running.
pub fn vr_mod_busy(progress: Option<&VrModProgress>) -> bool {
    progress.is_some_and(|progress| {
        !matches!(
            progress.phase,
            VrModProgressPhase::Done | VrModProgressPhase::Failed
        )
    })
}

/// Forget `id`'s last download report (after it was removed, so an old warning or error is not shown on it).
pub fn clear_vr_mod_progress(id: &str) {
    VR_MODS_STORE.set_state_if(|s| {
        if !s.progress.contains_key(id) {
            return false;
        }
        s.progress = s.progress.updated(|all| {
            all.shift_remove(id);
        });
        true
    });
}
