//! PPSSPP 1.20 (`memstick/PSP/SYSTEM/ppsspp.ini`; a partial file is safe, PPSSPP rewrites it in full on exit).
//!
//! Fullscreen: `[Graphics] FullScreen = True`. PPSSPP saves it on exit (Alt+Enter/F11 toggle it), so it is set only
//! the first time.
//!
//! Controller: nothing is written. Without a controls.ini PPSSPP's Windows defaults already map the XInput pad in slot
//! 1 (A=Cross, B=Circle, X=Square, Y=Triangle, LB/RB=L/R, Start, Back=Select, D-pad, left stick) next to the keyboard,
//! and the PSP is single-player. A partial controls.ini would be destructive: once `[ControlMapping]` exists, every
//! button missing from it is unmapped.
//!
//! Menu (big_picture.rs): PPSSPP's whole interface is controller-driven; its in-game menu is the pause screen. Start +
//! Select is added to `Pause` and Guide (PlayOut's home button) taken off it, only in a controls.ini PPSSPP wrote
//! itself (a complete one) and only while `Pause` is still PPSSPP's default. PPSSPP writes that file on its first
//! exit, so before then this step waits for the next launch. The command PlayOut launches games with passes
//! --pause-menu-exit, so the pause screen's last button quits back to PlayOut.

use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

use super::big_picture::{new_since, BIG_PICTURE_VERSION};
use super::types::{PresetContext, PresetDeferredError};
use crate::emulator_setup::ini::set_ini_values;

/// PPSSPP's own Windows `Pause` mapping (device-keycode, ',' between alternatives): Escape, LT, Guide, and others.
const DEFAULT_PAUSE: &str = "1-111,20-4034,20-3,20-4046,10-109,10-104,10-4034";
/// Guide on an XInput pad (device 20, keycode 3).
const GUIDE: &str = "20-3";
/// Start + Select on an XInput pad (Android keycodes 108 and 109; a chord joins its keys with ':').
pub const PAUSE_CHORD: &str = "20-108:20-109";

/// `/^([ \t]*Pause[ \t]*=[ \t]*)(.*?)([ \t]*)(\r?)$/m` (CRLF mode: as in JavaScript, a line also ends before a `\r`
/// and `.` does not match one).
static PAUSE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?mR)^([ \t]*Pause[ \t]*=[ \t]*)(.*?)([ \t]*)(\r?)$").expect("valid regex")
});

/// The `Pause` value with Start + Select in and Guide out; `None` when the value is not PPSSPP's default.
pub fn menu_pause(value: &str) -> Option<String> {
    if value.trim() != DEFAULT_PAUSE {
        return None;
    }
    let mut keys: Vec<&str> = DEFAULT_PAUSE.split(',').filter(|k| *k != GUIDE).collect();
    keys.push(PAUSE_CHORD);
    Some(keys.join(","))
}

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let system = ctx.emu_dir.join("memstick").join("PSP").join("SYSTEM");
    if ctx.first_time {
        let mut values: IndexMap<String, String> = IndexMap::new();
        values.insert("FullScreen".into(), "True".into());
        // `{ style: 'spaced' }` in the original: the default style, so no options are passed.
        set_ini_values(system.join("ppsspp.ini"), "Graphics", &values, None).await?;
    }
    if !new_since(ctx, BIG_PICTURE_VERSION) {
        return Ok(());
    }

    let file = system.join("controls.ini");
    let text = match tokio::fs::read(&file).await {
        // Node's 'utf8' decoding: invalid sequences become U+FFFD.
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) if crate::util::fs::is_missing(&err) => {
            // Fullscreen above is already written: a deferred first run is recorded, and the retry skips it.
            return Err(PresetDeferredError::new(
                "controls.ini does not exist yet (PPSSPP writes it when it first closes)",
            )
            .into());
        }
        Err(err) => return Err(err.into()),
    };
    let found = PAUSE_LINE
        .captures(&text)
        .and_then(|m| menu_pause(&m[2]).map(|next| (m, next)));
    let Some((m, next)) = found else {
        ctx.log
            .info("PPSSPP: the Pause mapping was changed; left as it is");
        return Ok(());
    };
    let whole = m.get(0).expect("the whole match");
    let replaced = format!(
        "{}{}{}{}{}{}",
        &text[..whole.start()],
        &m[1],
        next,
        &m[3],
        &m[4],
        &text[whole.end()..]
    );
    tokio::fs::write(&file, replaced).await?;
    ctx.log
        .info("PPSSPP: Start + Select opens the pause screen");
    Ok(())
}
