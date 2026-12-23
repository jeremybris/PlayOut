use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use parking_lot::Mutex;
use playout_shared::overlay::{DisplayMode, MediaAction, MediaSession, MediaSessionStatus};
use serde_json::{json, Value};

use super::native_cs::{MEMORY_CS, MEMORY_INIT, NATIVE_INIT};
use super::native_ops::{
    compare_modes, create_native_ops, hwnd_of, is_display_device, is_hwnd, is_trim_pid_list,
    map_playback_status, normalize_modes, parse_flagged, parse_foreground, parse_hdr_state,
    parse_media_session, parse_osd_result, parse_rtss_snapshot, parse_trim_result, DisplayModes,
    ForegroundWindow, HdrState, MonitorInfo, NativeOps, NativeOpsDeps, OsdResult, PsNativeOps,
    Rect, SetDisplayModeResult,
};
use crate::logger::Logger;
use crate::performance::memory::trim_cs::{TrimCounts, MAX_ELAPSED_MS, TRIM_CS_MAX_PIDS};
use crate::system::ps_worker::{PsRunOptions, PsRunner};

type Answer = Box<dyn Fn(&str) -> Result<Value> + Send + Sync>;

struct FakeRunner {
    scripts: Mutex<Vec<String>>,
    answer: Answer,
}

impl FakeRunner {
    fn last(&self) -> String {
        self.scripts.lock().last().cloned().unwrap_or_default()
    }

    fn count(&self) -> usize {
        self.scripts.lock().len()
    }
}

#[async_trait]
impl PsRunner for FakeRunner {
    async fn run(&self, script: &str, _options: Option<PsRunOptions>) -> Result<Value> {
        self.scripts.lock().push(script.to_string());
        (self.answer)(script)
    }
}

fn fake_runner(answer: impl Fn(&str) -> Result<Value> + Send + Sync + 'static) -> Arc<FakeRunner> {
    Arc::new(FakeRunner {
        scripts: Mutex::new(Vec::new()),
        answer: Box::new(answer),
    })
}

fn ops_with(runner: &Arc<FakeRunner>) -> PsNativeOps {
    create_native_ops(NativeOpsDeps {
        log: Logger::silent(),
        runner: Some(runner.clone()),
        idle_ms: None,
        keep_warm: None,
    })
}

fn broken_ops() -> PsNativeOps {
    ops_with(&fake_runner(|_| Err(anyhow!("boom"))))
}

fn fg() -> Value {
    json!({
        "hwnd": "8455804",
        "pid": 26340,
        "exe": "C:\\Games\\game.exe",
        "title": "Game \"1\"",
        "className": "UnityWndClass",
        "rect": { "x": 0, "y": 0, "width": 1920, "height": 1200 },
        "monitor": {
            "device": "\\\\.\\DISPLAY1",
            "rect": { "x": 0, "y": 0, "width": 1920, "height": 1200 },
            "workArea": { "x": 0, "y": 0, "width": 1920, "height": 1152 }
        },
        "fullscreen": true,
        "exclusive": false
    })
}

/// `{ ...FG, [key]: value }`.
fn fg_with(key: &str, value: Value) -> Value {
    let mut v = fg();
    v[key] = value;
    v
}

/// The counts of an answer, whatever integer types trim_cs.rs gives them.
fn counts(c: &TrimCounts) -> (i64, i64, i64, i64, Option<i64>) {
    (
        c.trimmed as i64,
        c.denied as i64,
        c.skipped as i64,
        c.gone as i64,
        c.ms.map(|ms| ms as i64),
    )
}

fn mode(width: i64, height: i64, hz: f64) -> DisplayMode {
    DisplayMode { width, height, hz }
}

// describe('hwndOf')

#[test]
fn reads_a_64_bit_little_endian_handle_as_decimal() {
    assert_eq!(hwnd_of(&8455804u64.to_le_bytes()).unwrap(), "8455804");
    // Only the low 32 bits count: a sign-extended handle reads the same as the C# side's unsigned spelling.
    assert_eq!(
        hwnd_of(&0xffff_ffff_8001_0a7cu64.to_le_bytes()).unwrap(),
        0x8001_0a7cu32.to_string()
    );
}

