//! DuckStation presets (docs/emulator-setup.md): games start fullscreen and an SDL game controller (an Xbox pad is SDL
//! gamepad 0) is bound to ports 1 and 2, next to the keyboard defaults. Everything else stays at DuckStation's
//! defaults. Settings live in <E>\settings.ini (portable mode: portable.txt is written by the configurator; a
//! settings.ini next to it does not change that).
//!
//! The bindings are exactly what DuckStation's own "Automatic Mapping" writes for an SDL gamepad
//! (SDLInputSource::GetGenericBindingMapping with the AnalogController binding table). DuckStation reads a repeated key
//! as a list of bindings, so `Up = Keyboard/UpArrow` and `Up = SDL-0/DPadUp` both work.

use std::io;
use std::path::Path;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

use super::big_picture::{add_pad_hotkey, new_since, BIG_PICTURE_VERSION, SDL_MENU_CHORD};
use super::pad_bindings::{
    add_bindings, binding_lines, entry_value, for_device, is_false, is_untouched_pad,
    is_unused_pad, set_type, Binding, PadDefaults,
};
use super::types::PresetContext;
use crate::emulator_setup::ini::{read_ini_section, replace_ini_section, set_ini_values};

fn bindings(pairs: &[(&str, &str)]) -> Vec<Binding> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The keyboard bindings DuckStation writes into [Pad1] by default (GetKeyboardGenericBindingMapping).
pub static KEYBOARD_PAD1: LazyLock<Vec<Binding>> = LazyLock::new(|| {
    bindings(&[
        ("Up", "Keyboard/UpArrow"),
        ("Right", "Keyboard/RightArrow"),
        ("Down", "Keyboard/DownArrow"),
        ("Left", "Keyboard/LeftArrow"),
        ("Triangle", "Keyboard/I"),
        ("Circle", "Keyboard/L"),
        ("Cross", "Keyboard/K"),
        ("Square", "Keyboard/J"),
        ("Select", "Keyboard/Backspace"),
        ("Start", "Keyboard/Enter"),
        ("L1", "Keyboard/Q"),
        ("R1", "Keyboard/E"),
        ("L2", "Keyboard/1"),
        ("R2", "Keyboard/3"),
        ("L3", "Keyboard/2"),
        ("R3", "Keyboard/4"),
        ("LLeft", "Keyboard/A"),
        ("LRight", "Keyboard/D"),
        ("LDown", "Keyboard/S"),
        ("LUp", "Keyboard/W"),
        ("RLeft", "Keyboard/F"),
        ("RRight", "Keyboard/H"),
        ("RDown", "Keyboard/G"),
        ("RUp", "Keyboard/T"),
    ])
});

/// DuckStation's automatic mapping of SDL gamepad 0 onto an AnalogController (AnalogLED is left out: Xbox pads have no
/// LED). Analog = Guide is DuckStation's own choice (the Xbox button may also open the Game Bar).
pub static SDL_PAD: LazyLock<Vec<Binding>> = LazyLock::new(|| {
    bindings(&[
        ("Up", "SDL-0/DPadUp"),
        ("Right", "SDL-0/DPadRight"),
        ("Down", "SDL-0/DPadDown"),
        ("Left", "SDL-0/DPadLeft"),
        ("Triangle", "SDL-0/Y"),
        ("Circle", "SDL-0/B"),
        ("Cross", "SDL-0/A"),
        ("Square", "SDL-0/X"),
        ("Select", "SDL-0/Back"),
        ("Start", "SDL-0/Start"),
        ("Analog", "SDL-0/Guide"),
        ("L1", "SDL-0/LeftShoulder"),
        ("R1", "SDL-0/RightShoulder"),
        ("L2", "SDL-0/+LeftTrigger"),
        ("R2", "SDL-0/+RightTrigger"),
        ("L3", "SDL-0/LeftStick"),
        ("R3", "SDL-0/RightStick"),
        ("LLeft", "SDL-0/-LeftX"),
        ("LRight", "SDL-0/+LeftX"),
        ("LDown", "SDL-0/+LeftY"),
        ("LUp", "SDL-0/-LeftY"),
        ("RLeft", "SDL-0/-RightX"),
        ("RRight", "SDL-0/+RightX"),
        ("RDown", "SDL-0/+RightY"),
        ("RUp", "SDL-0/-RightY"),
        ("LargeMotor", "SDL-0/LargeMotor"),
        ("SmallMotor", "SDL-0/SmallMotor"),
    ])
});

