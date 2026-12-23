use super::presentmon::{FpsMeter, FPS_MIN_FRAMES};

const HEADER: &str = "Application,ProcessID,SwapChainAddress,MsBetweenPresents";

fn row(pid: i64, ms: f64) -> String {
    format!("app.exe,{pid},0x1,{ms}")
}

/// `frames`: (pid, ms, count).
fn meter(pids: &[i64], frames: &[(i64, f64, usize)]) -> FpsMeter {
    let mut m = FpsMeter::new(pids.iter().copied());
    m.push(HEADER, 0.0);
    for &(pid, ms, count) in frames {
        for i in 0..count {
            m.push(&row(pid, ms), 100.0 + i as f64);
        }
    }
    m
}

// describe('FpsMeter')

#[test]
fn picks_the_pid_with_the_most_frames_not_the_highest_rate() {
    // The game: 30 frames at 60 fps; an overlay: 10 frames at 500 fps.
    let r = meter(&[1, 2], &[(1, 16.667, 30), (2, 2.0, 10)])
        .read(500.0)
        .expect("a reading");
    assert_eq!(r.pid, 1);
    assert_eq!(r.frames, 30);
    // toBeCloseTo(60, 0)
    assert!((r.fps - 60.0).abs() < 0.5, "{}", r.fps);
}

#[test]
fn breaks_a_tie_in_frames_by_the_higher_rate() {
    let r = meter(&[1, 2], &[(1, 33.333, 8), (2, 16.667, 8)])
        .read(500.0)
        .expect("a reading");
    assert_eq!(r.pid, 2);
}

#[test]
fn needs_at_least_fps_min_frames_frames_in_the_window() {
    assert_eq!(FPS_MIN_FRAMES, 5);
    assert!(meter(&[1], &[(1, 16.667, FPS_MIN_FRAMES - 1)])
        .read(500.0)
        .is_none());
    assert_eq!(
        meter(&[1], &[(1, 16.667, FPS_MIN_FRAMES)])
            .read(500.0)
            .map(|r| r.pid),
        Some(1)
    );
}
