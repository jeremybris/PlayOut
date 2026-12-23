use std::path::Path;

use playout_shared::overlay::PadButton;
use serde_json::Value;

use super::io::{running_processes, win32_join, HomeButtonIo};
use crate::i18n::t_main;

/// Winhanced (a handheld companion app) reads the controller too: View + Menu opens Game Bar or its own overlay, and
/// it can take the Guide button. When PlayOut's combo overlaps one of those, both react to the same press, so
/// Settings shows a warning (the user's choice: warn, do not change Winhanced).
pub const WINHANCED_PROCESSES: [&str; 3] =
    ["WHService.exe", "Winhanced.exe", "WinhancedWatchdog.exe"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinhancedSettings {
    /// View + Menu opens Game Bar (or Winhanced's overlay). Winhanced's default is on.
    pub start_select_opens_game_bar: bool,
    pub guide_button_opens_overlay: bool,
    pub remap_guide_button: bool,
    /// Its overlay is used instead of Game Bar.
    pub use_in_app_overlay: bool,
}

const DEFAULTS: WinhancedSettings = WinhancedSettings {
    start_select_opens_game_bar: true,
    guide_button_opens_overlay: false,
    remap_guide_button: false,
    use_in_app_overlay: false,
};

/// appsettings.json's fields; a missing or unreadable file gives Winhanced's defaults.
pub fn parse_winhanced_settings(json: Option<&str>) -> WinhancedSettings {
    // An empty text is no file either (`json ? ... : {}`); text that is no JSON, or no object, gives the defaults.
    let raw: Option<serde_json::Map<String, Value>> = json
        .filter(|text| !text.is_empty())
        .and_then(|text| {
            serde_json::from_str::<Value>(text.strip_prefix('\u{FEFF}').unwrap_or(text)).ok()
        })
        .and_then(|parsed| match parsed {
            Value::Object(map) => Some(map),
            _ => None,
        });
    let flag = |name: &str, fallback: bool| -> bool {
        match raw.as_ref().and_then(|map| map.get(name)) {
            Some(Value::Bool(value)) => *value,
            _ => fallback,
        }
    };
    WinhancedSettings {
        start_select_opens_game_bar: flag(
            "StartSelectOpensGameBar",
            DEFAULTS.start_select_opens_game_bar,
        ),
        guide_button_opens_overlay: flag(
            "GuideButtonOpensOverlay",
            DEFAULTS.guide_button_opens_overlay,
        ),
        remap_guide_button: flag("RemapGuideButton", DEFAULTS.remap_guide_button),
        use_in_app_overlay: flag("UseInAppOverlay", DEFAULTS.use_in_app_overlay),
    }
}

/// Two shortcuts clash when pressing one also completes the other: one's buttons include all of the other's. So
/// View + Menu clashes with a combo of Menu alone, with View + Menu, and with View + Menu + A, but not with Menu + A.
fn overlaps(combo: &[PadButton], theirs: &[PadButton]) -> bool {
    if combo.is_empty() {
        return false;
    }
    theirs.iter().all(|b| combo.contains(b)) || combo.iter().all(|b| theirs.contains(b))
}

/// The warning for Settings, in one sentence; None when there is no clash.
pub fn winhanced_clash(combo: &[PadButton], settings: &WinhancedSettings) -> Option<String> {
    if (settings.guide_button_opens_overlay || settings.remap_guide_button)
        && overlaps(combo, &[PadButton::Guide])
    {
        return Some(t_main("mainApp.winhanced.home", None));
    }
    if settings.start_select_opens_game_bar && overlaps(combo, &[PadButton::View, PadButton::Menu])
    {
        return Some(if settings.use_in_app_overlay {
            t_main("mainApp.winhanced.viewMenuOverlay", None)
        } else {
            t_main("mainApp.winhanced.viewMenuGameBar", None)
        });
    }
    None
}

/// Winhanced's settings when it runs; None when it does not.
pub async fn detect_winhanced(io: &dyn HomeButtonIo) -> anyhow::Result<Option<WinhancedSettings>> {
    let names: Vec<String> = WINHANCED_PROCESSES.iter().map(|n| n.to_string()).collect();
    let running = running_processes(&io.run(), &names).await?;
    if running.is_empty() {
        return Ok(None);
    }
    let data = match io.env("LOCALAPPDATA").filter(|dir| !dir.is_empty()) {
        Some(local_app_data) => {
            let file = win32_join(&[&local_app_data, "Winhanced", "appsettings.json"]);
            // A file that cannot be read is no file (`.catch(() => null)`).
            io.read_file(Path::new(&file)).await.ok().flatten()
        }
        None => None,
    };
    let text = data.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    Ok(Some(parse_winhanced_settings(text.as_deref())))
}
