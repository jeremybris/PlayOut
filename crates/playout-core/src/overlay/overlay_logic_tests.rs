use anyhow::anyhow;
use parking_lot::Mutex;
use playout_shared::overlay::OverlayState;

use super::overlay_logic::{
    exe_name, opened_state, overlay_bounds, overlay_target, pausable, same_state, ForegroundWindow,
    OverlayDisplay, OverlayScreen, OverlayTarget, Rect, CLOSED_STATE,
};
use crate::native_host::native_ops::MonitorInfo;

const fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn fg() -> ForegroundWindow {
    ForegroundWindow {
        hwnd: "1234".to_string(),
        pid: 99,
        exe: "C:\\Games\\Hades\\Hades.exe".to_string(),
        title: "Hades".to_string(),
        rect: rect(2560, 0, 1920, 1080),
        monitor: Some(MonitorInfo {
            device: "\\\\.\\DISPLAY2".to_string(),
            rect: rect(2560, 0, 3840, 2160),
            work_area: rect(2560, 0, 3840, 2100),
        }),
        fullscreen: true,
        exclusive: false,
    }
}

const PRIMARY: Rect = rect(0, 0, 1280, 800);
const SECOND: Rect = rect(1280, 0, 1920, 1080);

struct FakeScreen {
    with_dip: bool,
    /// `getDisplayMatching` throws.
    throwing: bool,
    matched: Mutex<Vec<Rect>>,
}

fn fake_screen(with_dip: bool) -> FakeScreen {
    FakeScreen {
        with_dip,
        throwing: false,
        matched: Mutex::new(Vec::new()),
    }
}

impl OverlayScreen for FakeScreen {
    fn get_primary_display(&self) -> OverlayDisplay {
        OverlayDisplay { bounds: PRIMARY }
    }

    fn get_display_matching(&self, r: Rect) -> anyhow::Result<OverlayDisplay> {
        self.matched.lock().push(r);
        if self.throwing {
            return Err(anyhow!("gone"));
        }
        Ok(OverlayDisplay {
            bounds: if r.x >= 1280 { SECOND } else { PRIMARY },
        })
    }

    fn screen_to_dip_rect(&self, r: Rect) -> Option<anyhow::Result<Rect>> {
        // 200 % on the second monitor: physical 2560 is DIP 1280.
        self.with_dip
            .then(|| Ok(rect(r.x / 2, r.y / 2, r.width / 2, r.height / 2)))
    }
}

// --- exeName ---

#[test]
fn exe_name_drops_the_folder() {
    assert_eq!(exe_name("C:\\Games\\Hades\\Hades.exe"), "Hades.exe");
    assert_eq!(exe_name("/x/y/game"), "game");
    assert_eq!(exe_name("game.exe"), "game.exe");
}

// --- overlayTarget ---

fn not_ours(_hwnd: &str) -> bool {
    false
}

#[test]
fn overlay_target_keeps_the_foreground_window() {
    let window = ForegroundWindow {
        exclusive: true,
        ..fg()
    };
    assert_eq!(
        overlay_target(Some(&window), Some("1"), not_ours),
        Some(OverlayTarget {
            hwnd: "1234".to_string(),
            pid: 99,
            exclusive: true,
            program: "Hades.exe".to_string(),
        })
    );
}

#[test]
fn overlay_target_has_no_target_without_a_foreground_window() {
    assert_eq!(overlay_target(None, Some("1"), not_ours), None);
    let window = ForegroundWindow {
        hwnd: String::new(),
        ..fg()
    };
    assert_eq!(overlay_target(Some(&window), Some("1"), not_ours), None);
}

#[test]
fn overlay_target_skips_the_overlay_itself_and_playout_windows() {
    let window = ForegroundWindow {
        hwnd: "1".to_string(),
        ..fg()
    };
    assert_eq!(overlay_target(Some(&window), Some("1"), not_ours), None);
    assert_eq!(
        overlay_target(Some(&fg()), Some("1"), |h| h == "1234"),
        None
    );
}

// --- overlayBounds ---

