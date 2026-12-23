use serde_json::{json, Value};

use super::memory::{
    app_fps, exe_base_name, is_profile_exe, parse_rtss_snapshot, pick_game_entry, RtssAppEntry,
    RtssSnapshot,
};

fn entry(pid: u32, name: &str, fps: Option<u32>) -> RtssAppEntry {
    RtssAppEntry {
        pid,
        name: name.to_string(),
        flags: 0,
        time0: if fps.is_none() { 0 } else { 10_000 },
        time1: if fps.is_none() { 0 } else { 11_000 },
        frames: fps.unwrap_or(0),
        frame_time_us: match fps {
            Some(fps) if fps != 0 => (1_000_000.0 / f64::from(fps)).round() as u32,
            _ => 0,
        },
    }
}

fn pid_of(e: Option<&RtssAppEntry>) -> Option<u32> {
    e.map(|e| e.pid)
}

// --- appFps ---

#[test]
fn is_frames_per_second_over_the_window_to_0_1() {
    assert_eq!(app_fps(&entry(1, "a", Some(60)), None), Some(60.0));
    assert_eq!(
        app_fps(
            &RtssAppEntry {
                time0: 1000,
                time1: 1300,
                frames: 37,
                ..entry(1, "a", Some(0))
            },
            None
        ),
        Some(123.3)
    );
}

#[test]
fn is_null_once_the_window_ended_more_than_2_5_s_before_the_snapshot_the_game_stopped_presenting() {
    let e = entry(1, "a", Some(60)); // window 10 000 - 11 000
    assert_eq!(app_fps(&e, Some(11_500)), Some(60.0));
    assert_eq!(app_fps(&e, Some(13_500)), Some(60.0));
    assert_eq!(app_fps(&e, Some(13_501)), None);
    // time1 a little ahead of the tick (read while RTSS wrote it), and ticks that wrapped past 2^32.
    assert_eq!(app_fps(&e, Some(10_990)), Some(60.0));
    assert_eq!(
        app_fps(
            &RtssAppEntry {
                time0: 0xffff_ff00,
                time1: 0xffff_ffff,
                frames: 15,
                ..e.clone()
            },
            Some(500)
        ),
        Some(58.8)
    );
    let snap = RtssSnapshot {
        version: 0x20015,
        foreground_pid: Some(1),
        apps: vec![e],
        tick: Some(60_000),
    };
    assert_eq!(pick_game_entry(&snap, &[1]), None);
    assert_eq!(
        pid_of(pick_game_entry(
            &RtssSnapshot {
                tick: Some(12_000),
                ..snap.clone()
            },
            &[1]
        )),
        Some(1)
    );
}

#[test]
fn is_null_without_a_valid_window_or_frames() {
    assert_eq!(app_fps(&entry(1, "a", None), None), None);
    assert_eq!(
        app_fps(
            &RtssAppEntry {
                time1: 10_000,
                ..entry(1, "a", Some(60))
            },
            None
        ),
        None
    );
    assert_eq!(
        app_fps(
            &RtssAppEntry {
                time0: 0,
                ..entry(1, "a", Some(60))
            },
            None
        ),
        None
    );
    assert_eq!(
        app_fps(
            &RtssAppEntry {
                frames: 0,
                ..entry(1, "a", Some(60))
            },
            None
        ),
        None
    );
}

// --- pickGameEntry ---

fn pick_snap() -> RtssSnapshot {
    RtssSnapshot {
        version: 0x20015,
        foreground_pid: Some(300),
        apps: vec![
            entry(100, "C:\\Games\\Launcher.exe", Some(30)),
            entry(200, "C:\\Games\\Game.exe", Some(90)),
            entry(300, "C:\\Games\\Game2.exe", Some(60)),
            entry(400, "C:\\Tools\\Idle.exe", None),
        ],
        tick: None,
    }
}

#[test]
fn prefers_the_foreground_pid_among_the_game_pids_then_the_highest_rate() {
    let snap = pick_snap();
    assert_eq!(pid_of(pick_game_entry(&snap, &[100, 200, 300])), Some(300));
    assert_eq!(pid_of(pick_game_entry(&snap, &[100, 200])), Some(200));
    assert_eq!(pid_of(pick_game_entry(&snap, &[100])), Some(100));
}

