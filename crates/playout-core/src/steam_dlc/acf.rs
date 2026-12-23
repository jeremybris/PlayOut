// Steam's DLC choice in a game's appmanifest_<appid>.acf (text KeyValues), read and written without touching anything
// else in the file:
//   "AppState" { ...
//     "InstalledDepots" { "<depot>" { "manifest" "…" "size" "…" "dlcappid" "<dlc>" } }   content on disk
//     "UserConfig"      { "language" "english" "DisabledDLC" "1,2" }                     what the user asked for
//     "MountedConfig"   { "language" "english" "DisabledDLC" "1,2" }                     what Steam has applied
//   }
// The DisabledDLC key is absent when no DLC is turned off. Steam reads the file when it starts and writes it over
// while it runs, so the service only edits it with Steam closed (live-tested 2026-11-15).

use std::sync::LazyLock;

use regex::Regex;

use crate::home_button::steam_vdf::{find_vdf_key, remove_vdf_key_at, set_vdf_key_at};
use crate::util::vdf::{parse_vdf, vdf_get, vdf_number, vdf_string, VdfValue};

pub const USER_CONFIG_PATH: [&str; 2] = ["AppState", "UserConfig"];
pub const DISABLED_DLC_KEY: &str = "DisabledDLC";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcfDlcState {
    pub app_id: Option<i64>,
    pub state_flags: i64,
    /// `UserConfig.DisabledDLC`: the DLC the user turned off.
    pub user_disabled: Vec<i64>,
    /// `MountedConfig.DisabledDLC`: the DLC Steam has turned off.
    pub mounted_disabled: Vec<i64>,
    /// DLC with a depot in `InstalledDepots` (its content is on disk).
    pub installed_dlc: Vec<i64>,
}

/// `Number.isInteger(n) && n > 0`.
pub(super) fn positive_integer(n: f64) -> Option<i64> {
    (n.is_finite() && n.fract() == 0.0 && n > 0.0).then_some(n as i64)
}

/// JavaScript's `Number(text)` as a positive integer; None for anything else.
pub(super) fn positive_integer_text(text: &str) -> Option<i64> {
    vdf_number(&VdfValue::from(text)).and_then(positive_integer)
}

/// A comma list of app ids ("337840, 337841") as unique positive integers, in the order given.
pub fn parse_id_list(value: Option<&str>) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    for part in value.unwrap_or_default().split(',') {
        if let Some(n) = positive_integer_text(part) {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

fn same_block(path: &[String], want: &[&str]) -> bool {
    path.len() == want.len()
        && path
            .iter()
            .zip(want)
            .all(|(p, w)| p.to_lowercase() == w.to_lowercase())
}

fn id_list_at(state: &VdfValue, block: &str) -> Vec<i64> {
    parse_id_list(vdf_string(vdf_get(state, &[block, DISABLED_DLC_KEY])).as_deref())
}

/// The DLC state of one appmanifest. Fails on text that is not KeyValues or has no AppState.
pub fn read_acf_dlc(text: &str) -> anyhow::Result<AcfDlcState> {
    let parsed = parse_vdf(text)?;
    let Some(state) = vdf_get(&parsed, &["AppState"]).filter(|state| state.is_object()) else {
        anyhow::bail!("appmanifest: no AppState block");
    };
    let mut installed_dlc: Vec<i64> = Vec::new();
    if let Some(depots) = vdf_get(state, &["InstalledDepots"]).and_then(VdfValue::as_object) {
        for depot in depots.values().filter(|depot| depot.is_object()) {
            let dlc = vdf_number(vdf_get(depot, &["dlcappid"])).and_then(positive_integer);
            if let Some(dlc) = dlc.filter(|dlc| !installed_dlc.contains(dlc)) {
                installed_dlc.push(dlc);
            }
        }
    }
    Ok(AcfDlcState {
        app_id: vdf_number(vdf_get(state, &["appid"])).and_then(positive_integer),
        state_flags: vdf_number(vdf_get(state, &["StateFlags"])).unwrap_or(0.0) as i64,
        user_disabled: id_list_at(state, "UserConfig"),
        mounted_disabled: id_list_at(state, "MountedConfig"),
        installed_dlc,
    })
}

/// What [`write_user_disabled_dlc`] gives back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteUserDisabledDlcResult {
    pub text: String,
    pub changed: bool,
}

/// The acf text with `UserConfig.DisabledDLC` set to `disabled` (ascending, comma-separated), added (with the
/// UserConfig block when it is missing) or removed (an empty list), and every other byte left as it was. Only the
/// UserConfig key changes: the same key in MountedConfig is Steam's record of what it applied.
pub fn write_user_disabled_dlc(
    text: &str,
    disabled: &[i64],
) -> anyhow::Result<WriteUserDisabledDlcResult> {
    let mut ids: Vec<i64> = disabled.iter().copied().filter(|n| *n > 0).collect();
    ids.sort_unstable();
    ids.dedup();
    // The same DLC in another order is no change: Steam's own order stays.
    let found = find_vdf_key(text, DISABLED_DLC_KEY)?;
    if let Some(current) = found
        .iter()
        .find(|e| same_block(&e.path, &USER_CONFIG_PATH))
    {
        let mut have = parse_id_list(Some(&current.value));
        have.sort_unstable();
        if have == ids {
            return Ok(WriteUserDisabledDlcResult {
                text: text.to_string(),
                changed: false,
            });
        }
    }
    if ids.is_empty() {
        let result = remove_vdf_key_at(text, &USER_CONFIG_PATH, DISABLED_DLC_KEY)?;
        return Ok(WriteUserDisabledDlcResult {
            text: result.text,
            changed: result.changed,
        });
    }
    let value = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let result = set_vdf_key_at(text, &USER_CONFIG_PATH, DISABLED_DLC_KEY, &value)?;
    Ok(WriteUserDisabledDlcResult {
        text: result.text,
        changed: result.changed,
    })
}

/// StateFlags bits that mean Steam is downloading or writing the app right now: UpdateRunning (256), UpdateStarted
/// (1024), Preallocating (524288), Downloading (1048576), Staging (2097152), Committing (4194304). UpdatePaused (512)
/// wins over them (a paused download is not running); UpdateRequired (2) alone is an update waiting in the queue.
const ACTIVE_BITS: i64 = 256 | 1024 | 524288 | 1048576 | 2097152 | 4194304;
const PAUSED_BIT: i64 = 512;

pub fn is_downloading(state_flags: i64) -> bool {
    (state_flags & PAUSED_BIT) == 0 && (state_flags & ACTIVE_BITS) != 0
}

static STATE_FLAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i-u:"StateFlags")[\s\x{FEFF}]+"([0-9]+)""#).expect("static regex")
});

/// Whether an acf shows Steam downloading or updating the app now. Read with regular expressions rather than a full
/// parse: every manifest of every library is checked, and a half-written one must not fail.
pub fn acf_shows_download(text: &str) -> bool {
    STATE_FLAGS
        .captures(text)
        .and_then(|flags| flags[1].parse::<f64>().ok())
        // JavaScript's bit operations see the low 32 bits.
        .is_some_and(|flags| is_downloading((flags % 4_294_967_296.0) as i64))
}
