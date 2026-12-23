use std::collections::HashSet;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

use crate::emulator_setup::types::ResolvedDownload;

/// PresentMon (Intel's GameTechDev/PresentMon console application, MIT): what the power helper runs to measure a
/// game's frame rate for Dynamic TDP. It reads the DXGI / D3D9 / Vulkan present events from ETW, which needs
/// administrator rights; the helper runs as SYSTEM, so PlayOut never elevates for it.
///
/// Pinned: one release, one asset, its SHA-256 (from the GitHub release's own digest). The install downloads it into
/// PlayOut's cache, the elevated install copies it into the admin-only helper folder as PresentMon.exe and checks the
/// hash there, and the helper checks the hash again (with the file open, deny-write) before every start. Updating it =
/// changing these constants (the helper.ps1 text changes with them, so the install state turns 'outdated' and the
/// next install brings the new copy).
pub const PRESENTMON_VERSION: &str = "v2.6.0";

/// The pinned asset's SHA-256 (lower-case hex).
// PORT-NOTE: added. `PRESENTMON_DOWNLOAD.sha256` is an `Option<String>` in Rust (ResolvedDownload); code that needs
// the text itself (the helper's C#) can take this constant.
pub const PRESENTMON_SHA256: &str =
    "b2a706bc6ad475749e3b7e3409263aa1e6906d45bdcf993f6dbc0f660188f1af";

// PORT-NOTE: a lazily built value instead of a constant: ResolvedDownload owns its strings.
pub static PRESENTMON_DOWNLOAD: LazyLock<ResolvedDownload> = LazyLock::new(|| {
    ResolvedDownload {
    version: PRESENTMON_VERSION.to_string(),
    url:
        "https://github.com/GameTechDev/PresentMon/releases/download/v2.6.0/PresentMon-2.6.0-x64.exe"
            .to_string(),
    file_name: "PresentMon-2.6.0-x64.exe".to_string(),
    sha256: Some(PRESENTMON_SHA256.to_string()),
    size: Some(980_320),
}
});

/// The name the copy has in the helper folder.
pub const PRESENTMON_FILE: &str = "PresentMon.exe";

/// The ETW session the helper's PresentMon uses (stopped first if a crashed run left it behind).
pub const PRESENTMON_SESSION: &str = "PlayOutFps";

/// The command line (README-ConsoleApplication.md of v2.6.0): CSV rows on stdout only, no console table, a session of
/// its own that replaces a stale one, and no GPU, input or display tracking (only the present-to-present interval is
/// used, so the cheapest capture). Every process is captured (--process_id takes one pid, a game may present from a
/// child); the helper keeps the rows of the pids it was given.
pub const PRESENTMON_ARGS: [&str; 8] = [
    "--output_stdout",
    "--no_console_stats",
    "--session_name",
    PRESENTMON_SESSION,
    "--stop_existing_session",
    "--no_track_gpu",
    "--no_track_input",
    "--no_track_display",
];

/// The rolling window the frame rate is measured over, ms.
pub const FPS_WINDOW_MS: i64 = 1500;

/// A pid needs at least this many presents in the window to count (a burst of a few is not a frame rate).
pub const FPS_MIN_FRAMES: usize = 5;

/// The CSV columns used (matched case-insensitively: 1.x wrote msBetweenPresents, 2.x MsBetweenPresents).
pub const PID_COLUMN: &str = "ProcessID";
pub const INTERVAL_COLUMN: &str = "MsBetweenPresents";

/// `Number.parseInt(text, 10)`: leading whitespace, a sign, then as many digits as there are; None for NaN.
fn js_parse_int(text: &str) -> Option<i64> {
    let s = text.trim_start();
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let end = digits
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    // More digits than an i64 holds is no process id: no pid in the set matches it.
    let n: i64 = digits[..end].parse().ok()?;
    Some(if negative { -n } else { n })
}

static JS_DECIMAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[+-]?(?:\d+\.?\d*(?:[eE][+-]?\d+)?|\.\d+(?:[eE][+-]?\d+)?)$")
        .expect("valid regex")
});