#[test]
fn takes_only_entries_with_frames() {
    let snap = pick_snap();
    assert_eq!(pick_game_entry(&snap, &[400]), None);
    assert_eq!(pick_game_entry(&snap, &[999]), None);
}

#[test]
fn falls_back_to_the_foreground_entry_without_pids() {
    let snap = pick_snap();
    assert_eq!(pid_of(pick_game_entry(&snap, &[])), Some(300));
    assert_eq!(
        pick_game_entry(
            &RtssSnapshot {
                foreground_pid: None,
                ..snap.clone()
            },
            &[]
        ),
        None
    );
    assert_eq!(
        pick_game_entry(
            &RtssSnapshot {
                foreground_pid: Some(400),
                ..snap.clone()
            },
            &[]
        ),
        None
    );
}

// --- names ---

#[test]
fn takes_the_file_name_of_either_slash() {
    assert_eq!(exe_base_name("C:\\Games\\X\\Game.exe"), "Game.exe");
    assert_eq!(exe_base_name("C:/Games/X/Game.exe"), "Game.exe");
    assert_eq!(exe_base_name("Game.exe"), "Game.exe");
}

#[test]
fn lets_through_bare_program_names_only() {
    for ok in [
        "Game.exe",
        "JWE3.exe",
        "OblivionRemastered-Win64-Shipping.exe",
        "my game (x64).EXE",
        "a.b.exe",
    ] {
        assert!(is_profile_exe(ok), "{ok}");
    }
    let long = format!("{}.exe", "a".repeat(201));
    for bad in [
        "Global",
        "Config",
        "Game",
        "..\\Global.exe",
        "../x.exe",
        "C:\\x.exe",
        "a/b.exe",
        "..exe",
        "...exe",
        ".exe",
        " x.exe",
        "x..y.exe",
        "a\u{0000}.exe",
        "x.exe.cfg",
        long.as_str(),
        "x?.exe",
    ] {
        assert!(!is_profile_exe(bad), "{bad}");
    }
}

// --- parseRtssSnapshot ---

#[test]
fn parses_the_native_json_and_keeps_used_entries_only() {
    let raw = json!({
        "version": 131093,
        "foregroundPid": 10008,
        "apps": [
            {
                "pid": 11416,
                "name": "C:\\X\\A.exe",
                "flags": 268500992,
                "time0": 1,
                "time1": 2,
                "frames": 3,
                "frameTimeUs": 4
            },
            { "pid": 0, "name": "unused" },
            "junk",
            { "pid": -1 }
        ]
    })
    .to_string();
    assert_eq!(
        parse_rtss_snapshot(&Value::String(raw)),
        Some(RtssSnapshot {
            version: 131093,
            foreground_pid: Some(10008),
            apps: vec![RtssAppEntry {
                pid: 11416,
                name: "C:\\X\\A.exe".to_string(),
                flags: 268500992,
                time0: 1,
                time1: 2,
                frames: 3,
                frame_time_us: 4,
            }],
            tick: None,
        })
    );
}

#[test]
fn keeps_the_tick_when_the_native_host_sends_it() {
    assert_eq!(
        parse_rtss_snapshot(&json!(
            "{\"version\":131093,\"foregroundPid\":0,\"tick\":4000000000,\"apps\":[]}"
        )),
        Some(RtssSnapshot {
            version: 131093,
            foreground_pid: None,
            apps: vec![],
            tick: Some(4_000_000_000),
        })
    );
}

#[test]
fn is_null_when_rtss_is_not_running_or_the_answer_is_not_a_snapshot() {
    assert_eq!(parse_rtss_snapshot(&json!("null")), None);
    assert_eq!(parse_rtss_snapshot(&Value::Null), None);
    assert_eq!(parse_rtss_snapshot(&json!("{nope")), None);
    assert_eq!(parse_rtss_snapshot(&json!({ "apps": [] })), None);
    assert_eq!(
        parse_rtss_snapshot(&json!({ "version": 0x20015, "foregroundPid": 0 })),
        Some(RtssSnapshot {
            version: 0x20015,
            foreground_pid: None,
            apps: vec![],
            tick: None,
        })
    );
}
