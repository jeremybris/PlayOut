//! Flycast 2.7 (`emu.cfg` next to flycast.exe; a partial file is safe, every missing key takes its code default).
//!
//! Fullscreen: `[window] fullscreen = yes` (SDL_WINDOW_FULLSCREEN_DESKTOP). Flycast saves the window state on exit, so
//! it is set only the first time.
//!
//! Controller: Flycast already maps any SDL GameController (XInput pads included) by itself (DefaultInputMapping) and
//! puts SDL joystick 0-3 on maple ports A-D, so no mapping file is written. What is missing for players 2-4 is a
//! Dreamcast controller in ports B-D: device2-4 default to None (10). They are set to Sega Controller (0), as
//! Settings > Controls would; the VMU sub-slots (deviceN.1/.2) stay None. A key the user set is kept: an absent key is
//! always filled, the default None only the first time (Flycast writes every key on exit). NAOMI/Atomiswave read all
//! four ports through JVS and ignore these keys.

use indexmap::IndexMap;

use super::keys::ini_value;
use super::types::PresetContext;
use crate::emulator_setup::ini::{read_ini_section, set_ini_values};

/// Flycast's MDT_SegaController / MDT_None maple device types.
const SEGA_CONTROLLER: &str = "0";
const NONE: &str = "10";

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let cfg = ctx.emu_dir.join("emu.cfg");
    // `{ style: 'spaced' }` in the original: the default style, so no options are passed.
    if ctx.first_time {
        let mut window: IndexMap<String, String> = IndexMap::new();
        window.insert("fullscreen".into(), "yes".into());
        set_ini_values(&cfg, "window", &window, None).await?;
    }
    let input = read_ini_section(&cfg, "input", None).await?;
    let mut ports: IndexMap<String, String> = IndexMap::new();
    for key in ["device2", "device3", "device4"] {
        let value = ini_value(input.as_deref(), key);
        let fill = match value.as_deref() {
            None => true,
            Some(v) => ctx.first_time && v == NONE,
        };
        if fill {
            ports.insert(key.to_string(), SEGA_CONTROLLER.to_string());
        }
    }
    if !ports.is_empty() {
        set_ini_values(&cfg, "input", &ports, None).await?;
    }
    Ok(())
}
