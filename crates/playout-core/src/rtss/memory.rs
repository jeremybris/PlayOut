//! RivaTuner Statistics Server's shared memory ("RTSSSharedMemoryV2", SDK RTSSSharedMemory.h v2.x), as the native host
//! reads it (native_cs.rs PlayOutRtss.Snapshot): the pure parts that pick the game's entry and work out its frame rate.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::text::is_js_whitespace;

/// 'RTSS' as the header's first DWORD. RTSS writes 'DEAD' there when it exits.
pub const RTSS_SIGNATURE: u32 = 0x5254_5353;
/// App entry dwFlags bit RTSSHooks64.dll's UpdateProfiles sets: the hooked app reloads its profile.
pub const APPFLAG_PROFILE_UPDATE_REQUESTED: u32 = 0x1000_0000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RtssAppEntry {
    pub pid: u32,
    /// The program's full path (ANSI, as RTSS stores it).
    pub name: String,
    pub flags: u32,
    /// The frame rate window: RTSS counts `frames` between `time0` and `time1` (ms ticks).
    pub time0: u32,
    pub time1: u32,
    pub frames: u32,
    /// The last frame's time, microseconds.
    pub frame_time_us: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RtssSnapshot {
    /// dwVersion, e.g. 0x00020015 for v2.21.
    pub version: u32,
    /// dwLastForegroundAppProcessID (v2.16+); None on older versions or when 0.
    #[serde(default)]
    pub foreground_pid: Option<u32>,
    /// The entries in use (pid != 0).
    #[serde(default)]
    pub apps: Vec<RtssAppEntry>,
    /// The system's millisecond tick (GetTickCount) when the snapshot was read: the clock of time0/time1. Absent from
    /// older native hosts; with it, an entry whose window ended long ago (the game stopped presenting) is not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick: Option<u32>,
}

/// An app entry whose last frame window ended longer ago than this, ms, has stopped presenting (hung, paused, minimized).
pub const RTSS_STALE_MS: u32 = 2_500;

/// ms from `time1` to `tick` (32-bit ticks, wrap-around included); 0 when time1 is a little ahead (a racing read).
fn age_ms(time1: u32, tick: u32) -> u32 {
    let age = tick.wrapping_sub(time1);
    if age > 0x8000_0000 {
        0
    } else {
        age
    }
}

/// 1000*frames/(time1-time0); None without a valid window, or (with the snapshot's `tick`) when the window ended more
/// than RTSS_STALE_MS ago: RTSS only updates it from the game's Present calls, so a game that stopped presenting would
/// otherwise keep its last rate. Rounded to 0.1.
pub fn app_fps(e: &RtssAppEntry, tick: Option<u32>) -> Option<f64> {
    if e.time0 == 0 || e.time1 <= e.time0 || e.frames == 0 {
        return None;
    }
    if let Some(tick) = tick {
        if age_ms(e.time1, tick) > RTSS_STALE_MS {
            return None;
        }
    }
    let fps = (1000.0 * f64::from(e.frames)) / f64::from(e.time1 - e.time0);
    if !fps.is_finite() || fps <= 0.0 || fps > 100_000.0 {
        return None;
    }
    // Math.round: halves go up.
    Some((fps * 10.0 + 0.5).floor() / 10.0)
}

/// The game's entry: one whose pid is in `pids` (preferring foreground_pid, then the highest fps); else, when `pids`
/// is empty, the foreground entry (foreground_pid). None when none has frames.
pub fn pick_game_entry<'a>(s: &'a RtssSnapshot, pids: &[u32]) -> Option<&'a RtssAppEntry> {
    let fps = |a: &RtssAppEntry| app_fps(a, s.tick);
    let measured = || s.apps.iter().filter(|a| fps(a).is_some());
    // `!s.foregroundPid`: 0 is no foreground program either.
    let foreground = s.foreground_pid.filter(|&pid| pid != 0);
    if pids.is_empty() {
        let foreground = foreground?;
        return measured().find(|a| a.pid == foreground);
    }
    let ours: Vec<&RtssAppEntry> = measured().filter(|a| pids.contains(&a.pid)).collect();
    if ours.is_empty() {
        return None;
    }
    if let Some(fg) = foreground.and_then(|pid| ours.iter().copied().find(|a| a.pid == pid)) {
        return Some(fg);
    }
    // The first of the highest rate (a later entry wins only when strictly faster).
    ours.into_iter().reduce(|best, a| {
        if fps(a).unwrap_or(0.0) > fps(best).unwrap_or(0.0) {
            a
        } else {
            best
        }
    })
}

/// 'C:\Games\X\Game.exe' -> 'Game.exe' (either slash).
pub fn exe_base_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

/// RTSS per-exe profile names PlayOut may write: a bare *.exe file name, no path, no '..', not 'Global'.
pub fn is_profile_exe(name: &str) -> bool {
    // /^[^\\/:*?"<>|\x00-\x1f]{1,200}\.exe$/i (control characters cannot be in a file name). '.exe' is ASCII, so
    // cutting 4 bytes off a name that ends with it stays on a character boundary.
    let Some(split) = name.len().checked_sub(4) else {
        return false;
    };
    if !name.is_char_boundary(split) || !name[split..].eq_ignore_ascii_case(".exe") {
        return false;
    }
    let stem = &name[..split];
    // {1,200} counts UTF-16 units, as JavaScript does.
    let units = stem.encode_utf16().count();
    if !(1..=200).contains(&units) {
        return false;
    }
    if stem
        .chars()
        .any(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c <= '\u{1f}')
    {
        return false;
    }
    // Dots only ('...exe') or a parent reference ('..x.exe') never name a program; nor does a leading space.
    !stem.chars().all(|c| c == '.' || is_js_whitespace(c))
        && !stem.contains("..")
        && !name.chars().next().is_some_and(is_js_whitespace)
}

/// `typeof x === 'number' && Number.isInteger(x) && x >= 0 && x <= 0xffffffff`.
fn u32_of(x: Option<&Value>) -> Option<u32> {
    let Value::Number(n) = x? else {
        return None;
    };
    if let Some(u) = n.as_u64() {
        return u32::try_from(u).ok();
    }
    let f = n.as_f64()?;
    (f.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&f)).then_some(f as u32)
}

/// The snapshot as the native host answers it (JSON "null" or the object); None when not a valid snapshot.
pub fn parse_rtss_snapshot(raw: &Value) -> Option<RtssSnapshot> {
    let parsed;
    let value = match raw {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text).ok()?;
            &parsed
        }
        other => other,
    };
    let v = value.as_object()?;
    let version = u32_of(v.get("version"))?;
    let fg = u32_of(v.get("foregroundPid"));
    let mut apps = Vec::new();
    for item in v
        .get("apps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        // An array is an object to JavaScript too, but has no pid.
        let Some(a) = item.as_object() else {
            continue;
        };
        let Some(pid) = u32_of(a.get("pid")).filter(|&pid| pid != 0) else {
            continue;
        };
        apps.push(RtssAppEntry {
            pid,
            name: a
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            flags: u32_of(a.get("flags")).unwrap_or(0),
            time0: u32_of(a.get("time0")).unwrap_or(0),
            time1: u32_of(a.get("time1")).unwrap_or(0),
            frames: u32_of(a.get("frames")).unwrap_or(0),
            frame_time_us: u32_of(a.get("frameTimeUs")).unwrap_or(0),
        });
    }
    Some(RtssSnapshot {
        version,
        foreground_pid: fg.filter(|&pid| pid != 0),
        apps,
        tick: u32_of(v.get("tick")),
    })
}
