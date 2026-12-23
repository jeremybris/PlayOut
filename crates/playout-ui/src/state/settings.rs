//! Settings store. `settings` is `None` until load() resolves; use current_settings() outside components when a value
//! is needed immediately (it falls back to the defaults). The port of state/settings.ts.
//!
//! Importing the module subscribed to 'settings:changed' and mirrored the animations switch on `<html>`: [`init`].

use std::cell::{Cell, RefCell};
use std::future::Future;

use playout_shared::defaults::default_settings;
use playout_shared::types::{PlayOutEvent, PlayOutEventName, Settings, SettingsPatch};

use super::ui::{ToastKind, UI_STORE};
use crate::api::client::api;
use crate::api_ctx;
use crate::dom::NodeRef;
use crate::i18n::t;
use crate::lib::log::{create_log, Log};
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("settings");

#[derive(Debug, Clone, Default)]
pub struct SettingsState {
    pub settings: Option<Shared<Settings>>,
    pub loaded: bool,
    /// load() failed: settings are the defaults, not what is saved (until a later load works).
    pub load_failed: bool,
    pub error: Option<String>,
}

/// Lay each patched section over the base settings (the SettingsPatch shape is one level deep).
pub fn merge_settings(base: &Settings, patch: &SettingsPatch) -> Settings {
    let mut next = base.clone();
    patch.apply_to(&mut next);
    next
}

pub static SETTINGS_STORE: StoreApi<SettingsState> = create(SettingsState::default);

/// `useSettingsStore(selector)`.
pub fn use_settings_store<S: PartialEq + 'static>(
    selector: impl Fn(&SettingsState) -> S + 'static,
) -> S {
    SETTINGS_STORE.use_select(selector)
}

impl StoreApi<SettingsState> {
    pub async fn load(&'static self) {
        match api().get_settings().await {
            Ok(settings) => take_saved(settings),
            Err(err) => {
                LOG.error(format_args!("load failed: {err}"));
                self.set_state(|s| {
                    s.settings
                        .get_or_insert_with(|| Shared::new(default_settings()));
                    s.loaded = true;
                    s.load_failed = true;
                    s.error = Some(err.to_string());
                });
            }
        }
    }

