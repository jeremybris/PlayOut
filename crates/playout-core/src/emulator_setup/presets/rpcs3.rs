//! RPCS3 presets (docs/emulator-setup.md, "Fullscreen and controllers").
//!
//! - Controllers: `E\config\input_configs\global\Default.yml` binds players 1-4 to the XInput handler's statically
//!   named devices "XInput Pad #1".."#4" (hot-plug safe, unlike SDL names). Only the Handler and Device keys are
//!   written: RPCS3 restores the handler's defaults before loading the file, so every left-out key keeps the native
//!   XInput mapping (the same mapping the Pad Settings dialog writes). RPCS3 never writes this file itself, so an
//!   existing one means the user set up pads and it is left alone. Without it RPCS3 puts the keyboard on player 1.
//! - Fullscreen: "Start games in fullscreen mode" already defaults to true, so config.yml is never created for it; an
//!   existing file where it is false is switched on, only the first time.
//! - The Welcome dialog is queued even for `--no-gui` launches and quits the emulator when closed, so it would block
//!   every fullscreen game PlayOut starts: it is switched off.
//! - Big Picture (big_picture.rs): "Start Big Picture Mode on boot" is switched on once (it only applies when RPCS3 is
//!   opened without a game), and the PS button, which opens RPCS3's Home menu in game, is Start + Select for players
//!   1-4 instead of RPCS3's "Guide, or Start + Back": Guide is PlayOut's home button. RPCS3 restores the handler's
//!   defaults before loading Default.yml, so a `Config:` with only the PS Button keeps every other button's mapping.

use std::io;
use std::path::Path;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::{Captures, Regex};

use super::big_picture::{new_since, BIG_PICTURE_VERSION};
use super::keys::read_lines;
use super::types::PresetContext;
use crate::emulator_setup::ini::{set_ini_values, IniStyle, SetIniValuesOptions};

const PLAYERS: u32 = 4;

/// The PS button (RPCS3's Home menu in game): Start + Select only. RPCS3's XInput default is "Guide, or Start + Back"
/// (xinput_pad_handler.cpp), and Guide is PlayOut's home button. A combo joins buttons with '&', alternatives with
/// ','.
pub const PS_BUTTON: &str = "Start&Back";

const BIG_PICTURE_KEY: &str = "Start Big Picture Mode on boot";

// PORT-NOTE: JavaScript's multiline `^`/`$` also stop at a `\r`; the `R` flag (CRLF mode) gives these patterns the
// same line ends, so a file with CRLF line endings keeps them.

/// `/^([ \t]*PS Button:[ \t]*)(.*?)([ \t]*)$/gm`
static PS_BUTTON_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?mR)^([ \t]*PS Button:[ \t]*)(.*?)([ \t]*)$").expect("valid regex")
});

/// `^([ \t]*)Start Big Picture Mode on boot:[ \t]*(\S*)[ \t]*$` (m)
static BIG_PICTURE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?mR)^([ \t]*){BIG_PICTURE_KEY}:[ \t]*(\S*)[ \t]*$"
    ))
    .expect("valid regex")
});

/// `/^Miscellaneous:[ \t]*(?=\r?$)/m`
static MISCELLANEOUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?mR)^Miscellaneous:[ \t]*$").expect("valid regex"));

/// `/^\r?\n([ \t]+)\S/`
static NEXT_INDENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\r?\n([ \t]+)\S").expect("valid regex"));

/// `/^\s+global:\s*(.*?)\s*$/`
static GLOBAL_PROFILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+global:\s*(.*?)\s*$").expect("valid regex"));

/// `/^([ \t]*)Start games in fullscreen mode:[ \t]*false[ \t]*$/m`
static FULLSCREEN_OFF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?mR)^([ \t]*)Start games in fullscreen mode:[ \t]*false[ \t]*$")
        .expect("valid regex")
});

/// The Default.yml PlayOut writes (LF, the Device value quoted: an unquoted ` #1` would be a YAML comment).
pub fn rpcs3_input_config() -> String {
    let mut lines: Vec<String> = Vec::new();
    for p in 1..=PLAYERS {
        lines.push(format!("Player {p} Input:"));
        lines.push("  Handler: XInput".to_string());
        lines.push(format!("  Device: \"XInput Pad #{p}\""));
        lines.push("  Config:".to_string());
        lines.push(format!("    PS Button: {PS_BUTTON}"));
    }
    lines.join("\n") + "\n"
}

