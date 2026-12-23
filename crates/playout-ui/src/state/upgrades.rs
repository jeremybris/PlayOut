//! The Upgrade menu's live progress (the core's upgrades emit 'upgrades:progress'): what is running for which game, and
//! a toast when an upgrade finishes or fails, whether or not its menu is still open. The port of state/upgrades.ts.

use std::cell::Cell;

use indexmap::IndexMap;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use playout_shared::upgrades::{UpgradeProgress, UpgradeProgressState};

use super::ui::{show_event_toast, EventToast, ToastKind};
use crate::api_ctx;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

#[derive(Debug, Clone, Default)]
pub struct UpgradesState {
    /// The latest progress per game (kept after it ends, so a reopened menu shows the outcome line).
    pub progress: Shared<IndexMap<String, UpgradeProgress>>,
}

pub static UPGRADES_STORE: StoreApi<UpgradesState> = create(UpgradesState::default);

/// `useUpgradesStore(selector)`.
pub fn use_upgrades_store<S: PartialEq + 'static>(
    selector: impl Fn(&UpgradesState) -> S + 'static,
) -> S {
    UPGRADES_STORE.use_select(selector)
}

/// Listen once for the window's lifetime; later calls do nothing.
pub fn start_upgrade_progress() {
    static STARTED: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if STARTED.replace(true) {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::UpgradesProgress, |event| {
        let PlayOutEvent::UpgradesProgress(progress) = event else {
            return;
        };
        UPGRADES_STORE.set_state(|s| {
            s.progress = s.progress.updated(|all| {
                all.insert(progress.game_id.clone(), progress.clone());
            });
        });
        show_event_toast(upgrade_toast(progress));
    });
}

/// An upgrade that finished or failed.
pub fn upgrade_toast(progress: &UpgradeProgress) -> Option<EventToast> {
    let kind = match progress.state {
        UpgradeProgressState::Done => ToastKind::Success,
        UpgradeProgressState::Failed => ToastKind::Error,
        UpgradeProgressState::Running => return None,
    };
    Some(EventToast {
        text: progress.message.clone(),
        kind: Some(kind),
        duration_ms: None,
    })
}

/// Hook: the game's latest upgrade progress, if any.
pub fn use_upgrade_progress(game_id: &str) -> Option<UpgradeProgress> {
    let game_id = game_id.to_string();
    use_upgrades_store(move |s| s.progress.get(&game_id).cloned())
}
