//! What the Settings sections share: focus keys, the settings patch and path texts. The port of common.ts.

use dioxus::prelude::*;
use playout_shared::types::{Settings, SettingsPatch};
use serde_json::Value;

use crate::lib::log::{create_log, Log};
use crate::react::*;
use crate::rt::{self, Timer};
use crate::state::settings::SETTINGS_STORE;
use crate::state::ui::{SettingsSection, SETTINGS_SECTIONS};
use crate::store::Shared;

pub const LOG: Log = create_log("settings");

/// How long a text field waits for the next keystroke before it saves.
const DEBOUNCE_MS: u64 = 600;

/// Focus key of a control inside a section: 'settings:<section>:<name>'.
pub fn fk(section: SettingsSection, name: &str) -> String {
    format!("settings:{}:{name}", section.as_str())
}

/// Focus key of a section's entry in the left navigation list.
pub fn nav_focus_key(section: SettingsSection) -> String {
    format!("settings:nav:{}", section.as_str())
}

/// The section a navigation entry's focus key names ('settings:nav:<section>'), if it is one.
pub fn section_of_nav_key(key: Option<&str>) -> Option<SettingsSection> {
    section_named(key?.strip_prefix("settings:nav:")?)
}

/// Whether `value` names a section.
pub fn is_section(value: Option<&str>) -> bool {
    value.and_then(section_named).is_some()
}

fn section_named(id: &str) -> Option<SettingsSection> {
    SETTINGS_SECTIONS
        .iter()
        .copied()
        .find(|section| section.as_str() == id)
}

/// Props every section component receives.
#[derive(Props, Clone, PartialEq)]
pub struct SectionProps {
    /// The store's settings object: compared by identity, as React compared it.
    pub settings: Shared<Settings>,
    /// Persist a patch (optimistic; errors are logged and toasted by the store).
    pub patch: EventHandler<SettingsPatch>,
}

/// Save `patch`, whatever becomes of the component that asked.
///
/// PORT-NOTE: the original also logged a rejection of `update`; the store's action never fails (it logs, toasts and
/// answers `false`).
fn save_patch(patch: SettingsPatch) {
    // Called now, so the store shows the patch at once; only the save itself takes time.
    let saving = SETTINGS_STORE.update(patch);
    rt::spawn_detached(async move {
        saving.await;
    });
}

/// `patch` bound to the settings store; errors never reach the caller.
pub fn use_settings_patch() -> EventHandler<SettingsPatch> {
    use_callback(save_patch)
}

/// A patch that waits for the typing to pause.
struct Pending {
    patch: SettingsPatch,
    timer: Timer,
}

/// Debounced patch for text fields: every keystroke updates the UI through the draft the caller keeps, the
/// API sees one update_settings per pause (`delay_ms`, default 600). Pending patches are flushed when the component
/// unmounts.
pub fn use_debounced_patch(delay_ms: Option<u64>) -> EventHandler<SettingsPatch> {
    let delay_ms = delay_ms.unwrap_or(DEBOUNCE_MS);
    let mut pending = use_ref(|| None::<Pending>);
    let mut take = move || {
        let current = pending.replace(None)?;
        rt::clear_timeout(current.timer);
        Some(current.patch)
    };
    use_unmount(move || {
        if let Some(patch) = take() {
            // A moment later: the component leaves in the middle of a render, which must not write to a store.
            rt::spawn_detached(async move { save_patch(patch) });
        }
    });
    use_callback(move |next: SettingsPatch| {
        let merged = match pending.replace(None) {
            Some(current) => {
                rt::clear_timeout(current.timer);
                merge_patch(current.patch, next)
            }
            None => next,
        };
        let timer = rt::set_timeout(delay_ms, move || {
            if let Some(patch) = take() {
                save_patch(patch);
            }
        });
        pending.set(Some(Pending {
            patch: merged,
            timer,
        }));
    })
}

/// Merge two one-level-deep patches so a burst of keystrokes in different fields ends in one call.
///
/// PORT-NOTE: merged as the JSON the patches are, field by field, like the original's object spreads. Should that ever
/// fail, the first patch is saved at once and the second waits alone, so no edit is lost.
pub(super) fn merge_patch(base: SettingsPatch, next: SettingsPatch) -> SettingsPatch {
    let merged = (|| {
        let mut out = serde_json::to_value(&base)?;
        if let (Value::Object(out), Value::Object(next)) = (&mut out, serde_json::to_value(&next)?)
        {
            for (key, value) in next {
                match (out.get_mut(&key), value) {
                    (Some(Value::Object(current)), Value::Object(fields)) => current.extend(fields),
                    (_, value) => {
                        out.insert(key, value);
                    }
                }
            }
        }
        serde_json::from_value::<SettingsPatch>(out)
    })();
    match merged {
        Ok(merged) => merged,
        Err(err) => {
            LOG.error(format_args!("merging settings patches failed: {err}"));
            save_patch(base);
            next
        }
    }
}

/// Trim a Windows path for display: keeps the drive and the last two segments. `max_length` (default 60) counts
/// UTF-16 units, as JavaScript's `length` did.
pub fn short_path(path: &str, max_length: Option<usize>) -> String {
    if path.encode_utf16().count() <= max_length.unwrap_or(60) {
        return path.to_string();
    }
    let parts: Vec<&str> = path
        .split(['\\', '/'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() <= 3 {
        return path.to_string();
    }
    format!("{}\\…\\{}", parts[0], parts[parts.len() - 2..].join("\\"))
}
