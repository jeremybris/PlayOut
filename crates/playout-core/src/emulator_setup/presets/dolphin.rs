//! Dolphin 2609b (portable: `<E>\User\Config\*.ini`).
//!
//! Fullscreen: `Dolphin.ini [Display] Fullscreen = True` (MAIN_FULLSCREEN; a booted game switches its render window to
//! fullscreen, also with PlayOut's `-b -e`). Dolphin saves only keys that differ from the default, so the key is
//! written only the first time and only when absent: an existing `Fullscreen = False` is the user's choice.
//!
//! Controllers: Dolphin has no desktop gamepad defaults (GCPad/Wiimote LoadDefaults map only the keyboard and mouse),
//! so the XInput mapping is written. XInput device names are fixed (`XInput/<n>/Gamepad`), SDL ones carry the product
//! name, so XInput is used, as EmuDeck-WE does. GameCube pads 1-4 use XInput 0-3 with the positional layout (GC B, left
//! of A, is Xbox X). Wii Remotes 1-4 get the same pads with a Nunchuk (the default extension) and a Classic Controller
//! mapping. A `[GCPadN]` / `[WiimoteN]` section is replaced only when it is missing or still Dolphin's untouched
//! default (keyboard device with the keyboard default mapping, or nothing mapped); a section the user changed stays.
//! Players 2-4: GC ports 2-4 are off by default (SIDevice1-3 = 0), so a port is switched to a GC controller (6) when
//! its pad section is written and the key is absent. Wiimote Source keys stay as they are (Wiimote 1 emulated, 2-4
//! none by default).

use std::path::Path;

use indexmap::IndexMap;

use super::keys::ini_value;
use super::types::PresetContext;
use crate::emulator_setup::ini::{read_ini_section, replace_ini_section, set_ini_values};

fn device(n: usize) -> String {
    format!("XInput/{n}/Gamepad")
}

/// The XInput GameCube pad mapping (research: Dolphin.json, File 1), without the Device line.
pub const GC_PAD_LINES: &[&str] = &[
    "Buttons/A = `Button A`",
    "Buttons/B = `Button X`",
    "Buttons/X = `Button B`",
    "Buttons/Y = `Button Y`",
    "Buttons/Z = `Shoulder R`",
    "Buttons/Start = Start",
    "Main Stick/Up = `Left Y+`",
    "Main Stick/Down = `Left Y-`",
    "Main Stick/Left = `Left X-`",
    "Main Stick/Right = `Left X+`",
    "Main Stick/Modifier = `Thumb L`",
    "C-Stick/Up = `Right Y+`",
    "C-Stick/Down = `Right Y-`",
    "C-Stick/Left = `Right X-`",
    "C-Stick/Right = `Right X+`",
    "C-Stick/Modifier = `Thumb R`",
    "Triggers/L = `Trigger L`",
    "Triggers/R = `Trigger R`",
    "Triggers/L-Analog = `Trigger L`",
    "Triggers/R-Analog = `Trigger R`",
    "D-Pad/Up = `Pad N`",
    "D-Pad/Down = `Pad S`",
    "D-Pad/Left = `Pad W`",
    "D-Pad/Right = `Pad E`",
    // EmuDeck's `Rumble/Motor = Strong` is not an XInput output; the outputs are Motor L and Motor R.
    "Rumble/Motor = `Motor L` | `Motor R`",
];