#[test]
fn reads_a_32_bit_handle_and_refuses_a_short_buffer() {
    assert_eq!(
        hwnd_of(&0x0081_0a7cu32.to_le_bytes()).unwrap(),
        0x0081_0a7cu32.to_string()
    );
    assert!(hwnd_of(&[0u8; 2]).is_err());
}

// describe('input checks')

#[test]
fn lets_through_only_decimal_handles_and_display_n_devices() {
    assert!(is_hwnd("8455804"));
    assert!(!is_hwnd("0"));
    assert!(!is_hwnd("1'); Remove-Item x; ('"));
    assert!(!is_hwnd("-5"));
    assert!(is_display_device("\\\\.\\DISPLAY1"));
    assert!(is_display_device("\\\\.\\DISPLAY12"));
    assert!(!is_display_device("\\\\.\\DISPLAY1'"));
    assert!(!is_display_device("DISPLAY1"));
}

// describe('parseForeground')

#[test]
fn parses_the_c_sharp_json_string() {
    let rect = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1200,
    };
    assert_eq!(
        parse_foreground(&Value::String(fg().to_string())),
        Some(ForegroundWindow {
            hwnd: "8455804".to_string(),
            pid: 26340,
            exe: "C:\\Games\\game.exe".to_string(),
            title: "Game \"1\"".to_string(),
            rect,
            monitor: Some(MonitorInfo {
                device: "\\\\.\\DISPLAY1".to_string(),
                rect,
                work_area: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1152
                },
            }),
            fullscreen: true,
            exclusive: false,
        })
    );
}

#[test]
fn keeps_a_window_without_a_monitor_and_rejects_nonsense() {
    let without = parse_foreground(&fg_with("monitor", Value::Null));
    assert!(without.is_some_and(|w| w.monitor.is_none()));
    assert_eq!(parse_foreground(&json!("null")), None);
    assert_eq!(parse_foreground(&Value::Null), None);
    assert_eq!(parse_foreground(&json!("{not json")), None);
    assert_eq!(parse_foreground(&fg_with("hwnd", json!("abc"))), None);
    assert_eq!(parse_foreground(&fg_with("rect", json!({ "x": 0 }))), None);
}

// describe('normalizeModes')

#[test]
fn keeps_32_bit_modes_once_each_largest_first_then_highest_rate() {
    let raw = json!({
        "current": { "width": 1920, "height": 1080, "hz": 144, "bpp": 32 },
        "modes": [
            { "width": 1280, "height": 720, "hz": 60, "bpp": 32 },
            { "width": 1920, "height": 1080, "hz": 60, "bpp": 32 },
            { "width": 1920, "height": 1080, "hz": 144, "bpp": 32 },
            { "width": 1920, "height": 1080, "hz": 144, "bpp": 32 },
            { "width": 1920, "height": 1080, "hz": 144, "bpp": 16 },
            { "width": 1920, "height": 1200, "hz": 60, "bpp": 32 },
            { "width": 640, "height": 480, "hz": 1, "bpp": 32 },
            { "width": "x", "height": 1, "hz": 1, "bpp": 32 }
        ]
    });
    assert_eq!(
        normalize_modes(&Value::String(raw.to_string())),
        Some(DisplayModes {
            current: mode(1920, 1080, 144.0),
            modes: vec![
                mode(1920, 1200, 60.0),
                mode(1920, 1080, 144.0),
                mode(1920, 1080, 60.0),
                mode(1280, 720, 60.0),
            ],
        })
    );
}

#[test]
fn orders_equal_pixel_counts_by_width() {
    let a = mode(1600, 1200, 60.0);
    let b = mode(1200, 1600, 60.0);
    let mut list = vec![b.clone(), a.clone()];
    list.sort_by(compare_modes);
    assert_eq!(list, vec![a, b]);
}

#[test]
fn returns_null_without_a_current_mode() {
    assert_eq!(normalize_modes(&json!("null")), None);
    assert_eq!(normalize_modes(&json!({ "modes": [] })), None);
}