/// The Default.yml PlayOut wrote before the Start + Select menu (presets version 1).
fn legacy_input_config() -> String {
    let mut lines: Vec<String> = Vec::new();
    for p in 1..=PLAYERS {
        lines.push(format!("Player {p} Input:"));
        lines.push("  Handler: XInput".to_string());
        lines.push(format!("  Device: \"XInput Pad #{p}\""));
    }
    lines.join("\n") + "\n"
}

/// `value.replace(/^(["'])(.*)\1$/, '$2')`: a value wrapped in one pair of matching quotes, without them.
fn unquote(value: &str) -> &str {
    let mut chars = value.chars();
    match (chars.next(), chars.next_back()) {
        (Some(first), Some(last))
            if (first == '"' || first == '\'')
                && first == last
                // `.` does not cross a line break.
                && !chars.as_str().contains(['\n', '\r', '\u{2028}', '\u{2029}']) =>
        {
            chars.as_str()
        }
        _ => value,
    }
}

/// A button string as RPCS3 reads it: a set of combos, each a set of buttons.
fn combos(value: &str) -> String {
    let mut combos: Vec<String> = unquote(value)
        .split(',')
        .map(|c| {
            let mut buttons: Vec<&str> = c
                .split('&')
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .collect();
            buttons.sort();
            buttons.join("&")
        })
        .filter(|c| !c.is_empty())
        .collect();
    combos.sort();
    combos.join(",")
}

/// RPCS3's own XInput PS button, in any order RPCS3 may have written it.
static DEFAULT_PS: LazyLock<String> = LazyLock::new(|| combos("Guide,Start&Back"));

/// Moves every PS button still at RPCS3's XInput default to Start + Select (a Default.yml the Pad Settings dialog
/// wrote). A PS button the user changed stays. Returns the new text, or `None` when nothing changed.
pub fn free_guide_from_ps_button(text: &str) -> Option<String> {
    let mut changed = false;
    let next = PS_BUTTON_LINE.replace_all(text, |m: &Captures| {
        if combos(&m[2]) != *DEFAULT_PS {
            return m[0].to_string();
        }
        changed = true;
        format!("{}{PS_BUTTON}{}", &m[1], &m[3])
    });
    changed.then(|| next.into_owned())
}

/// Turns on "Start Big Picture Mode on boot" in config.yml (in `Miscellaneous:`), creating the file when RPCS3 never
/// wrote one: RPCS3 fills every missing key with its default. Returns the new text, or `None` when it was already on.
pub fn with_big_picture(text: Option<&str>) -> Option<String> {
    let key = BIG_PICTURE_KEY;
    let Some(text) = text else {
        return Some(format!("Miscellaneous:\n  {key}: true\n"));
    };
    if let Some(m) = BIG_PICTURE_LINE.captures(text) {
        if &m[2] == "true" {
            return None;
        }
        let whole = m.get(0).expect("the whole match");
        return Some(format!(
            "{}{}{key}: true{}",
            &text[..whole.start()],
            &m[1],
            &text[whole.end()..]
        ));
    }
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let Some(section) = MISCELLANEOUS.find(text) else {
        let gap = if text.ends_with('\n') || text.is_empty() {
            ""
        } else {
            eol
        };
        return Some(format!("{text}{gap}Miscellaneous:{eol}  {key}: true{eol}"));
    };
    let after = section.end();
    let indent = NEXT_INDENT
        .captures(&text[after..])
        .map_or("  ", |m| m.get(1).map_or("  ", |g| g.as_str()));
    Some(format!(
        "{}{eol}{indent}{key}: true{}",
        &text[..after],
        &text[after..]
    ))
}