const TYPE: &str = "AnalogController";

/// Every binding key of an AnalogController (the other keys of a [PadN] section are settings).
static BINDING_KEYS: LazyLock<Vec<String>> = LazyLock::new(|| {
    SDL_PAD
        .iter()
        .map(|(k, _)| k.to_string())
        .chain(["AnalogLED".to_string()])
        .collect()
});

static PAD1: LazyLock<PadDefaults> = LazyLock::new(|| PadDefaults {
    type_: TYPE.to_string(),
    binding_keys: BINDING_KEYS.clone(),
    defaults: KEYBOARD_PAD1.clone(),
});

static TRUE_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(true|1)$").expect("valid regex"));

/// [Pad1]: the keyboard defaults with the SDL-0 binding added after each one.
fn pad1_lines() -> Vec<String> {
    let mut lines = vec![format!("Type = {TYPE}")];
    lines.extend(binding_lines(&KEYBOARD_PAD1));
    add_bindings(&lines, &SDL_PAD)
}

/// [Pad2]: player 2 on SDL gamepad 1 (port 2 has no keyboard bindings by default).
fn pad2_lines() -> Vec<String> {
    let mut lines = vec![format!("Type = {TYPE}")];
    lines.extend(binding_lines(&for_device(&SDL_PAD, 1)));
    lines
}

/// The complete settings.ini written when DuckStation has none yet. DuckStation only applies its controller and hotkey
/// defaults (and asks for the setup wizard) when the file is missing; every other setting falls back to its code
/// default when read, so pre-creating the file loses nothing as long as the controller, hotkey and input-source
/// sections are all here (Settings::SetDefaultControllerConfig, SetDefaultHotkeyConfig,
/// InputManager::SetDefaultSourceConfig).
pub fn seed_settings(first_time: bool) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| lines.extend(items.iter().map(|l| l.to_string()));
    push(&[
        "[Main]",
        // Needed for the fullscreen launch: the setup wizard would otherwise open before the game, even with -batch.
        "SetupWizardIncomplete = false",
    ]);
    if first_time {
        push(&["StartFullscreen = true"]);
    }
    push(&[
        // Big Picture when DuckStation is opened by itself (a game PlayOut starts boots straight over it).
        "StartFullscreenUI = true",
        "",
        "[InputSources]",
        "SDL = true",
        "SDLControllerEnhancedMode = false",
        "SDLPS5PlayerLED = false",
        "XInput = false",
        "RawInput = false",
        "",
        "[ControllerPorts]",
        "MultitapMode = Disabled",
        "PointerXScale = 8",
        "PointerYScale = 8",
        "PointerXInvert = false",
        "PointerYInvert = false",
        "",
        "[Pad1]",
    ]);
    lines.extend(pad1_lines());
    lines.push(String::new());
    lines.push("[Pad2]".to_string());
    lines.extend(pad2_lines());
    lines.push(String::new());
    for i in 3..=8 {
        lines.push(format!("[Pad{i}]"));
        lines.push("Type = None".to_string());
        lines.push(String::new());
    }
    lines.extend(
        [
            "[Hotkeys]",
            "FastForward = Keyboard/Tab",
            "TogglePause = Keyboard/Space",
            "Screenshot = Keyboard/F10",
            "ToggleFullscreen = Keyboard/F11",
            "OpenPauseMenu = Keyboard/Escape",
        ]
        .iter()
        .map(|l| l.to_string()),
    );
    // Start + Select opens the Big Picture pause menu in game.
    lines.push(format!("OpenPauseMenu = {SDL_MENU_CHORD}"));
    lines.extend(
        [
            "LoadSelectedSaveState = Keyboard/F1",
            "SaveSelectedSaveState = Keyboard/F2",
            "SelectPreviousSaveStateSlot = Keyboard/F3",
            "SelectNextSaveStateSlot = Keyboard/F4",
        ]
        .iter()
        .map(|l| l.to_string()),
    );
    lines.join("\n") + "\n"
}