// describe('media mapping')

#[test]
fn maps_playback_statuses() {
    assert_eq!(map_playback_status("Playing"), MediaSessionStatus::Playing);
    assert_eq!(map_playback_status("Paused"), MediaSessionStatus::Paused);
    assert_eq!(map_playback_status("Stopped"), MediaSessionStatus::Stopped);
    assert_eq!(map_playback_status("Closed"), MediaSessionStatus::Stopped);
    assert_eq!(map_playback_status("Changing"), MediaSessionStatus::Other);
    assert_eq!(map_playback_status(""), MediaSessionStatus::Other);
}

#[test]
fn parses_a_session_and_keeps_only_image_data_urls_as_art() {
    let raw = json!({
        "app": "Spotify.exe",
        "title": "Song",
        "artist": "Band",
        "album": null,
        "status": "Playing",
        "art": "data:image/jpeg;base64,/9j/",
        "canNext": true,
        "canPrevious": false
    });
    assert_eq!(
        parse_media_session(&raw),
        Some(MediaSession {
            app: "Spotify.exe".to_string(),
            title: "Song".to_string(),
            artist: "Band".to_string(),
            album: String::new(),
            status: MediaSessionStatus::Playing,
            art: Some("data:image/jpeg;base64,/9j/".to_string()),
            can_next: true,
            can_previous: false,
        })
    );
    let mut script_url = raw.clone();
    script_url["art"] = json!("javascript:alert(1)");
    assert_eq!(parse_media_session(&script_url).unwrap().art, None);
    assert_eq!(parse_media_session(&Value::Null), None);
}

// describe('createNativeOps with a fake runner')

#[tokio::test]
async fn builds_the_expected_calls_and_validates_input_before_any_script_runs() {
    let runner = fake_runner(|script| {
        Ok(if script.contains("Foreground()") {
            Value::String(fg().to_string())
        } else if script.contains("Activate(") {
            json!(true)
        } else if script.contains("DisplayModes(") {
            Value::String(
                json!({ "current": { "width": 1, "height": 1, "hz": 60, "bpp": 32 }, "modes": [] })
                    .to_string(),
            )
        } else if script.contains("SetDisplayMode(") {
            json!(-2)
        } else if script.contains("TrySkipNextAsync") {
            json!(true)
        } else {
            // GetCurrentSession, and anything else.
            Value::Null
        })
    });
    let ops = ops_with(&runner);
    assert_eq!(ops.foreground().await.unwrap().hwnd, "8455804");
    assert!(ops.focus("123").await);
    assert_eq!(runner.last(), "[PlayOutNative]::Activate('123')");
    assert!(!ops.focus("1; evil").await);
    assert_eq!(runner.last(), "[PlayOutNative]::Activate('123')");
    ops.restore("456").await;
    assert_eq!(runner.last(), "[PlayOutNative]::Activate('456')");

    assert_eq!(
        ops.display_modes("\\\\.\\DISPLAY2").await.unwrap().current,
        mode(1, 1, 60.0)
    );
    assert_eq!(
        runner.last(),
        "[PlayOutNative]::DisplayModes('\\\\.\\DISPLAY2')"
    );
    assert!(ops.display_modes("x'").await.is_err());

    assert_eq!(
        ops.set_display_mode("\\\\.\\DISPLAY1", &mode(1920, 1080, 120.0))
            .await
            .unwrap(),
        SetDisplayModeResult {
            ok: false,
            code: -2
        }
    );
    assert_eq!(
        runner.last(),
        "[PlayOutNative]::SetDisplayMode('\\\\.\\DISPLAY1', 1920, 1080, 120)"
    );
    // PORT-NOTE: the original passed a width of 1.5; a width is a whole number here, so the rate carries the
    // fraction (and a size of 0 is refused the same way).
    let sent = runner.count();
    assert!(ops
        .set_display_mode("\\\\.\\DISPLAY1", &mode(1, 1, 1.5))
        .await
        .is_err());
    assert!(ops
        .set_display_mode("\\\\.\\DISPLAY1", &mode(0, 1, 1.0))
        .await
        .is_err());
    assert_eq!(runner.count(), sent);

    ops.media_control(MediaAction::Next).await;
    assert!(runner.last().contains("$s.TrySkipNextAsync()"));
    assert_eq!(ops.media_session().await, None);
    ops.dispose();
}

