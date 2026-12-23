//! RetroArch 1.22 (portable `retroarch.cfg` next to retroarch.exe; a partial file is safe, RetroArch writes the full
//! file on exit).
//!
//! Fullscreen: `video_fullscreen = "true"` (the plain Windows build defaults to windowed; video_windowed_fullscreen
//! stays at its default, borderless). Saved on exit, so it is set only the first time.
//!
//! Controller: the Windows build already maps Xbox pads on ports 1-4 by itself: the joypad driver defaults to xinput
//! and autoconfig (on by default) applies the shipped autoconfig\xinput profiles, or the built-in "XInput Controller"
//! one. Those defaults are only written out when the keys are absent, so a driver the user picked is kept. No
//! input_playerN_* binds are written: they would override autoconfig.
//!
//! Menu (big_picture.rs): Start + Select opens the Quick Menu, Guide no longer does (it is PlayOut's home button), and
//! Close Content quits back to PlayOut. Each only while still RetroArch's default, and only once.

use std::path::Path;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

use super::big_picture::{new_since, BIG_PICTURE_VERSION};
use super::keys::read_lines;
use super::types::PresetContext;
use crate::emulator_setup::ini::set_retro_arch_cfg;

/// `/^([ \t]*input_menu_toggle_btn[ \t]*=[ \t]*)"10"/gm` (CRLF mode: a line may also start after a lone `\r`).
static GUIDE_MENU_BTN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?mR)^([ \t]*input_menu_toggle_btn[ \t]*=[ \t]*)"10""#).expect("valid regex")
});

/// `/^\s*([^\s=#]+)\s*=\s*"?(.*?)"?\s*$/`
static CFG_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*([^\s=#]+)\s*=\s*"?(.*?)"?\s*$"#).expect("valid regex"));

/// Pads 2-8 cannot override the menu button in retroarch.cfg: RetroArch reads it from the pad's autoconfig profile on
/// every port (input_driver.c, "Read autoconf menu toggle regardless of 'enable_hotkey'"), and the shipped XInput
/// profiles put it on Guide ("10"). Those lines become "nul"; every other line stays. Returns how many files changed.
/// A pad that matches no profile file uses RetroArch's built-in "XInput Controller" profile, which keeps Guide.
pub async fn free_guide_in_profiles(dir: impl AsRef<Path>) -> anyhow::Result<usize> {
    let dir = dir.as_ref();
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) if crate::util::fs::is_missing_folder(&err) => return Ok(0),
        Err(err) => return Err(err.into()),
    };
    let mut names: Vec<String> = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    let mut changed = 0;
    for name in names {
        if !name.to_lowercase().ends_with(".cfg") {
            continue;
        }
        let file = dir.join(&name);
        // Node's 'utf8' decoding: invalid sequences become U+FFFD.
        let text = String::from_utf8_lossy(&tokio::fs::read(&file).await?).into_owned();
        let next = GUIDE_MENU_BTN.replace_all(&text, "${1}\"nul\"");
        if next == text {
            continue;
        }
        tokio::fs::write(&file, next.as_bytes()).await?;
        changed += 1;
    }
    Ok(changed)
}

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let cfg = ctx.emu_dir.join("retroarch.cfg");
    let mut current: IndexMap<String, String> = IndexMap::new();
    for l in read_lines(&cfg).await?.unwrap_or_default() {
        if let Some(m) = CFG_LINE.captures(&l) {
            if !current.contains_key(&m[1]) {
                current.insert(m[1].to_string(), m[2].to_string());
            }
        }
    }
    let mut values: IndexMap<String, String> = IndexMap::new();
    if ctx.first_time {
        values.insert("video_fullscreen".into(), "true".into());
    }
    if !current.contains_key("input_joypad_driver") {
        values.insert("input_joypad_driver".into(), "xinput".into());
    }
    if !current.contains_key("input_autodetect_enable") {
        values.insert("input_autodetect_enable".into(), "true".into());
    }
    // The Quick Menu on Start + Select, once, for each key still absent or at RetroArch's default.
    if new_since(ctx, BIG_PICTURE_VERSION) {
        let at_default = |key: &str, def: &str| current.get(key).map_or(def, String::as_str) == def;
        // 4 = Start + Select (input_defines.h).
        if at_default("input_menu_toggle_gamepad_combo", "0") {
            values.insert("input_menu_toggle_gamepad_combo".into(), "4".into());
        }
        // Guide stays PlayOut's home button. "nul" falls back to the autoconfig's Guide; an index no pad has never
        // fires.
        if at_default("input_menu_toggle_btn", "nul") {
            values.insert("input_menu_toggle_btn".into(), "99".into());
        }
        // Close Content in the Quick Menu quits RetroArch when PlayOut started the game (2: command-line content
        // only).
        if at_default("quit_on_close_content", "0") {
            values.insert("quit_on_close_content".into(), "2".into());
        }
        let freed = free_guide_in_profiles(ctx.emu_dir.join("autoconfig").join("xinput")).await?;
        if freed > 0 {
            ctx.log.info(format!(
                "RetroArch: Guide no longer opens the menu in {freed} pad profiles"
            ));
        }
    }
    if !values.is_empty() {
        set_retro_arch_cfg(&cfg, &values).await?;
    }
    Ok(())
}
