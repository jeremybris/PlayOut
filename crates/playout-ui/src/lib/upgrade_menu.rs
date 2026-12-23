//! What the Upgrade menu (screens/game_detail/upgrade_menu.rs) shows for a status and the live progress, kept apart
//! from the component so it can be tested without a DOM. The port of lib/upgradeMenu.ts.
//!
//! PORT-NOTE: where the TS took a `Pick<..>` of the status, these take the whole struct it was picked from.

use std::collections::HashSet;

use playout_shared::translate_vars;
use playout_shared::upgrades::{
    DllKindSummary, DllUpgradeState, ShaderState, UpgradeId, UpgradeProgress, UpgradeStatus,
    UpscalerDllKind,
};

use crate::i18n::{t, tv};

/// A string that is there and not empty (what a JS truthiness check on `string | null` lets through).
fn filled(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| !s.is_empty())
}

/// The line the menu shows instead of its rows, or `None` when it shows the rows. A blocked game shows only the
/// reason, except while an upgrade of it runs (the game was started meanwhile): then the rows stay, all disabled, so
/// the running line and Stop are still there.
pub fn blocked_only(status: &UpgradeStatus, running: Option<&UpgradeProgress>) -> Option<String> {
    let blocked = filled(&status.blocked)?;
    if status.busy.is_some() || running.is_some() {
        None
    } else {
        Some(blocked.to_string())
    }
}

/// The running upgrade the menu offers Stop for (precompiling shaders, compressing), else `None`.
pub fn stoppable_upgrade(
    status: Option<&UpgradeStatus>,
    running: Option<&UpgradeProgress>,
) -> Option<UpgradeId> {
    running
        .map(|running| running.upgrade)
        .or_else(|| status.and_then(|status| status.busy))
        .filter(|upgrade| matches!(upgrade, UpgradeId::Shaders | UpgradeId::Compress))
}

/// The shaders row's hint: why it is not offered, else why the last run could not be done (the row stays enabled),
/// else when it was last done (`done` formats the date), else what it does.
pub fn shader_hint(shaders: &ShaderState, done: impl Fn(&str) -> String) -> String {
    if let Some(reason) = shaders.unavailable.as_ref().or(shaders.note.as_ref()) {
        return reason.clone();
    }
    match filled(&shaders.compiled_at) {
        Some(compiled_at) => tv(
            "lib.upgrades.shadersDone",
            translate_vars! { "date" => done(compiled_at) },
        ),
        None => t("lib.upgrades.shadersHint"),
    }
}

/// The short names of the upscaler files in the DLL row (the Vulkan / DirectX 11 variants share a name).
const fn dll_short_name(kind: UpscalerDllKind) -> &'static str {
    match kind {
        UpscalerDllKind::Dlss => "DLSS",
        UpscalerDllKind::Dlssg => "DLSS Frame Gen",
        UpscalerDllKind::Dlssd => "DLSS Ray Reconstruction",
        UpscalerDllKind::FsrDx12 => "FSR",
        UpscalerDllKind::FsrVk => "FSR",
        UpscalerDllKind::Xess => "XeSS",
        UpscalerDllKind::XessDx11 => "XeSS",
        UpscalerDllKind::XessFg => "XeSS Frame Gen",
        UpscalerDllKind::Xell => "XeLL",
    }
}

/// A version and the newest one, shortened to two parts ("3.5 → 310.9"), or in full when the short forms would read
/// the same (FSR "3.1.1 → 3.1.4").
fn version_change(from: Option<&str>, to: &str) -> String {
    let short = |v: &str| v.split('.').take(2).collect::<Vec<_>>().join(".");
    let Some(from) = from else {
        return format!("→ {}", short(to));
    };
    if short(from) == short(to) {
        format!("{from} → {to}")
    } else {
        format!("{} → {}", short(from), short(to))
    }
}

/// The DLL row's hint across every kind in the game: the kinds that can be updated with their versions first, then
/// the others by name ("DLSS 3.5 → 310.9 · FSR · XeSS"); "Up to date" when the newest version of every kind is known
/// and none can be updated; "Newest versions unknown" when some newest version is not known yet (offline) and none
/// can be.
pub fn dll_hint(dlls: &DllUpgradeState) -> String {
    if dlls.found.is_empty() {
        return t("lib.upgrades.dllsNone");
    }
    let mut kinds: Vec<&DllKindSummary> = dlls.kinds.iter().collect();
    if !kinds.iter().any(|k| k.updatable) {
        return if kinds.iter().any(|k| k.latest.is_none()) {
            t("lib.upgrades.dllsUnknown")
        } else {
            t("lib.upgrades.dllsUpToDate")
        };
    }
    // Stable, as Array.sort is: the updatable ones first, each group in the order found.
    kinds.sort_by_key(|k| !k.updatable);
    let mut parts: Vec<String> = Vec::new();
    let mut named: HashSet<&'static str> = HashSet::new();
    for k in kinds {
        let name = dll_short_name(k.kind);
        match filled(&k.latest) {
            Some(latest) if k.updatable => {
                parts.push(format!(
                    "{name} {}",
                    version_change(filled(&k.version), latest)
                ));
                named.insert(name);
            }
            _ => {
                if named.insert(name) {
                    parts.push(name.to_string());
                }
            }
        }
    }
    parts.join(" · ")
}