/// The XInput Wii Remote mapping (research: Dolphin.json, File 2), without the Device, Source and Extension lines.
pub const WIIMOTE_LINES: &[&str] = &[
    "Buttons/A = `Button A`",
    "Buttons/B = `Trigger R`",
    "Buttons/1 = `Button X`",
    "Buttons/2 = `Button Y`",
    "Buttons/- = Back",
    "Buttons/+ = Start",
    "Buttons/Home = Guide",
    "D-Pad/Up = `Pad N`",
    "D-Pad/Down = `Pad S`",
    "D-Pad/Left = `Pad W`",
    "D-Pad/Right = `Pad E`",
    "IR/Up = `Right Y+`",
    "IR/Down = `Right Y-`",
    "IR/Left = `Right X-`",
    "IR/Right = `Right X+`",
    "Shake/X = `Shoulder R`",
    "Shake/Y = `Shoulder R`",
    "Shake/Z = `Shoulder R`",
    "Rumble/Motor = `Motor L` | `Motor R`",
    "Nunchuk/Buttons/C = `Shoulder L`",
    "Nunchuk/Buttons/Z = `Trigger L`",
    "Nunchuk/Stick/Up = `Left Y+`",
    "Nunchuk/Stick/Down = `Left Y-`",
    "Nunchuk/Stick/Left = `Left X-`",
    "Nunchuk/Stick/Right = `Left X+`",
    "Nunchuk/Shake/X = `Thumb L`",
    "Nunchuk/Shake/Y = `Thumb L`",
    "Nunchuk/Shake/Z = `Thumb L`",
    "Classic/Buttons/A = `Button B`",
    "Classic/Buttons/B = `Button A`",
    "Classic/Buttons/X = `Button Y`",
    "Classic/Buttons/Y = `Button X`",
    "Classic/Buttons/ZL = `Shoulder L`",
    "Classic/Buttons/ZR = `Shoulder R`",
    "Classic/Buttons/- = Back",
    "Classic/Buttons/+ = Start",
    "Classic/Buttons/Home = Guide",
    "Classic/Left Stick/Up = `Left Y+`",
    "Classic/Left Stick/Down = `Left Y-`",
    "Classic/Left Stick/Left = `Left X-`",
    "Classic/Left Stick/Right = `Left X+`",
    "Classic/Right Stick/Up = `Right Y+`",
    "Classic/Right Stick/Down = `Right Y-`",
    "Classic/Right Stick/Left = `Right X-`",
    "Classic/Right Stick/Right = `Right X+`",
    "Classic/Triggers/L = `Trigger L`",
    "Classic/Triggers/R = `Trigger R`",
    "Classic/Triggers/L-Analog = `Trigger L`",
    "Classic/Triggers/R-Analog = `Trigger R`",
    "Classic/D-Pad/Up = `Pad N`",
    "Classic/D-Pad/Down = `Pad S`",
    "Classic/D-Pad/Left = `Pad W`",
    "Classic/D-Pad/Right = `Pad E`",
];

/// Dolphin's Windows keyboard defaults for a GameCube pad (GCPad::LoadDefaults).
const GC_KEYBOARD_DEFAULTS: &[(&str, &str)] = &[
    ("Buttons/A", "X"),
    ("Buttons/B", "Z"),
    ("Buttons/X", "C"),
    ("Buttons/Y", "S"),
    ("Buttons/Z", "D"),
    ("Buttons/Start", "RETURN"),
    ("D-Pad/Up", "T"),
    ("D-Pad/Down", "G"),
    ("D-Pad/Left", "F"),
    ("D-Pad/Right", "H"),
    ("C-Stick/Up", "I"),
    ("C-Stick/Down", "K"),
    ("C-Stick/Left", "J"),
    ("C-Stick/Right", "L"),
    ("Main Stick/Up", "UP"),
    ("Main Stick/Down", "DOWN"),
    ("Main Stick/Left", "LEFT"),
    ("Main Stick/Right", "RIGHT"),
    ("Triggers/L", "Q"),
    ("Triggers/R", "W"),
];

/// Dolphin's Windows keyboard and mouse defaults for a Wii Remote's buttons (Wiimote::LoadDefaults).
const WIIMOTE_KEYBOARD_DEFAULTS: &[(&str, &str)] = &[
    ("Buttons/A", "Click 0"),
    ("Buttons/B", "Click 1"),
    ("Buttons/1", "1"),
    ("Buttons/2", "2"),
    ("Buttons/-", "Q"),
    ("Buttons/+", "E"),
    ("Buttons/Home", "RETURN"),
];

/// Dolphin's default device: the keyboard and mouse.
const KEYBOARD_DEVICE: &str = "DInput/0/Keyboard Mouse";

/// An expression without backticks and spaces, so `` `X` `` and `X` compare equal.
fn bare(v: &str) -> String {
    v.chars()
        .filter(|c| *c != '`' && !c.is_whitespace())
        .collect()
}

