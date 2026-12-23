//! The main window's place while its page is parked (the core's window park): the open pages and the Library's search
//! are pushed to the core (kept in its memory only) as they change, and opened again when the page loads back. The
//! Library's tab, card and scroll are saved in settings.ui already (state/library_tabs.rs). The port of
//! state/parkResume.ts.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use playout_shared::types::{ParkResumeModal, ParkResumeState};

use super::ui::{LibraryFiltersPatch, Modal, OpenModal, UI_STORE};
use crate::api::client::api;
use crate::lib::log::{create_log, Log};
use crate::lib::overlay_page::is_overlay_page;
use crate::lib::run_flags::mark_shown_this_run;
use crate::react::{noop_unsubscribe, Unsubscribe};
use crate::rt::{self, Timer};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("park-resume");

/// How often at most the place is sent to the core.
pub const RESUME_PUSH_MS: u64 = 300;

/// The open pages that can be opened again from their ids (dialogs and questions are not: they are of their moment).
pub fn resume_modals_of(modals: &[OpenModal]) -> Vec<ParkResumeModal> {
    let filled = |id: &Option<String>| id.clone().filter(|id| !id.is_empty());
    modals
        .iter()
        .filter_map(|m| match &m.modal {
            Modal::Detail { game_id } => Some(ParkResumeModal::Detail {
                game_id: game_id.clone(),
            }),
            Modal::Settings { section } => Some(ParkResumeModal::Settings {
                section: filled(section),
            }),
            Modal::Recomp {
                game_id, recomp_id, ..
            } => Some(ParkResumeModal::Recomp {
                game_id: game_id.clone(),
                recomp_id: filled(recomp_id),
            }),
            Modal::RecompBrowser => Some(ParkResumeModal::RecompBrowser),
            Modal::VrBrowser => Some(ParkResumeModal::VrBrowser),
            Modal::Quickpanel { .. } => Some(ParkResumeModal::Quickpanel),
            _ => None,
        })
        .collect()
}

/// The place as the core keeps it. `query`: the Library's search text.
pub fn resume_state_of(modals: &[OpenModal], query: &str) -> ParkResumeState {
    ParkResumeState {
        modals: resume_modals_of(modals),
        search: query.to_string(),
    }
}

static STARTED: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// What a running sync keeps between two sends.
#[derive(Default)]
struct Sync {
    /// The place sent last.
    sent: RefCell<Option<ParkResumeState>>,
    timer: Cell<Option<Timer>>,
}

impl Sync {
    /// Send the place in RESUME_PUSH_MS, unless a send is due already.
    fn schedule(self: &Rc<Self>) {
        if self.timer.get().is_some() {
            return;
        }
        let sync = self.clone();
        self.timer
            .set(Some(rt::set_timeout(RESUME_PUSH_MS, move || sync.push())));
    }

    fn push(&self) {
        self.timer.set(None);
        let next = UI_STORE.with(|s| resume_state_of(&s.modals, &s.library.query));
        if self.sent.borrow().as_ref() == Some(&next) {
            return;
        }
        self.sent.replace(Some(next.clone()));
        rt::spawn_detached(async move {
            if let Err(err) = api().set_park_resume_state(next).await {
                LOG.warn(format_args!("setParkResumeState failed: {err}"));
            }
        });
    }
}

/// Send the place to the core now and whenever it changes (at most every RESUME_PUSH_MS). The main window only; once.
/// Started only once the saved place was taken ([`resume_parked_place`]): an earlier send would replace it.
pub fn start_park_resume_sync() -> Unsubscribe {
    if STARTED.get() || is_overlay_page() {
        return noop_unsubscribe();
    }
    STARTED.set(true);
    let sync = Rc::new(Sync::default());
    // The place as it is now (opened again from the core's copy, or changed before the sync started) is the core's
    // from here.
    sync.schedule();
    let off = UI_STORE.subscribe({
        let sync = sync.clone();
        move |s, before| {
            if s.modals == before.modals && s.library.query == before.library.query {
                return;
            }
            sync.schedule();
        }
    });
    Box::new(move || {
        off();
        rt::clear_timeout(sync.timer.take());
        STARTED.set(false);
    })
}

/// Open the pages of a return from parking again, over the restored Library tab, and put its search back.
pub fn apply_park_resume_state(state: Option<ParkResumeState>) {
    let Some(state) = state else {
        return;
    };
    if !state.search.is_empty() {
        UI_STORE.set_library_filters(LibraryFiltersPatch {
            query: Some(state.search),
            ..Default::default()
        });
    }
    for modal in state.modals {
        UI_STORE.open_modal(match modal {
            ParkResumeModal::Detail { game_id } => Modal::Detail { game_id },
            ParkResumeModal::Settings { section } => Modal::Settings { section },
            ParkResumeModal::Recomp { game_id, recomp_id } => Modal::Recomp {
                game_id,
                focus: None,
                recomp_id,
            },
            ParkResumeModal::RecompBrowser => Modal::RecompBrowser,
            ParkResumeModal::VrBrowser => Modal::VrBrowser,
            ParkResumeModal::Quickpanel => Modal::Quickpanel { focus: None },
        });
    }
}

/// After a return from parking: take the saved place from the core, open it again, and only then start keeping it
/// current in the core (a page opened while the place was still being loaded must not replace it). Returns the stop.
pub fn resume_parked_place() -> Unsubscribe {
    let stopped = Rc::new(Cell::new(false));
    let stop_sync: Rc<RefCell<Option<Unsubscribe>>> = Rc::default();
    rt::spawn_detached({
        let stopped = stopped.clone();
        let stop_sync = stop_sync.clone();
        async move {
            match api().take_park_resume_state().await {
                Ok(state) => {
                    if !stopped.get() {
                        apply_park_resume_state(state);
                    }
                }
                Err(err) => LOG.warn(format_args!("takeParkResumeState failed: {err}")),
            }
            if !stopped.get() {
                stop_sync.replace(Some(start_park_resume_sync()));
            }
        }
    });
    Box::new(move || {
        stopped.set(true);
        let stop = stop_sync.borrow_mut().take();
        if let Some(stop) = stop {
            stop();
        }
    })
}

/// A once-a-run question (the first-start host offer, the Emulation folder offer) counts as asked only once the user
/// answered or closed it: `key` is marked for the run (lib/run_flags.rs) when the modal `id` leaves the stack. A park
/// that unloads the page with it still open marks nothing, so the return asks again.
pub fn mark_shown_when_closed(id: i64, key: &str) {
    let off: Rc<RefCell<Option<Unsubscribe>>> = Rc::default();
    let key = key.to_string();
    let stop = UI_STORE.subscribe({
        let off = off.clone();
        move |s, _| {
            if s.modals.iter().any(|m| m.id == id) {
                return;
            }
            let stop = off.borrow_mut().take();
            if let Some(stop) = stop {
                stop();
            }
            mark_shown_this_run(&key);
        }
    });
    off.replace(Some(stop));
}
