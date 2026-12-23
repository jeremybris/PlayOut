//! Big Picture and the controller menu (docs/emulator-setup.md, "Big Picture and the controller menu"): emulators
//! with a controller-driven fullscreen interface start in it, and Start + Select on the first pad opens their in-game
//! menu. The user chose Start + Select; it leaves Guide to PlayOut's own home button.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::pad_bindings::add_bindings;
use super::types::PresetContext;
use crate::emulator_setup::ini::{read_ini_section, replace_ini_section};

/// The PRESETS_VERSION that brought Big Picture and the Start + Select menu.
pub const BIG_PICTURE_VERSION: u32 = 2;

/// True when the presets of this version were never applied to the emulator: a setting the user may turn off later
/// (Big Picture on start, a menu combo) is switched on only then, never again.
pub fn new_since(ctx: &PresetContext, version: u32) -> bool {
    ctx.previous_version
        .is_none_or(|previous| i64::from(previous) < i64::from(version))
}

/// Start + Select on SDL pad 0, in the binding syntax PCSX2 and DuckStation share (a chord is joined with " & ").
pub const SDL_MENU_CHORD: &str = "SDL-0/Back & SDL-0/Start";

static KEY_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([^=;#]+?)\s*=\s*(.*?)\s*$").expect("valid regex"));
static SDL_BINDING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^SDL-\d+/").expect("valid regex"));

/// Adds a pad binding to a hotkey in `[Hotkeys]` of a PCSX2 / DuckStation ini, next to its keyboard binding (a
/// repeated key is a list of bindings there). Left alone when the hotkey already has a pad binding: the user chose
/// one. Returns whether the file changed.
pub async fn add_pad_hotkey(file: &Path, hotkey: &str, binding: &str) -> anyhow::Result<bool> {
    let lines = read_ini_section(file, "Hotkeys", None)
        .await?
        .unwrap_or_default();
    let key = hotkey.to_lowercase();
    let has_pad = lines.iter().any(|line| {
        KEY_VALUE
            .captures(line)
            .is_some_and(|m| m[1].to_lowercase() == key && SDL_BINDING.is_match(&m[2]))
    });
    if has_pad {
        return Ok(false);
    }
    replace_ini_section(
        file,
        "Hotkeys",
        &add_bindings(&lines, &[(hotkey.to_string(), binding.to_string())]),
        None,
    )
    .await?;
    Ok(true)
}