    /// Apply a patch optimistically, persist it through the API and keep the core's result. Never fails: a failed save
    /// is rolled back with a 'Could not save settings' toast, and the future answers false (true once saved), so a
    /// caller can hold back what should only follow a save that worked.
    ///
    /// PORT-NOTE: not an `async fn`, whose body would only start at its first poll: the patch shows in the store when
    /// this returns, as it did when the original returned its promise. The save itself needs the future to run.
    pub fn update(&'static self, patch: SettingsPatch) -> impl Future<Output = bool> + 'static {
        let previous = current_settings();
        let merged = merge_settings(&previous, &patch);
        self.set_state(|s| {
            s.settings = Some(Shared::new(merged));
            s.error = None;
        });
        let waiting = add_pending(patch.clone());
        async move {
            match api().update_settings(patch).await {
                Ok(settings) => {
                    settle(waiting);
                    let next = keep_unchanged(
                        self.get_state().settings.as_ref(),
                        with_pending(settings.clone()),
                    );
                    LAST_SAVED.set(Some(settings));
                    self.set_state(|s| s.settings = Some(next));
                    true
                }
                Err(err) => {
                    settle(waiting);
                    LOG.error(format_args!("update failed: {err}"));
                    // Back to what is saved (which may have moved on through 'settings:changed' since) with the other
                    // patches still waiting on top: restoring `previous` would undo changes that arrived meanwhile.
                    let saved = LAST_SAVED
                        .cloned()
                        .unwrap_or_else(|| Settings::clone(&previous));
                    let next = Shared::new(with_pending(saved));
                    self.set_state(|s| {
                        s.settings = Some(next);
                        s.error = Some(err.to_string());
                    });
                    UI_STORE.toast(
                        &t("state.settings.saveFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                    false
                }
            }
        }
    }
}

/// The last settings the core answered or announced (`None` until then).
static LAST_SAVED: WindowLocal<RefCell<Option<Settings>>> = WindowLocal::new(|| RefCell::new(None));

/// `next`, or `previous` itself when nothing changed: each 'settings:changed' is a fresh copy, and a new object for
/// the same settings would re-render everything that selects it.
///
/// PORT-NOTE: the original also kept the previous object of every top-level section that did not change, because its
/// selectors and effects compared sections by identity (the Custom profile editor's drafts are keyed on one). Here a
/// section is a plain value: selectors and effect dependencies compare it by content, so an unchanged section is equal
/// to the previous one whatever copy it is.
pub fn keep_unchanged(previous: Option<&Shared<Settings>>, next: Settings) -> Shared<Settings> {
    match previous {
        Some(previous) if **previous == next => previous.clone(),
        _ => Shared::new(next),
    }
}

/// Patches sent by update() and not answered yet: a newer saved state from elsewhere keeps them on top.
///
/// PORT-NOTE: each with a number, which finds it again when it is answered (the original searched for the object).
static PENDING: WindowLocal<RefCell<Vec<(u64, SettingsPatch)>>> =
    WindowLocal::new(|| RefCell::new(Vec::new()));
static NEXT_PENDING: WindowLocal<Cell<u64>> = WindowLocal::new(|| Cell::new(0));

fn add_pending(patch: SettingsPatch) -> u64 {
    let id = NEXT_PENDING.get();
    NEXT_PENDING.set(id + 1);
    PENDING.with_mut(|pending| pending.push((id, patch)));
    id
}

fn settle(id: u64) {
    PENDING.with_mut(|pending| pending.retain(|(waiting, _)| *waiting != id));
}

fn with_pending(mut settings: Settings) -> Settings {
    PENDING.with_ref(|pending| {
        for (_, patch) in pending {
            patch.apply_to(&mut settings);
        }
    });
    settings
}

/// The core's saved settings go into the store, under this window's own unanswered patches.
fn take_saved(settings: Settings) {
    let next = keep_unchanged(
        SETTINGS_STORE.get_state().settings.as_ref(),
        with_pending(settings.clone()),
    );
    LAST_SAVED.set(Some(settings));
    SETTINGS_STORE.set_state(|s| {
        s.settings = Some(next);
        s.loaded = true;
        s.load_failed = false;
        s.error = None;
    });
}

/// 'settings:changed': the saved settings after any change, from either window (PlayOut's main window or the
/// overlay's). Both windows' stores follow it, so the overlay's music player sees a folder or volume changed in
/// PlayOut's Settings at once (and the reverse). This window's own unanswered patches stay applied over it.
pub fn receive_settings(settings: Settings) {
    take_saved(settings);
}

/// Current settings for code outside components (input polling, formatting); defaults until loaded.
pub fn current_settings() -> Shared<Settings> {
    SETTINGS_STORE
        .get_state()
        .settings
        .clone()
        .unwrap_or_else(|| Shared::new(default_settings()))
}

/// The animations switch, once settings are there.
fn animations_of(state: &SettingsState) -> Option<bool> {
    state
        .settings
        .as_ref()
        .map(|settings| settings.ui.animations)
}

/// Mirror the animations switch on `<html>` so CSS can zero the motion tokens (tokens.css).
fn apply_animations_attribute(animations: Option<bool>) {
    let value = if animations == Some(false) {
        "off"
    } else {
        "on"
    };
    NodeRef::html().set_data("animations", Some(value));
}

/// What importing the module did: every 'settings:changed' goes into the store, and `<html>` follows the animations
/// switch. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: they live as long as the window.
    let _ = api_ctx::on(PlayOutEventName::SettingsChanged, |event| {
        let PlayOutEvent::SettingsChanged(settings) = event else {
            return;
        };
        receive_settings(settings.clone());
    });
    apply_animations_attribute(SETTINGS_STORE.with(animations_of));
    let _ = SETTINGS_STORE.subscribe(|state, previous| {
        let animations = animations_of(state);
        if animations != animations_of(previous) {
            apply_animations_attribute(animations);
        }
    });
}