#[test]
fn overlay_bounds_converts_the_monitor_to_dip_and_snaps_to_that_display() {
    let s = fake_screen(true);
    assert_eq!(overlay_bounds(&s, Some(&fg())), SECOND);
    assert_eq!(*s.matched.lock(), vec![rect(1280, 0, 1920, 1080)]);
}

#[test]
fn overlay_bounds_uses_the_physical_rect_without_screen_to_dip_rect() {
    let s = fake_screen(false);
    assert_eq!(overlay_bounds(&s, Some(&fg())), SECOND);
    assert_eq!(
        *s.matched.lock(),
        vec![fg().monitor.expect("the monitor").rect]
    );
}

#[test]
fn overlay_bounds_falls_back_to_the_primary_display() {
    assert_eq!(overlay_bounds(&fake_screen(true), None), PRIMARY);
    let empty = ForegroundWindow {
        monitor: Some(MonitorInfo {
            device: String::new(),
            rect: rect(0, 0, 0, 0),
            work_area: PRIMARY,
        }),
        rect: rect(0, 0, 0, 0),
        ..fg()
    };
    assert_eq!(overlay_bounds(&fake_screen(true), Some(&empty)), PRIMARY);
}

#[test]
fn overlay_bounds_uses_the_window_rect_when_the_monitor_is_unknown() {
    let s = fake_screen(false);
    let window_rect = rect(1400, 100, 800, 600);
    overlay_bounds(
        &s,
        Some(&ForegroundWindow {
            monitor: None,
            rect: window_rect,
            ..fg()
        }),
    );
    assert_eq!(*s.matched.lock(), vec![window_rect]);
}

#[test]
fn overlay_bounds_survives_a_throwing_screen() {
    let s = FakeScreen {
        throwing: true,
        ..fake_screen(true)
    };
    assert_eq!(overlay_bounds(&s, Some(&fg())), PRIMARY);
}

// --- pausable ---

fn t(program: &str, pid: i64) -> OverlayTarget {
    OverlayTarget {
        hwnd: "1".to_string(),
        pid,
        exclusive: false,
        program: program.to_string(),
    }
}

#[test]
fn pausable_pauses_programs_never_the_shell_steam_playout_itself_or_an_unknown_process() {
    assert!(pausable(Some(&t("Hades.exe", 10)), 1));
    assert!(!pausable(Some(&t("explorer.exe", 10)), 1));
    assert!(!pausable(Some(&t("Steam.exe", 10)), 1));
    assert!(!pausable(Some(&t("GameBar.exe", 10)), 1));
    assert!(!pausable(Some(&t("Hades.exe", 1)), 1));
    assert!(!pausable(Some(&t("Hades.exe", 0)), 1));
    assert!(!pausable(Some(&t("", 10)), 1));
    assert!(!pausable(None, 1));
}

// --- openedState ---

#[test]
fn opened_state_names_the_running_game_first() {
    let target = t("Hades.exe", 10);
    assert_eq!(
        opened_state(Some(&target), Some("g1")),
        OverlayState {
            open: true,
            game_id: Some("g1".to_string()),
            ..Default::default()
        }
    );
}

#[test]
fn opened_state_names_the_program_otherwise() {
    let target = t("Hades.exe", 10);
    assert_eq!(
        opened_state(Some(&target), None),
        OverlayState {
            open: true,
            program: Some("Hades.exe".to_string()),
            ..Default::default()
        }
    );
    assert_eq!(
        opened_state(None, None),
        OverlayState {
            open: true,
            ..Default::default()
        }
    );
}

// --- sameState ---

#[test]
fn same_state_compares_every_field() {
    assert!(same_state(
        &CLOSED_STATE,
        &OverlayState {
            open: false,
            ..Default::default()
        }
    ));
    assert!(!same_state(
        &OverlayState {
            open: true,
            game_id: Some("a".to_string()),
            ..Default::default()
        },
        &OverlayState {
            open: true,
            game_id: Some("b".to_string()),
            ..Default::default()
        }
    ));
    assert!(!same_state(
        &OverlayState {
            open: true,
            program: Some("a".to_string()),
            ..Default::default()
        },
        &OverlayState {
            open: true,
            ..Default::default()
        }
    ));
}
