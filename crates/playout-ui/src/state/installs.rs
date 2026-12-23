//! Background installs PlayOut tracks (ARCHITECTURE.md §4.8). The port of state/installs.ts.
//!
//! Importing the module subscribed to 'install:progress': [`init`].

use std::cell::Cell;

use indexmap::IndexMap;
use playout_shared::types::{InstallProgress, InstallState, PlayOutEvent, PlayOutEventName};

use crate::api::client::api;
use crate::api_ctx;
use crate::lib::log::{create_log, Log};
use crate::lib::streaming::ProgressView;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

pub use crate::lib::format::format_bytes;

const LOG: Log = create_log("installs");

/// Background installs PlayOut tracks (ARCHITECTURE.md §4.8): game id -> the latest InstallProgress. Filled by
/// get_installs() when the app loads (a reloaded renderer restores its bars) and by every 'install:progress'
/// event. A `done` install stays in the map until the library snapshot shows the game installed (the detail
/// panel shows a disabled Play meanwhile, never a second Install button); a `failed` one stays until the user
/// retries or stops tracking, so the panel can show the message and a Retry button. app.rs raises the done /
/// failed toasts.
#[derive(Debug, Clone, Default)]
pub struct InstallsState {
    pub installs: Shared<IndexMap<String, InstallProgress>>,
    pub loaded: bool,
}

pub static INSTALLS_STORE: StoreApi<InstallsState> = create(InstallsState::default);

/// `useInstallsStore(selector)`.
pub fn use_installs_store<S: PartialEq + 'static>(
    selector: impl Fn(&InstallsState) -> S + 'static,
) -> S {
    INSTALLS_STORE.use_select(selector)
}

impl StoreApi<InstallsState> {
    pub async fn refresh(&'static self) {
        match api().get_installs().await {
            Ok(list) => {
                let installs = list.into_iter().map(|p| (p.game_id.clone(), p)).collect();
                self.set_state(|s| {
                    s.installs = Shared::new(installs);
                    s.loaded = true;
                });
            }
            Err(err) => {
                LOG.error(format_args!("getInstalls failed: {err}"));
                self.set_state(|s| s.loaded = true);
            }
        }
    }

    /// Forget one install locally (after cancel_install_tracking, or when a failed one is retried).
    pub fn remove(&'static self, game_id: &str) {
        let state = self.get_state();
        if !state.installs.contains_key(game_id) {
            return;
        }
        let installs = state.installs.updated(|installs| {
            installs.shift_remove(game_id);
        });
        self.set_state(|s| s.installs = installs);
    }

    /// Drop the `done` entries whose game the library now reports installed (or no longer knows).
    pub fn prune_done(&'static self, installed: impl Fn(&str) -> Option<bool>) {
        let state = self.get_state();
        let gone: Vec<&String> = state
            .installs
            .iter()
            .filter(|(game_id, progress)| {
                progress.state == InstallState::Done && installed(game_id) != Some(false)
            })
            .map(|(game_id, _)| game_id)
            .collect();
        if gone.is_empty() {
            return;
        }
        let installs = state.installs.updated(|installs| {
            for game_id in gone {
                installs.shift_remove(game_id);
            }
        });
        self.set_state(|s| s.installs = installs);
    }
}

/// What importing the module did: every 'install:progress' goes into the store. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::InstallProgress, |event| {
        let PlayOutEvent::InstallProgress(progress) = event else {
            return;
        };
        let installs = INSTALLS_STORE.get_state().installs.updated(|installs| {
            installs.insert(progress.game_id.clone(), progress.clone());
        });
        INSTALLS_STORE.set_state(|s| s.installs = installs);
    });
}

/// Hook: the tracked install of one game, if any (re-renders only when that entry changes).
pub fn use_install_progress(game_id: Option<&str>) -> Option<InstallProgress> {
    let game_id = game_id.filter(|id| !id.is_empty()).map(str::to_string);
    use_installs_store(move |s| game_id.as_ref().and_then(|id| s.installs.get(id)).cloned())
}

/// The part of a progress entry [`install_percent`] and [`install_stalled`] read.
///
/// PORT-NOTE: `Pick<InstallProgress, 'percent' | 'state' | 'stalled'>`, which both a tracked install and the progress
/// block's view (lib/streaming.rs) are.
pub trait InstallProgressLike {
    fn state(&self) -> InstallState;
    fn percent(&self) -> Option<f64>;
    fn stalled(&self) -> Option<bool>;
}

impl InstallProgressLike for InstallProgress {
    fn state(&self) -> InstallState {
        self.state
    }
    fn percent(&self) -> Option<f64> {
        self.percent
    }
    fn stalled(&self) -> Option<bool> {
        self.stalled
    }
}

impl InstallProgressLike for ProgressView {
    fn state(&self) -> InstallState {
        self.state
    }
    fn percent(&self) -> Option<f64> {
        self.percent
    }
    fn stalled(&self) -> Option<bool> {
        self.stalled
    }
}

/// Percent 0-100 of a progress entry, or `None` when the bar is indeterminate.
pub fn install_percent<P: InstallProgressLike>(progress: Option<&P>) -> Option<f64> {
    let percent = progress?.percent().filter(|percent| percent.is_finite())?;
    Some(percent.clamp(0.0, 100.0))
}

/// True for a store install the store stopped moving for a while (the core sets `stalled` with its stalled_message,
/// "No progress from <Store> for 30 minutes; it may be paused there" in the user's language): it is not failed and
/// keeps its turn in the queue; the progress line shows that message in place of the bytes so the last percent does
/// not read as live progress.
pub fn install_stalled<P: InstallProgressLike>(progress: Option<&P>) -> bool {
    progress.is_some_and(|progress| {
        progress.state() != InstallState::Failed
            && progress.state() != InstallState::Done
            && progress.stalled() == Some(true)
    })
}