/// Whether a pad section is still Dolphin's own default: missing, or on the keyboard device (or none) with every
/// indicator binding either equal to the keyboard default (pad 1 after saving the dialog) or all of them unbound (pads
/// 2-4, which Dolphin leaves empty).
pub fn is_default_pad_section(lines: Option<&[String]>, defaults: &[(&str, &str)]) -> bool {
    if lines.is_none() {
        return true;
    }
    if let Some(device) = ini_value(lines, "Device") {
        if !device.is_empty() && device != KEYBOARD_DEVICE {
            return false;
        }
    }
    let values: Vec<Option<String>> = defaults
        .iter()
        .map(|(k, _)| ini_value(lines, k).map(|v| bare(&v)))
        .collect();
    let all_unbound = values.iter().all(|v| v.as_deref().unwrap_or("").is_empty());
    let all_default = defaults
        .iter()
        .zip(&values)
        .all(|((_, d), v)| v.as_deref() == Some(bare(d).as_str()));
    all_unbound || all_default
}

/// Keeps an existing section's `key = ...` line (Wiimote Source/Extension) or uses the fallback.
fn keep_line(lines: Option<&[String]>, key: &str, fallback: Option<&str>) -> Vec<String> {
    if let Some(v) = ini_value(lines, key) {
        return vec![format!("{key} = {v}")];
    }
    match fallback {
        None => Vec::new(),
        Some(fallback) => vec![format!("{key} = {fallback}")],
    }
}

/// Whether `key` is absent from `[section]` of Dolphin.ini.
async fn absent(dolphin_ini: &Path, section: &str, key: &str) -> anyhow::Result<bool> {
    Ok(ini_value(
        read_ini_section(dolphin_ini, section, None)
            .await?
            .as_deref(),
        key,
    )
    .is_none())
}

fn one(key: &str, value: &str) -> IndexMap<String, String> {
    IndexMap::from([(key.to_string(), value.to_string())])
}

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let config = ctx.emu_dir.join("User").join("Config");
    let dolphin_ini = config.join("Dolphin.ini");
    let gc_ini = config.join("GCPadNew.ini");
    let wii_ini = config.join("WiimoteNew.ini");

    // `{ style: 'spaced' }` in the original: the default style, so no options are passed.
    if ctx.first_time && absent(&dolphin_ini, "Display", "Fullscreen").await? {
        set_ini_values(&dolphin_ini, "Display", &one("Fullscreen", "True"), None).await?;
    }
    // Needed for fullscreen: the analytics opt-in prompt opens on the first start even in batch mode (-b -e) and sits
    // over the game. Marking it as asked leaves analytics off (Enabled defaults to False).
    if absent(&dolphin_ini, "Analytics", "PermissionAsked").await? {
        set_ini_values(
            &dolphin_ini,
            "Analytics",
            &one("PermissionAsked", "True"),
            None,
        )
        .await?;
    }

    let mut si_devices: IndexMap<String, String> = IndexMap::new();
    for n in 0..4 {
        let section = format!("GCPad{}", n + 1);
        let existing = read_ini_section(&gc_ini, &section, None).await?;
        if !is_default_pad_section(existing.as_deref(), GC_KEYBOARD_DEFAULTS) {
            continue;
        }
        let mut lines = vec![format!("Device = {}", device(n))];
        lines.extend(GC_PAD_LINES.iter().map(|l| l.to_string()));
        replace_ini_section(&gc_ini, &section, &lines, None).await?;
        // Port 1 is a GC controller by default; ports 2-4 are off until switched on.
        let key = format!("SIDevice{n}");
        if n > 0 && absent(&dolphin_ini, "Core", &key).await? {
            si_devices.insert(key, "6".to_string());
        }
    }
    if !si_devices.is_empty() {
        set_ini_values(&dolphin_ini, "Core", &si_devices, None).await?;
    }

    for n in 0..4 {
        let section = format!("Wiimote{}", n + 1);
        let existing = read_ini_section(&wii_ini, &section, None).await?;
        let existing = existing.as_deref();
        if !is_default_pad_section(existing, WIIMOTE_KEYBOARD_DEFAULTS) {
            continue;
        }
        let mut lines = vec![format!("Device = {}", device(n))];
        // Source (emulated / real / none) is the user's choice; Dolphin's defaults apply when it is absent.
        lines.extend(keep_line(existing, "Source", None));
        // A written section loads every missing key as empty, so the default Nunchuk must be written explicitly.
        lines.extend(keep_line(existing, "Extension", Some("Nunchuk")));
        lines.extend(WIIMOTE_LINES.iter().map(|l| l.to_string()));
        replace_ini_section(&wii_ini, &section, &lines, None).await?;
    }
    Ok(())
}
