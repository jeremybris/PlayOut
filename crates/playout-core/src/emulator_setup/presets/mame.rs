//! MAME 0.289 (portable `mame.ini` next to mame.exe, made by `mame -createconfig` in configure.rs).
//!
//! Fullscreen: MAME is already fullscreen by default (`window 0`). It is written out the first time, so a missing or
//! partial mame.ini still gets it; a later `window 1` of the user's is kept.
//!
//! Controller: MAME already maps XInput pads by itself: `joystick 1` is the default, and `joystickprovider auto` is
//! winhybrid on Windows (XInput pads through XInput, others through DirectInput), with each pad's buttons, Start,
//! Back (coin), stick and D-pad going to player N. Those two defaults are only written out when absent. No
//! cfg/default.cfg is written: MAME's built-in per-device assignments are what MAME itself uses.

use std::collections::HashSet;

use indexmap::IndexMap;

use super::keys::read_lines;
use super::types::PresetContext;
use crate::emulator_setup::ini::set_mame_ini;

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let ini = ctx.emu_dir.join("mame.ini");
    let present: HashSet<String> = read_lines(&ini)
        .await?
        .unwrap_or_default()
        .iter()
        .map(|l| l.trim())
        .filter(|t| !t.is_empty() && !t.starts_with('#'))
        .map(|t| {
            t.split(char::is_whitespace)
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    let mut values: IndexMap<String, String> = IndexMap::new();
    if ctx.first_time {
        values.insert("window".into(), "0".into());
    }
    if !present.contains("joystick") {
        values.insert("joystick".into(), "1".into());
    }
    if !present.contains("joystickprovider") {
        values.insert("joystickprovider".into(), "auto".into());
    }
    if !values.is_empty() {
        set_mame_ini(&ini, &values).await?;
    }
    Ok(())
}
