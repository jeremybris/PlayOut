use chrono::{DateTime, Local, TimeZone};
use playout_shared::overlay_extras::PerfOverlayLevel;

use super::osd_text::{osd_text, OsdStats};

const FULL: OsdStats = OsdStats {
    fps: Some(119.6),
    frame_time_ms: Some(8.34),
    cpu_percent: Some(35.2),
    gpu_percent: Some(80.0),
    watts: Some(15.4),
    ram_percent: Some(61.5),
    battery_percent: Some(80.0),
};
const NONE: OsdStats = OsdStats {
    fps: None,
    frame_time_ms: None,
    cpu_percent: None,
    gpu_percent: None,
    watts: None,
    ram_percent: None,
    battery_percent: None,
};

/// `new Date(year, month - 1, day, hour, minute)`: a local time.
fn local(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Local> {
    Local
        .with_ymd_and_hms(year, month, day, hour, minute, 0)
        .earliest()
        .expect("a local time that exists")
}

fn at() -> DateTime<Local> {
    local(2026, 11, 14, 21, 4)
}

#[test]
fn level_1_is_the_frame_rate() {
    assert_eq!(
        osd_text(PerfOverlayLevel::Fps, &FULL, at(), true),
        "120 FPS"
    );
}

#[test]
fn level_2_adds_frame_time_cpu_gpu_and_watts() {
    assert_eq!(
        osd_text(PerfOverlayLevel::Detailed, &FULL, at(), true),
        "120 FPS\n8.3 ms  CPU 35%  GPU 80%  15 W"
    );
}

#[test]
fn level_3_adds_ram_battery_and_the_time_24_h_or_12_h() {
    assert_eq!(
        osd_text(PerfOverlayLevel::Full, &FULL, at(), true),
        "120 FPS\n8.3 ms  CPU 35%  GPU 80%  15 W\nRAM 62%  BAT 80%  21:04"
    );
    assert_eq!(
        osd_text(PerfOverlayLevel::Full, &FULL, at(), false)
            .split('\n')
            .nth(2),
        Some("RAM 62%  BAT 80%  9:04 PM")
    );
    assert!(osd_text(
        PerfOverlayLevel::Full,
        &FULL,
        local(2026, 1, 1, 0, 5),
        false
    )
    .split('\n')
    .nth(2)
    .is_some_and(|line| line.contains("12:05 AM")));
    // The same moment given in UTC (as the overlay's extras pass it) reads as the PC's local time.
    assert_eq!(
        osd_text(
            PerfOverlayLevel::Full,
            &FULL,
            at().with_timezone(&chrono::Utc),
            true
        )
        .split('\n')
        .nth(2),
        Some("RAM 62%  BAT 80%  21:04")
    );
}

#[test]
fn shows_a_dash_for_missing_values_and_never_a_temperature() {
    let text = osd_text(PerfOverlayLevel::Full, &NONE, at(), true);
    assert_eq!(text, "— FPS\n— ms  CPU —  GPU —  — W\nRAM —  BAT —  21:04");
    let lower = text.to_lowercase();
    assert!(!text.contains('°') && !lower.contains("temp"));
}