#[tokio::test]
async fn turns_runner_failures_into_null_false_no_op_where_the_api_says_so() {
    let ops = broken_ops();
    assert_eq!(ops.foreground().await, None);
    assert!(!ops.focus("1").await);
    ops.restore("1").await;
    assert_eq!(ops.media_session().await, None);
    ops.media_control(MediaAction::Toggle).await;
    let err = ops.display_modes("\\\\.\\DISPLAY1").await.unwrap_err();
    assert!(err.to_string().contains("boom"));
}

#[tokio::test]
async fn trims_working_sets_through_play_out_memory_with_literal_pids_only() {
    let runner = fake_runner(|_| {
        Ok(json!(
            "{\"trimmed\":2,\"denied\":5,\"skipped\":1,\"gone\":0}"
        ))
    });
    let ops = ops_with(&runner);
    let listed_at: i64 = 1_700_000_000_000;
    assert_eq!(
        counts(
            &ops.trim_working_sets(&[1234, 5678], false, listed_at)
                .await
                .unwrap()
        ),
        (2, 5, 1, 0, None)
    );
    assert_eq!(
        runner.last(),
        "[PlayOutMemory]::Trim([int[]]@(1234, 5678), $false, [long]1700000000000)"
    );
    ops.trim_working_sets(&[], true, listed_at).await.unwrap();
    assert_eq!(
        runner.last(),
        "[PlayOutMemory]::Trim([int[]]@(), $true, [long]1700000000000)"
    );
    // How long the trim took, when the class says.
    let timed = ops_with(&fake_runner(|_| {
        Ok(json!(
            "{\"trimmed\":2,\"denied\":5,\"skipped\":1,\"gone\":0,\"ms\":87}"
        ))
    }));
    assert_eq!(
        counts(
            &timed
                .trim_working_sets(&[1234], false, listed_at)
                .await
                .unwrap()
        ),
        (2, 5, 1, 0, Some(87))
    );
    // Nothing but whole pids above 4 reaches the script, and never more than the C# takes.
    // PORT-NOTE: the original also tried 12.5, NaN and a string; a pid is an i64 here, so those cannot be written.
    let sent = runner.count();
    let too_many: Vec<i64> = (0..TRIM_CS_MAX_PIDS as i64 + 1)
        .map(|i| 8 + i * 4)
        .collect();
    let bad_lists: Vec<Vec<i64>> = vec![vec![4], vec![0], vec![-1], vec![1 << 31], too_many];
    for bad in &bad_lists {
        let err = ops
            .trim_working_sets(bad, false, listed_at)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Not a list of processes"),
            "{bad:?}"
        );
    }
    // Nor without the time the process list was read (a reused process id could be trimmed otherwise).
    // PORT-NOTE: 1.5, NaN, Infinity and a string cannot be written as an i64; a time past the safe integers stands
    // in for them.
    for bad in [0, -5, i64::MAX] {
        let err = ops
            .trim_working_sets(&[1234], false, bad)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Not a time"), "{bad}");
    }
    assert_eq!(runner.count(), sent);
    let most: Vec<i64> = (0..TRIM_CS_MAX_PIDS as i64).map(|i| 8 + i * 4).collect();
    assert!(is_trim_pid_list(&most));
}

