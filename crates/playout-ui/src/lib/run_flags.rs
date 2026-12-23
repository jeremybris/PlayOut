//! Once-a-run prompts and toasts (the first-start host offer, the Emulation folder offer, the IGDB refusal) and the
//! questions closed with Not now for the run (state/recomp_image.rs) survive the main window's page loading again:
//! after a return from parking (the core's window park, the page loads with ?resume=1), a reload by hand or after a
//! crash. The flags live in the window's session storage, which outlives its page loads, and in memory where it is
//! not available. The port of lib/runFlags.ts.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use parking_lot::Mutex;
use serde_json::Value;

use crate::page;
use crate::window_local::WindowLocal;

const PREFIX: &str = "playout.once.";

static MEMORY: WindowLocal<RefCell<HashSet<String>>> =
    WindowLocal::new(|| RefCell::new(HashSet::new()));

/// This page was loaded by a return from parking (the core loads it with ?resume=1).
pub fn is_resumed_load() -> bool {
    page::search_param("resume").as_deref() == Some("1")
}

/// The part of the browser's `Storage` the flags use.
pub trait SessionStorage {
    fn get_item(&self, key: &str) -> Option<String>;
    fn set_item(&self, key: &str, value: &str);
    fn remove_item(&self, key: &str);
}

/// `sessionStorage`: strings by key, kept for one kind of window as long as PlayOut runs.
///
/// PORT-NOTE: a process-wide map, not a `WindowLocal` like all other UI state, on purpose: a page that loads again is
/// a new `VirtualDom` with new window-locals, and what is kept here must still be there. Each kind of window has its
/// own keys, as each Electron window had its own storage.
struct RunStorage {
    window: &'static str,
}

static KEPT: Mutex<BTreeMap<(&'static str, String), String>> = Mutex::new(BTreeMap::new());

impl SessionStorage for RunStorage {
    fn get_item(&self, key: &str) -> Option<String> {
        KEPT.lock().get(&(self.window, key.to_string())).cloned()
    }

    fn set_item(&self, key: &str, value: &str) {
        KEPT.lock()
            .insert((self.window, key.to_string()), value.to_string());
    }

    fn remove_item(&self, key: &str) {
        KEPT.lock().remove(&(self.window, key.to_string()));
    }
}

/// Which of PlayOut's windows this is: the main one, the home overlay's or the in-game overlay's.
fn window_kind() -> &'static str {
    let is_on = |name: &str| page::search_param(name).as_deref() == Some("1");
    match (is_on("overlay"), is_on("ingame")) {
        (true, true) => "ingame-overlay",
        (true, false) => "overlay",
        (false, _) => "main",
    }
}

/// `None` in unit tests until one is given (`set_session_storage`): they ran without a browser's storage too, and
/// must not see each other's flags.
static STORAGE: WindowLocal<RefCell<Option<Rc<dyn SessionStorage>>>> = WindowLocal::new(|| {
    let storage: Option<Rc<dyn SessionStorage>> = if cfg!(test) {
        None
    } else {
        Some(Rc::new(RunStorage {
            window: window_kind(),
        }))
    };
    RefCell::new(storage)
});

/// Tests: the storage of this window (`vi.stubGlobal('sessionStorage', ...)`).
#[cfg(test)]
pub fn set_session_storage(storage: Option<Rc<dyn SessionStorage>>) {
    STORAGE.set(storage);
}

/// Tests: the storage the app runs with, for one kind of window.
#[cfg(test)]
pub(super) fn run_storage(window: &'static str) -> Rc<dyn SessionStorage> {
    Rc::new(RunStorage { window })
}

fn storage() -> Option<Rc<dyn SessionStorage>> {
    STORAGE.cloned()
}

fn stored_key(key: &str) -> String {
    format!("{PREFIX}{key}")
}

/// Whether `key` was shown (or asked) already in this run of PlayOut.
pub fn shown_this_run(key: &str) -> bool {
    if MEMORY.with_ref(|memory| memory.contains(key)) {
        return true;
    }
    match storage() {
        Some(store) => store.get_item(&stored_key(key)).as_deref() == Some("1"),
        None => is_resumed_load(),
    }
}

/// Remember that `key` was shown in this run.
pub fn mark_shown_this_run(key: &str) {
    MEMORY.with_mut(|memory| memory.insert(key.to_string()));
    if let Some(store) = storage() {
        store.set_item(&stored_key(key), "1");
    }
}

static LISTS: WindowLocal<RefCell<HashMap<String, Vec<String>>>> =
    WindowLocal::new(|| RefCell::new(HashMap::new()));

/// A list kept for this run of PlayOut, like the flags (for example the questions closed with Not now): what
/// set_run_list last stored under `key`, also after the page loaded again; empty when nothing was stored.
pub fn run_list(key: &str) -> Vec<String> {
    if let Some(kept) = LISTS.with_ref(|lists| lists.get(key).cloned()) {
        return kept;
    }
    let parsed = storage()
        .and_then(|store| store.get_item(&stored_key(key)))
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    match parsed {
        Some(Value::Array(values)) => values
            .into_iter()
            .filter_map(|value| match value {
                Value::String(text) => Some(text),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Keep `values` under `key` for the rest of this run (see run_list).
pub fn set_run_list(key: &str, values: &[String]) {
    LISTS.with_mut(|lists| lists.insert(key.to_string(), values.to_vec()));
    if let Some(store) = storage() {
        store.set_item(&stored_key(key), &Value::from(values.to_vec()).to_string());
    }
}

/// Tests: forget every flag and list.
pub fn reset_run_flags() {
    let store = storage();
    let flags = MEMORY.take();
    let lists = LISTS.take();
    for key in flags.iter().chain(lists.keys()) {
        if let Some(store) = &store {
            store.remove_item(&stored_key(key));
        }
    }
}