/// Writes the seed; false when the file already exists (never overwritten).
async fn write_seed(file: &Path, first_time: bool) -> anyhow::Result<bool> {
    use tokio::io::AsyncWriteExt;

    // `flag: 'wx'`: created here, or not written at all.
    let mut out = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
        .await
    {
        Ok(out) => out,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    out.write_all(seed_settings(first_time).as_bytes()).await?;
    out.flush().await?;
    Ok(true)
}

/// Merges the presets into a settings.ini DuckStation (or an earlier PlayOut) already wrote.
async fn merge_existing(file: &Path, ctx: &PresetContext) -> anyhow::Result<()> {
    let main = read_ini_section(file, "Main", None).await?;
    let main = main.as_deref();
    let mut values: IndexMap<String, String> = IndexMap::new();
    if ctx.first_time {
        values.insert("StartFullscreen".into(), "true".into());
    }
    // The setup wizard blocks the fullscreen game launch (DuckStation runs it before booting, even with -batch). It
    // runs when neither key exists (a very old file), or when it was never finished: clear it only on first-time
    // setup.
    let wizard = entry_value(main, "SetupWizardIncomplete");
    match &wizard {
        None => {
            if entry_value(main, "SettingsVersion").is_none() {
                values.insert("SetupWizardIncomplete".into(), "false".into());
            }
        }
        Some(wizard) => {
            if ctx.first_time && TRUE_VALUE.is_match(wizard) {
                values.insert("SetupWizardIncomplete".into(), "false".into());
            }
        }
    }
    if new_since(ctx, BIG_PICTURE_VERSION)
        && !TRUE_VALUE.is_match(&entry_value(main, "StartFullscreenUI").unwrap_or_default())
    {
        values.insert("StartFullscreenUI".into(), "true".into());
    }
    if !values.is_empty() {
        set_ini_values(file, "Main", &values, None).await?;
    }

    let sources = read_ini_section(file, "InputSources", None).await?;
    if is_false(entry_value(sources.as_deref(), "SDL").as_deref()) {
        ctx.log.info(
            "DuckStation: the SDL input source is turned off; leaving the controllers as they are",
        );
        return Ok(());
    }
    if new_since(ctx, BIG_PICTURE_VERSION)
        && add_pad_hotkey(file, "OpenPauseMenu", SDL_MENU_CHORD).await?
    {
        ctx.log
            .info("DuckStation: Start + Select opens the pause menu");
    }
    let pad1 = read_ini_section(file, "Pad1", None).await?;
    if !is_untouched_pad(pad1.as_deref(), &PAD1) {
        ctx.log.info(
            "DuckStation: [Pad1] was changed by the user; leaving the controllers as they are",
        );
        return Ok(());
    }
    let pad1 = match &pad1 {
        None => pad1_lines(),
        Some(pad1) => add_bindings(pad1, &SDL_PAD),
    };
    replace_ini_section(file, "Pad1", &pad1, None).await?;
    let pad2 = read_ini_section(file, "Pad2", None).await?;
    if is_unused_pad(pad2.as_deref(), &BINDING_KEYS) {
        replace_ini_section(
            file,
            "Pad2",
            &add_bindings(
                &set_type(&pad2.unwrap_or_default(), TYPE),
                &for_device(&SDL_PAD, 1),
            ),
            None,
        )
        .await?;
        ctx.log
            .info("DuckStation: bound SDL game controllers 0 and 1 to ports 1 and 2");
    } else {
        ctx.log
            .info("DuckStation: bound SDL game controller 0 to port 1 ([Pad2] is in use)");
    }
    Ok(())
}

/// Applies the DuckStation presets: writes the complete seed settings.ini when there is none, otherwise merges
/// StartFullscreen (first-time setup only) and the SDL pad bindings (only while [Pad1] is still DuckStation's default).
/// Idempotent: a second run finds the pad already bound and changes nothing.
pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let file = ctx.emu_dir.join("settings.ini");
    if write_seed(&file, ctx.first_time).await? {
        ctx.log
            .info("DuckStation: wrote settings.ini with fullscreen and SDL controller presets");
        return Ok(());
    }
    merge_existing(&file, ctx).await
}
