//! Azahar 2126.2 (portable: `<E>\user\config\qt-config.ini`, a QSettings INI; `config` is a real folder, the other
//! `user` subfolders are junctions).
//!
//! QSettings stores each setting as `name\default=<bool>` plus `name=<value>`, and Azahar returns the DEFAULT whenever
//! `\default` is true, so both lines are written (EmuDeck-WE's `fullscreen\default=true` never takes effect). Values
//! with commas are double-quoted, or QSettings would read a string list. Keys keep literal backslashes.
//!
//! Fullscreen: `[UI] fullscreen=true` (BootGame calls ShowFullscreen()), the first time only, when the key is absent or
//! still flagged default. An explicit `fullscreen\default=false` + `fullscreen=false` is the user's choice.
//!
//! Controller: profile 1 of `[Controls]` gets the SDL GameController-API bindings Azahar's own Auto-Map produces (its
//! xinput_to_3ds_mapping table: positional Xbox layout, 3DS A = SDL B), with map type "All controllers" so no device
//! GUID is needed (any connected pad drives the single 3DS player). Written only while profile 1 is still unmapped
//! (every binding absent, empty or flagged default) and the selected profile is the first one, so a keyboard layout the
//! user customised, or profile 1 while another profile is in use, is never replaced. The user's other profiles, the
//! selected profile and debug/gpio14/power/motion/touch stay.

use std::sync::LazyLock;

use indexmap::IndexMap;

use super::keys::{ini_value, js_number};
use super::types::PresetContext;
use crate::emulator_setup::ini::{read_ini_section, set_ini_values, IniStyle, SetIniValuesOptions};

/// Bindings of the SDL GameController API for every connected pad (`maptype:all`, guid and port ignored).
fn button(n: u32) -> String {
    format!("\"api:controller,button:{n},engine:sdl,guid:0,maptype:all,port:0\"")
}
fn trigger(axis: u32) -> String {
    format!(
        "\"api:controller,axis:{axis},direction:+,engine:sdl,guid:0,maptype:all,port:0,threshold:0.500000\""
    )
}
fn stick(x: u32, y: u32) -> String {
    format!(
        "\"api:controller,axis_x:{x},axis_y:{y},deadzone:0.100000,engine:sdl,guid:0,maptype:all,port:0\""
    )
}

/// Profile 1's bindings (SDL_GameControllerButton / SDL_GameControllerAxis numbers).
pub static AZAHAR_BINDINGS: LazyLock<IndexMap<&'static str, String>> = LazyLock::new(|| {
    IndexMap::from([
        ("button_a", button(1)),
        ("button_b", button(0)),
        ("button_x", button(3)),
        ("button_y", button(2)),
        ("button_up", button(11)),
        ("button_down", button(12)),
        ("button_left", button(13)),
        ("button_right", button(14)),
        ("button_l", button(9)),
        ("button_r", button(10)),
        ("button_start", button(6)),
        ("button_select", button(4)),
        ("button_zl", trigger(4)),
        ("button_zr", trigger(5)),
        ("button_home", button(5)),
        ("circle_pad", stick(0, 1)),
        ("c_stick", stick(2, 3)),
    ])
});

const P1: &str = "profiles\\1\\";

/// Whether QSettings marks `name` as default (its value is then ignored).
fn flagged_default(lines: Option<&[String]>, name: &str) -> bool {
    ini_value(lines, &format!("{name}\\default")).is_some_and(|v| v.to_lowercase() == "true")
}

/// `Number(iniValue(controls, 'profiles\\size') ?? '0') >= 1` (NaN is not).
fn has_profiles(controls: Option<&[String]>) -> bool {
    let size = js_number(&ini_value(controls, "profiles\\size").unwrap_or_else(|| "0".to_string()));
    size >= 1.0
}

/// Whether profile 1 of `[Controls]` already holds a mapping the user made: any binding with a non-empty value that is
/// not flagged default, whatever its engine (a customised keyboard layout counts too). Profile 1 is unmapped only when
/// every binding is absent, empty or flagged default.
pub fn has_controller_mapping(controls: Option<&[String]>) -> bool {
    // Without the profiles array Azahar creates a fresh keyboard profile and ignores every other key.
    if !has_profiles(controls) {
        return false;
    }
    AZAHAR_BINDINGS.keys().any(|key| {
        let name = format!("{P1}{key}");
        match ini_value(controls, &name) {
            Some(value) => !value.is_empty() && !flagged_default(controls, &name),
            None => false,
        }
    })
}

/// Whether a profile other than profile 1 (index 0) is selected; profile 1 is then left alone.
pub fn other_profile_selected(controls: Option<&[String]>) -> bool {
    let Some(profile) = ini_value(controls, "profile") else {
        return false;
    };
    if profile.is_empty() || flagged_default(controls, "profile") {
        return false;
    }
    // `Number(profile) !== 0`: NaN (not a number at all) counts as another profile.
    js_number(&profile) != 0.0
}

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let ini = ctx
        .emu_dir
        .join("user")
        .join("config")
        .join("qt-config.ini");
    let tight = Some(SetIniValuesOptions {
        style: Some(IniStyle::Tight),
        ..Default::default()
    });
    let pairs = |pairs: &[(&str, &str)]| -> IndexMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };

    if ctx.first_time {
        let ui = read_ini_section(&ini, "UI", None).await?;
        if ini_value(ui.as_deref(), "fullscreen").is_none()
            || flagged_default(ui.as_deref(), "fullscreen")
        {
            set_ini_values(
                &ini,
                "UI",
                &pairs(&[("fullscreen\\default", "false"), ("fullscreen", "true")]),
                tight,
            )
            .await?;
        }
    }

    // Needed for fullscreen: with a newer release out, a modal "Update Available" box opens over the game at start.
    // PlayOut installs the emulator versions itself. Only set when the user never chose (key absent).
    let misc = read_ini_section(&ini, "Miscellaneous", None).await?;
    if ini_value(misc.as_deref(), "check_for_update_on_start").is_none() {
        set_ini_values(
            &ini,
            "Miscellaneous",
            &pairs(&[
                ("check_for_update_on_start\\default", "false"),
                ("check_for_update_on_start", "false"),
            ]),
            tight,
        )
        .await?;
    }

    let controls = read_ini_section(&ini, "Controls", None).await?;
    let controls = controls.as_deref();
    if has_controller_mapping(controls) || other_profile_selected(controls) {
        return Ok(());
    }
    let mut values: IndexMap<String, String> = IndexMap::new();
    // Keep the selected profile and any further profiles; never shrink the array.
    if ini_value(controls, "profile").is_none() {
        values.insert("profile\\default".into(), "true".into());
        values.insert("profile".into(), "0".into());
    }
    if !has_profiles(controls) {
        values.insert("profiles\\size".into(), "1".into());
    }
    if ini_value(controls, &format!("{P1}name")).is_none() {
        values.insert(format!("{P1}name\\default"), "false".into());
        values.insert(format!("{P1}name"), "Default".into());
    }
    // 0 = All controllers (InputMappingType), so the UI shows the same choice the bindings use.
    values.insert(format!("{P1}input_maptype\\default"), "false".into());
    values.insert(format!("{P1}input_maptype"), "0".into());
    for (key, value) in AZAHAR_BINDINGS.iter() {
        values.insert(format!("{P1}{key}\\default"), "false".into());
        values.insert(format!("{P1}{key}"), value.clone());
    }
    set_ini_values(&ini, "Controls", &values, tight).await?;
    Ok(())
}
