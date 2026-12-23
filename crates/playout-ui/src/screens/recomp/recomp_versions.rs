//! The releases of a recompilation and Back to latest, for version_manager.rs (the Recompilation page and Settings ›
//! Recompilations). The port of recompVersions.ts.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::api::ApiError;
use playout_shared::recomp::{RecompEntry, RecompRelease};
use playout_shared::translate_vars;

use crate::api::client::api;
use crate::i18n::tv;
use crate::lib::log::{create_log, Log};
use crate::react::{cleanup, no_cleanup, use_effect_with, use_unmount};
use crate::rt;
use crate::state::ui::{ToastKind, UI_STORE};
use crate::store::Shared;

const LOG: Log = create_log("recomp");

/// Reports a failed call: what failed, the words when the error has none, and the error.
///
/// PORT-NOTE: the original was curried, `(what, fallback) => (err) => void`, to fit `.catch(..)`; here the three go in
/// one call: `fail.call("setRecompVersion", &fallback, &err)`. It is an `Rc` rather than a Dioxus `Callback` because
/// the calls it reports on outlive the component that made it (a `Callback` of an unmounted component panics): it must
/// not touch signals. Compared by identity: make it once, with `use_hook`.
#[derive(Clone)]
pub struct FailHandler(Rc<dyn Fn(&str, &str, &ApiError)>);

impl FailHandler {
    pub fn new(report: impl Fn(&str, &str, &ApiError) + 'static) -> Self {
        Self(Rc::new(report))
    }

    pub fn call(&self, what: &str, fallback: &str, err: &ApiError) {
        (self.0)(what, fallback, err);
    }
}

impl PartialEq for FailHandler {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// `Pick<RecompEntry, 'id' | 'name' | 'repoUrl'>`: `Entry::from(&entry)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub repo_url: String,
}

impl From<&RecompEntry> for Entry {
    fn from(entry: &RecompEntry) -> Self {
        Self {
            id: entry.id.clone(),
            name: entry.name.clone(),
            repo_url: entry.repo_url.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReleasesState {
    Loading,
    Error,
    Ready { value: Shared<Vec<RecompRelease>> },
}

/// What [`use_recomp_releases`] returns.
#[derive(Clone, PartialEq)]
pub struct RecompReleases {
    pub releases: ReleasesState,
    pub retry: Callback<()>,
}

/// The project's releases (newest first), read while `enabled`; `retry` reads them again after a failure.
pub fn use_recomp_releases(id: &str, enabled: bool) -> RecompReleases {
    let mut releases = use_signal(|| ReleasesState::Loading);
    let mut tick = use_signal(|| 0_u32);
    use_effect_with(
        (id.to_string(), enabled, tick()),
        move |(id, enabled, _tick)| {
            if !*enabled {
                return no_cleanup();
            }
            let id = id.clone();
            // Not Dioxus' `spawn`: an effect runs outside any scope, where that one panics. The cleanup cancels it.
            let task = rt::spawn_detached(async move {
                match api().get_recomp_releases(&id).await {
                    Ok(list) => releases.set(ReleasesState::Ready {
                        value: Shared::new(list),
                    }),
                    Err(err) => {
                        LOG.warn(format_args!("getRecompReleases failed: {err}"));
                        releases.set(ReleasesState::Error);
                    }
                }
            });
            cleanup(move || task.cancel())
        },
    );
    let retry = use_callback(move |_: ()| {
        releases.set(ReleasesState::Loading);
        tick += 1;
    });
    RecompReleases {
        releases: releases(),
        retry,
    }
}

/// Back to latest: install the newest release, and the pin goes.
///
/// PORT-NOTE: no `toast` parameter; the store's action is there for everyone.
pub fn back_to_latest(entry: &Entry, fail: &FailHandler) {
    let entry = entry.clone();
    let fail = fail.clone();
    // The words of a failure are in the language of the press, as in the original.
    let failed = tv(
        "recomp.version.updateFailed",
        translate_vars! { "name" => &entry.name },
    );
    rt::spawn_detached(async move {
        match api().set_recomp_version(&entry.id, None).await {
            Ok(()) => {
                let text = tv(
                    "recomp.version.installingLatest",
                    translate_vars! { "name" => &entry.name },
                );
                UI_STORE.toast(&text, Some(ToastKind::Info), None);
            }
            Err(err) => fail.call("setRecompVersion", &failed, &err),
        }
    });
}

/// Whether the component that made it (with [`use_alive`]) is mounted.
///
/// Not in the original: its promises outlived their component, where React ignored a `setState` or a prop call. Here a
/// signal or a handler of an unmounted component is gone, and using it panics, so the detached tasks of the page and
/// its dialogs ask first.
#[derive(Clone)]
pub(super) struct Alive(Rc<Cell<bool>>);

impl Alive {
    pub(super) fn get(&self) -> bool {
        self.0.get()
    }

    /// `setState(value)`: nothing once the component is gone.
    pub(super) fn set<T: 'static>(&self, mut signal: Signal<T>, value: T) {
        if self.get() {
            signal.set(value);
        }
    }

    /// `setState((prev) => next)`: nothing once the component is gone.
    pub(super) fn update<T: 'static>(&self, mut signal: Signal<T>, change: impl FnOnce(&mut T)) {
        if self.get() {
            signal.with_mut(change);
        }
    }
}

impl PartialEq for Alive {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

pub(super) fn use_alive() -> Alive {
    let alive = use_hook(|| Alive(Rc::new(Cell::new(true))));
    use_unmount({
        let alive = alive.clone();
        move || alive.0.set(false)
    });
    alive
}
