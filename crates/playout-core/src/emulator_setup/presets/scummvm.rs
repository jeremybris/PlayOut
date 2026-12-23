//! ScummVM (portable `scummvm.ini` next to scummvm.exe; a partial file is safe, every other key has a registered
//! default).
//!
//! Fullscreen: `[scummvm] fullscreen=true` (default windowed). ScummVM writes the file back on exit, so it is set only
//! the first time. Per-game sections are not touched.
//!
//! First-run dialog: with no `updates_check` key the Windows build shows a modal "check for updates?" dialog at every
//! start, before the game, which interrupts the fullscreen launch. It is suppressed with `updates_check=0` (never),
//! written only while the key is absent, so a user's answer is kept.
//!
//! Controller: ScummVM already opens SDL joystick 0 as a GameController by default (`joystick_num` defaults to 0) and
//! its keymapper binds the pad's buttons natively; it supports one controller only. The default is only written out
//! when the key is absent, so a user's -1 (disabled) is kept.

use indexmap::IndexMap;

use super::keys::ini_value;
use super::types::PresetContext;
use crate::emulator_setup::ini::{read_ini_section, set_ini_values, IniStyle, SetIniValuesOptions};

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let ini = ctx.emu_dir.join("scummvm.ini");
    let section = read_ini_section(&ini, "scummvm", None).await?;
    let section = section.as_deref();
    let mut values: IndexMap<String, String> = IndexMap::new();
    if ctx.first_time {
        values.insert("fullscreen".into(), "true".into());
    }
    if ini_value(section, "updates_check").is_none() {
        values.insert("updates_check".into(), "0".into());
    }
    if ini_value(section, "joystick_num").is_none() {
        values.insert("joystick_num".into(), "0".into());
    }
    if !values.is_empty() {
        set_ini_values(
            &ini,
            "scummvm",
            &values,
            Some(SetIniValuesOptions {
                style: Some(IniStyle::Tight),
                ..Default::default()
            }),
        )
        .await?;
    }
    Ok(())
}