#[tokio::test]
async fn throws_when_the_memory_class_did_not_answer_instead_of_reporting_a_trim_that_did_not_happen(
) {
    assert_eq!(
        counts(
            &parse_trim_result(&json!(
                "{\"trimmed\":0,\"denied\":0,\"skipped\":0,\"gone\":3}"
            ))
            .unwrap()
        ),
        (0, 0, 0, 3, None)
    );
    // A time that is not one is left out; the counts are still good. An absurd one is cut.
    for bad in ["-1", "\"87\"", "null", "true", "{}"] {
        let text = format!("{{\"trimmed\":1,\"denied\":0,\"skipped\":0,\"gone\":0,\"ms\":{bad}}}");
        assert_eq!(
            counts(&parse_trim_result(&Value::String(text)).unwrap()),
            (1, 0, 0, 0, None),
            "{bad}"
        );
    }
    assert_eq!(
        counts(&parse_trim_result(&json!("{\"trimmed\":1,\"ms\":1e12}")).unwrap()).4,
        Some(MAX_ELAPSED_MS as i64)
    );
    assert_eq!(
        counts(&parse_trim_result(&json!("{\"trimmed\":1,\"ms\":0}")).unwrap()).4,
        Some(0)
    );
    for bad in [
        Value::Null,
        json!(""),
        json!("nope"),
        json!("{}"),
        json!("{\"trimmed\":\"2\"}"),
        json!(7),
    ] {
        let err = parse_trim_result(&bad).unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{bad}");
    }
    let err = broken_ops()
        .trim_working_sets(&[1234], false, 1_700_000_000_000)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("boom"));
}

#[test]
fn compiles_the_memory_class_on_its_own_so_a_failure_leaves_the_other_classes_working() {
    assert!(MEMORY_INIT.contains("if (-not ('PlayOutMemory' -as [type]))"));
    assert!(MEMORY_INIT.contains("$global:PlayOutMemoryError"));
    assert!(NATIVE_INIT.contains(MEMORY_INIT.as_str()));
    assert!(MEMORY_CS.contains("public static class PlayOutMemory"));
    assert!(MEMORY_CS.contains("K32EmptyWorkingSet"));
    // The here-string it is compiled from ends exactly once.
    let ends: Vec<&str> = MEMORY_INIT
        .split('\n')
        .filter(|l| l.starts_with("'@"))
        .collect();
    assert_eq!(ends, vec!["'@"]);
}

// describe.skipIf(process.platform !== 'win32')('PlayOutMemory (compiled with Add-Type)')

#[cfg(windows)]
#[test]
fn compiles_as_the_worker_compiles_it_a_dry_run_opens_and_checks_and_trims_nothing() {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // Only TrimProcesses(..., dryRun: true) and Trim with no process at all are called: no working set is trimmed
    // on this PC.
    let script = [
        "$ErrorActionPreference = 'Stop'",
        MEMORY_INIT.as_str(),
        "if ($global:PlayOutMemoryError) { throw $global:PlayOutMemoryError }",
        "$r = @{}",
        "$r.counts = [PlayOutMemory]::TrimProcesses([int[]]@([int]$env:PLAYOUT_TEST_PID, $PID, 4, 999999), $false, [long]::MaxValue, $true)",
        // The same pids as if the process list had been read long before any of them started: nothing is let through.
        "$r.old = [PlayOutMemory]::TrimProcesses([int[]]@([int]$env:PLAYOUT_TEST_PID, $PID, 4, 999999), $false, [long]1000, $true)",
        "$r.protected = @([PlayOutMemory]::Protected('C:\\Windows\\explorer.exe', $false, 'C:\\Windows\\'), [PlayOutMemory]::Protected('C:\\Windows\\explorer.exe', $true, 'C:\\Windows\\'), [PlayOutMemory]::Protected('D:\\x\\MsMpEng.exe', $true, 'C:\\Windows\\'), [PlayOutMemory]::Protected('D:\\Apps\\app.exe', $false, 'C:\\Windows\\'))",
        "$r.max = [PlayOutMemory]::MaxPids",
        // The real entry point with an empty list: it opens and trims nothing, and answers its counts and its time.
        "$r.none = [PlayOutMemory]::Trim([int[]]@(), $false, [long]1)",
        "$r | ConvertTo-Json -Depth 4 -Compress",
    ]
    .join("\r\n");
    let dir = tempfile::Builder::new()
        .prefix("playout-memory-cs-")
        .tempdir()
        .unwrap();
    let file = dir.path().join("check.ps1");
    std::fs::write(&file, format!("\u{feff}{script}")).unwrap();
    let ps = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&file)
        .env("PLAYOUT_TEST_PID", std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&ps.stdout);
    let stderr = String::from_utf8_lossy(&ps.stderr);
    assert!(
        ps.status.success(),
        "PowerShell failed ({:?}): {}",
        ps.status.code(),
        if stderr.is_empty() { &stdout } else { &stderr }
    );
    let r: Value = serde_json::from_str(stdout.trim().trim_start_matches('\u{feff}')).unwrap();
    let ints = |key: &str| -> Vec<i64> {
        r[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_i64().unwrap())
            .collect()
    };
    let c = ints("counts");
    let (trimmed, denied, skipped, gone) = (c[0], c[1], c[2], c[3]);
    // This PowerShell and pid 4 are skipped, the odd pid does not exist, this test's own process is the fourth.
    assert_eq!(gone, 1);
    assert!(skipped >= 2);
    assert_eq!(trimmed + denied + skipped + gone, 4);
    // Created after the list was read: this process is skipped as well (or denied when it could not be opened).
    let old = ints("old");
    assert_eq!(old[0], 0);
    assert_eq!(old[3], 1);
    assert_eq!(old[1] + old[2], 3);
    assert_eq!(r["protected"], json!([true, false, true, false]));
    assert_eq!(r["max"].as_i64(), Some(TRIM_CS_MAX_PIDS as i64));
    let none = r["none"].as_str().unwrap();
    // /^\{"trimmed":0,"denied":0,"skipped":0,"gone":0,"ms":\d+\}$/
    let ms = none
        .strip_prefix("{\"trimmed\":0,\"denied\":0,\"skipped\":0,\"gone\":0,\"ms\":")
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or_else(|| panic!("unexpected answer {none}"));
    assert!(
        !ms.is_empty() && ms.bytes().all(|b| b.is_ascii_digit()),
        "{none}"
    );
    let parsed = counts(&parse_trim_result(&json!(none)).unwrap());
    assert!(parsed.4.unwrap() < 60_000);
}

