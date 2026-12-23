//! The performance overlay's text, drawn by RTSS from PlayOut's OSD slot (szOSDEx). PlayOut's own levels:
//!
//! ```text
//!   1  120 FPS
//!   2  120 FPS
//!      8.3 ms  CPU 35%  GPU 80%  15 W
//!   3  (level 2, then) RAM 62%  BAT 80%  21:04
//! ```
//!
//! Missing values show '—'. No temperatures (nothing on this PC reads them reliably). Plain text only: RTSS draws it
//! with its own font and colours, and the text reads the same with or without RTSS's tags.

use chrono::{DateTime, Local, TimeZone, Timelike};
use playout_shared::overlay_extras::PerfOverlayLevel;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OsdStats {
    pub fps: Option<f64>,
    pub frame_time_ms: Option<f64>,
    pub cpu_percent: Option<f64>,
    pub gpu_percent: Option<f64>,
    pub watts: Option<f64>,
    pub ram_percent: Option<f64>,
    pub battery_percent: Option<f64>,
}

const DASH: &str = "—";
const GAP: &str = "  ";

/// `typeof n === 'number' && Number.isFinite(n)`.
fn ok(n: Option<f64>) -> Option<f64> {
    n.filter(|n| n.is_finite())
}

/// `String(Math.round(n))`: halves go up, and -0 reads '0'.
fn rounded(n: f64) -> String {
    let r = (n + 0.5).floor();
    if r.abs() < 1e15 {
        (r as i64).to_string()
    } else {
        // Beyond what a reading can be; JavaScript would switch to an exponent from 1e21 on.
        format!("{r}")
    }
}

/// `n.toFixed(1)`: a value exactly between two tenths (x.25, x.75) goes up, where Rust's formatting goes to the even
/// digit.
fn to_fixed_1(n: f64) -> String {
    let tie = (n * 4.0).fract() == 0.0 && (n * 2.0).fract() != 0.0;
    if tie && n.abs() < 1e15 {
        format!("{:.1}", (n * 10.0).ceil() / 10.0)
    } else {
        format!("{n:.1}")
    }
}

fn whole(n: Option<f64>, suffix: &str) -> String {
    match ok(n) {
        Some(n) => format!("{}{suffix}", rounded(n)),
        None => format!("{DASH}{suffix}"),
    }
}

fn percent(label: &str, n: Option<f64>) -> String {
    match ok(n) {
        Some(n) => format!("{label} {}%", rounded(n.clamp(0.0, 100.0))),
        None => format!("{label} {DASH}"),
    }
}

/// The time of day as the PC's clock shows it (`now` in its own time zone).
fn clock<Tz: TimeZone>(now: &DateTime<Tz>, clock24h: bool) -> String {
    let m = now.minute();
    let h = now.hour();
    if clock24h {
        return format!("{h:02}:{m:02}");
    }
    let h12 = if h % 12 == 0 { 12 } else { h % 12 };
    format!("{h12}:{m:02} {}", if h < 12 { "AM" } else { "PM" })
}

/// RTSS OSD text (szOSDEx) for a level; missing values show '—'. No temperatures.
///
/// PORT-NOTE: TS took the level as `1 | 2 | 3` and a `Date`, whose hours and minutes are the PC's local time: any
/// `DateTime` is taken here and read in the local time zone. `PerfOverlayLevel::Off` (not a level TS accepted) gives
/// the first line only, as any level below 2 did.
pub fn osd_text<Tz: TimeZone>(
    level: PerfOverlayLevel,
    s: &OsdStats,
    now: DateTime<Tz>,
    clock24h: bool,
) -> String {
    let level = level.as_u8();
    let mut lines = vec![whole(s.fps, " FPS")];
    if level >= 2 {
        let ft = match ok(s.frame_time_ms).filter(|ms| *ms > 0.0) {
            Some(ms) => format!("{} ms", to_fixed_1(ms)),
            None => format!("{DASH} ms"),
        };
        lines.push(
            [
                ft,
                percent("CPU", s.cpu_percent),
                percent("GPU", s.gpu_percent),
                whole(s.watts, " W"),
            ]
            .join(GAP),
        );
    }
    if level >= 3 {
        lines.push(
            [
                percent("RAM", s.ram_percent),
                percent("BAT", s.battery_percent),
                clock(&now.with_timezone(&Local), clock24h),
            ]
            .join(GAP),
        );
    }
    lines.join("\n")
}