/// `Number(text)`: NaN for anything that is not a JavaScript numeric literal; the empty string is 0.
fn js_number(text: &str) -> f64 {
    let s = text.trim();
    if s.is_empty() {
        return 0.0;
    }
    match s {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let radix = |digits: &str, radix: u32| -> f64 {
        if digits.is_empty() {
            return f64::NAN;
        }
        let mut value = 0f64;
        for c in digits.chars() {
            match c.to_digit(radix) {
                Some(d) => value = value * f64::from(radix) + f64::from(d),
                None => return f64::NAN,
            }
        }
        value
    };
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return radix(hex, 16);
    }
    if let Some(oct) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        return radix(oct, 8);
    }
    if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        return radix(bin, 2);
    }
    if !JS_DECIMAL.is_match(s) {
        return f64::NAN;
    }
    s.parse().unwrap_or(f64::NAN)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Frame {
    at: f64,
    ms: f64,
}

/// What [`FpsMeter::read`] gives: the busiest pid's rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FpsMeterReading {
    pub fps: f64,
    pub frame_time_ms: f64,
    pub pid: i64,
    pub frames: usize,
}

/// The twin of the helper's C# FpsMeter (csharp.rs): parses PresentMon's CSV stream and reports the frame rate of
/// the pid with the most presents in the last FPS_WINDOW_MS (ties: the higher rate), counting only pids with at
/// least FPS_MIN_FRAMES presents there, so a launcher or overlay's short burst never stands in for the game.
/// helper_csharp_tests.rs feeds both the same lines.
#[derive(Debug, Clone)]
pub struct FpsMeter {
    pids: HashSet<i64>,
    /// None until the header line was seen.
    pid_col: Option<usize>,
    ms_col: usize,
    header_length: usize,
    /// In the order the pids were first seen (a JS Map iterates in insertion order).
    frames: IndexMap<i64, Vec<Frame>>,
}

impl FpsMeter {
    pub fn new(pids: impl IntoIterator<Item = i64>) -> Self {
        FpsMeter {
            pids: pids.into_iter().collect(),
            pid_col: None,
            ms_col: 0,
            header_length: 0,
            frames: IndexMap::new(),
        }
    }

    /// One line of PresentMon's stdout, received at `now` (ms).
    pub fn push(&mut self, line: &str, now: f64) {
        let fields: Vec<&str> = line.split(',').collect();
        let Some(pid_col) = self.pid_col else {
            let names: Vec<String> = fields.iter().map(|f| f.trim().to_lowercase()).collect();
            let pid = names.iter().position(|n| *n == PID_COLUMN.to_lowercase());
            let ms = names
                .iter()
                .position(|n| *n == INTERVAL_COLUMN.to_lowercase());
            if let (Some(pid), Some(ms)) = (pid, ms) {
                self.pid_col = Some(pid);
                self.ms_col = ms;
                self.header_length = fields.len();
            }
            return;
        };
        // The application name (the first column) is the only one that can hold a comma.
        if fields.len() < self.header_length {
            return;
        }
        let shift = fields.len() - self.header_length;
        let at = |i: usize| -> &str {
            fields
                .get(if i > 0 { i + shift } else { i })
                .copied()
                .unwrap_or("")
        };
        let Some(pid) = js_parse_int(at(pid_col).trim()) else {
            return;
        };
        if !self.pids.contains(&pid) {
            return;
        }
        let ms = js_number(at(self.ms_col).trim());
        if !ms.is_finite() || ms <= 0.0 || ms > 5000.0 {
            return;
        }
        self.frames
            .entry(pid)
            .or_default()
            .push(Frame { at: now, ms });
        self.prune(now);
    }

    fn prune(&mut self, now: f64) {
        for list in self.frames.values_mut() {
            let stale = list
                .iter()
                .take_while(|f| now - f.at > FPS_WINDOW_MS as f64)
                .count();
            list.drain(..stale);
        }
    }

    /// The busiest pid's rate at `now`, or None when no pid has FPS_MIN_FRAMES frames in the window.
    pub fn read(&mut self, now: f64) -> Option<FpsMeterReading> {
        self.prune(now);
        let mut best: Option<FpsMeterReading> = None;
        for (&pid, list) in &self.frames {
            if list.len() < FPS_MIN_FRAMES {
                continue;
            }
            let sum: f64 = list.iter().map(|f| f.ms).sum();
            let frame_time_ms = sum / list.len() as f64;
            let fps = 1000.0 / frame_time_ms;
            let busier = match &best {
                None => true,
                Some(best) => {
                    list.len() > best.frames || (list.len() == best.frames && fps > best.fps)
                }
            };
            if busier {
                best = Some(FpsMeterReading {
                    fps,
                    frame_time_ms,
                    pid,
                    frames: list.len(),
                });
            }
        }
        best
    }
}