// describe.skipIf(process.platform !== 'win32')('native ops on Windows (read-only calls)')

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn compiles_play_out_native_reads_the_foreground_window_and_its_monitor_modes() {
    let ops = create_native_ops(NativeOpsDeps {
        log: Logger::silent(),
        runner: None,
        idle_ms: None,
        keep_warm: None,
    });
    let work = async {
        let fg = ops.foreground().await;
        // A test runner can have no foreground window (a locked session); when there is one, it parses whole.
        if let Some(fg) = fg {
            assert!(is_hwnd(&fg.hwnd));
            let device = fg.monitor.as_ref().map(|m| m.device.clone()).unwrap();
            // /^\\\\\.\\DISPLAY\d+$/
            let digits = device.strip_prefix("\\\\.\\DISPLAY").unwrap();
            assert!(!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
            let modes = ops.display_modes(&device).await.unwrap();
            assert!(modes.current.width > 0);
            assert!(!modes.modes.is_empty());
        }
        // Media: null or a parsed session, never a throw.
        let _media: Option<MediaSession> = ops.media_session().await;
        // RTSS (read-only snapshot) and HDR compile in the same worker: null or parsed, never a throw. The OSD and
        // the profile reload write RTSS's memory, so they are never called here.
        let _snap = ops.rtss_snapshot().await;
        let _hdr: Option<HdrState> = ops.hdr_state("\\\\.\\DISPLAY1").await;
    };
    let finished = tokio::time::timeout(std::time::Duration::from_secs(60), work).await;
    ops.dispose();
    finished.expect("the native host answered within 60 s");
}

// describe('RTSS and HDR ops')

#[test]
fn parses_the_osd_reload_and_hdr_answers() {
    let osd = |ok: bool, slot: Option<i64>, error: Option<&str>| OsdResult {
        ok,
        slot,
        error: error.map(str::to_string),
    };
    assert_eq!(
        parse_osd_result(&json!("{\"ok\":true,\"slot\":3}")),
        osd(true, Some(3), None)
    );
    assert_eq!(
        parse_osd_result(&json!("{\"ok\":true}")),
        osd(true, None, None)
    );
    assert_eq!(
        parse_osd_result(&json!("{\"ok\":false,\"error\":\"busy\"}")),
        osd(false, None, Some("busy"))
    );
    assert_eq!(
        parse_osd_result(&json!("null")),
        osd(false, None, Some("missing"))
    );
    assert_eq!(parse_flagged(&json!("{\"ok\":true,\"flagged\":7}")), 7);
    assert_eq!(parse_flagged(&json!("{\"ok\":false,\"flagged\":0}")), 0);
    assert_eq!(parse_flagged(&Value::Null), 0);
    assert_eq!(
        parse_hdr_state(&json!(
            "{\"supported\":true,\"enabled\":false,\"source\":15}"
        )),
        Some(HdrState {
            supported: true,
            enabled: false
        })
    );
    assert_eq!(parse_hdr_state(&json!("null")), None);
    assert_eq!(parse_hdr_state(&json!("{\"supported\":1}")), None);
    let snap = parse_rtss_snapshot(&json!(
        "{\"version\":131093,\"foregroundPid\":0,\"apps\":[]}"
    ))
    .unwrap();
    assert_eq!(snap.version as i64, 131093);
    assert!(snap.foreground_pid.is_none());
    assert!(snap.apps.is_empty());
    assert!(snap.tick.is_none());
}

#[tokio::test]
async fn sends_the_osd_text_base64_encoded_validates_owner_and_device_and_never_throws() {
    let runner = fake_runner(|script| {
        Ok(if script.contains("Snapshot()") {
            json!("null")
        } else if script.contains("Osd(") {
            json!("{\"ok\":true,\"slot\":2}")
        } else if script.contains("RequestProfileUpdate()") {
            json!("{\"ok\":true,\"flagged\":3}")
        } else if script.contains("PlayOutHdr") {
            json!("{\"supported\":true,\"enabled\":true,\"source\":9}")
        } else {
            Value::Null
        })
    });
    let ops = ops_with(&runner);
    assert!(ops.rtss_snapshot().await.is_none());
    let text = "60 FPS\n'); Remove-Item x; ('\u{2019}";
    let slot_2 = OsdResult {
        ok: true,
        slot: Some(2),
        error: None,
    };
    assert_eq!(ops.rtss_osd("PlayOut", Some(text)).await, slot_2);
    let script = runner.last();
    assert!(
        script.starts_with("[PlayOutRtss]::Osd('PlayOut', [System.Text.Encoding]::UTF8.GetString(")
    );
    assert!(script.contains(&STANDARD.encode(text.as_bytes())));
    assert!(!script.contains("Remove-Item"));
    assert_eq!(ops.rtss_osd("PlayOut", None).await, slot_2);
    assert_eq!(runner.last(), "[PlayOutRtss]::Osd('PlayOut', $null)");
    ops.rtss_osd("PlayOut", Some(&"x".repeat(5000))).await;
    assert!(runner
        .last()
        .contains(&format!("'{}'", STANDARD.encode("x".repeat(4095)))));
    let n = runner.count();
    assert_eq!(
        ops.rtss_osd("Play'Out", Some("x")).await,
        OsdResult {
            ok: false,
            slot: None,
            error: Some("owner".to_string())
        }
    );
    assert_eq!(runner.count(), n);
    assert_eq!(ops.rtss_request_profile_update().await, 3);
    assert_eq!(
        ops.hdr_state("\\\\.\\DISPLAY1").await,
        Some(HdrState {
            supported: true,
            enabled: true
        })
    );
    assert_eq!(runner.last(), "[PlayOutHdr]::State('\\\\.\\DISPLAY1')");
    assert_eq!(ops.hdr_state("\\\\.\\DISPLAY1'").await, None);

    let broken = broken_ops();
    assert!(broken.rtss_snapshot().await.is_none());
    assert_eq!(
        broken.rtss_osd("PlayOut", Some("x")).await,
        OsdResult {
            ok: false,
            slot: None,
            error: Some("boom".to_string())
        }
    );
    assert_eq!(broken.rtss_request_profile_update().await, 0);
    assert_eq!(broken.hdr_state("\\\\.\\DISPLAY1").await, None);
}