/// The profile active_input_configurations.yml selects for 'global', or `None` when the file or the entry is missing
/// or empty (RPCS3 then falls back to Default).
async fn active_global_profile(file: &Path) -> anyhow::Result<Option<String>> {
    let Some(lines) = read_lines(file).await? else {
        return Ok(None);
    };
    for line in &lines {
        let Some(m) = GLOBAL_PROFILE.captures(line) else {
            continue;
        };
        let value = unquote(&m[1]).trim();
        return Ok((!value.is_empty()).then(|| value.to_string()));
    }
    Ok(None)
}

async fn exists(file: &Path) -> bool {
    tokio::fs::metadata(file).await.is_ok()
}

/// `fs.readFile(file, 'utf8')` (invalid sequences become U+FFFD).
async fn read_text(file: &Path) -> io::Result<String> {
    let bytes = tokio::fs::read(file).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// [`read_text`], `None` when the file does not exist.
async fn read_text_if_exists(file: &Path) -> io::Result<Option<String>> {
    match read_text(file).await {
        Ok(text) => Ok(Some(text)),
        Err(err) if crate::util::fs::is_missing(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let e = ctx.emu_dir.as_path();
    let log = &ctx.log;
    let config_dir = e.join("config");

    // Controllers: only when no pad configuration exists yet.
    let input_dir = config_dir.join("input_configs");
    let profile = active_global_profile(&input_dir.join("active_input_configurations.yml")).await?;
    let default_yml = input_dir.join("global").join("Default.yml");
    match profile {
        Some(profile) if profile.to_lowercase() != "default" => {
            log.info(format!(
                "RPCS3 uses the input profile \"{profile}\"; controllers left as they are"
            ));
        }
        _ => {
            if exists(&default_yml).await {
                if new_since(ctx, BIG_PICTURE_VERSION) {
                    // Once: the Home menu moves from Guide (PlayOut's home button) to Start + Select, in the file
                    // PlayOut wrote before, or wherever the PS button is still RPCS3's default.
                    let text = read_text(&default_yml).await?;
                    let next = if text.replace("\r\n", "\n") == legacy_input_config() {
                        Some(rpcs3_input_config())
                    } else {
                        free_guide_from_ps_button(&text)
                    };
                    match next {
                        Some(next) if next != text => {
                            tokio::fs::write(&default_yml, next).await?;
                            log.info("RPCS3: Start + Select opens the Home menu");
                        }
                        _ => {
                            log.info("RPCS3 already has a controller configuration; left as it is")
                        }
                    }
                } else {
                    log.info("RPCS3 already has a controller configuration; left as it is");
                }
            } else {
                tokio::fs::create_dir_all(input_dir.join("global")).await?;
                tokio::fs::write(&default_yml, rpcs3_input_config()).await?;
                log.info(
                    "RPCS3 players 1-4 set to XInput Pad #1-#4; Start + Select opens the Home menu",
                );
            }
        }
    }

    let config_yml = config_dir.join("config.yml");
    // Big Picture when RPCS3 is opened by itself (a game PlayOut starts with --no-gui boots without it), once.
    if new_since(ctx, BIG_PICTURE_VERSION) {
        let current = read_text_if_exists(&config_yml).await?;
        if let Some(next) = with_big_picture(current.as_deref()) {
            tokio::fs::create_dir_all(&config_dir).await?;
            tokio::fs::write(&config_yml, next).await?;
            log.info("RPCS3 set to start in Big Picture mode");
        }
    }

    // Fullscreen: the default is already true; only an existing file that turned it off is changed.
    if ctx.first_time {
        if let Some(text) = read_text_if_exists(&config_yml).await? {
            let next = FULLSCREEN_OFF.replace(&text, "${1}Start games in fullscreen mode: true");
            if next != text {
                tokio::fs::write(&config_yml, next.as_bytes()).await?;
                log.info("RPCS3 set to start games in fullscreen");
            }
        }
    }

    // Needed for fullscreen launches: the Welcome dialog would block (and on close quit) every `--no-gui` start.
    let mut values: IndexMap<String, String> = IndexMap::new();
    values.insert("infoBoxEnabledWelcome".into(), "false".into());
    set_ini_values(
        e.join("GuiConfigs").join("CurrentSettings.ini"),
        "main_window",
        &values,
        Some(SetIniValuesOptions {
            style: Some(IniStyle::Tight),
            ..Default::default()
        }),
    )
    .await?;
    Ok(())
}
