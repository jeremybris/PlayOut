//! Pure pieces of the overlay window (docs/home-overlay.md, "Overlay window behaviour"): which window the overlay
//! opened over, which monitor it covers and the state both windows are told about. Kept free of the window system so
//! they can be tested without a display.

use std::collections::HashSet;
use std::sync::LazyLock;

use indexmap::IndexSet;
use playout_shared::overlay::OverlayState;

use crate::native_host::native_ops::PauseResult;
// The native host's own types (rectangles in physical pixels; monitor may be `None`), so its foreground() result is
// passed in as it is.
pub use crate::native_host::native_ops::{ForegroundWindow, Rect};

/// The window the overlay opened over, which gets the foreground back when it closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayTarget {
    pub hwnd: String,
    /// The process that owns the window (0 when unknown).
    pub pid: i64,
    /// An exclusive full-screen game minimizes when the overlay takes the foreground, so it is restored on close.
    pub exclusive: bool,
    /// Its exe name, without the folder.
    pub program: String,
}

/// A display as the overlay reads it (Electron's `Display`, its bounds only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayDisplay {
    pub bounds: Rect,
}

/// The part of the host's screen the overlay uses. `screen_to_dip_rect` exists on Windows only.
pub trait OverlayScreen: Send + Sync {
    /// Fails when the screen is gone (at quit).
    fn get_display_matching(&self, rect: Rect) -> anyhow::Result<OverlayDisplay>;
    fn get_primary_display(&self) -> OverlayDisplay;
    /// `None`: the screen has no such call (the TS `screenToDipRect?`); `Some(Err)`: the call failed.
    fn screen_to_dip_rect(&self, _rect: Rect) -> Option<anyhow::Result<Rect>> {
        None
    }
}

/// "C:\Games\x\game.exe" -> "game.exe" (the host may report a full path or a bare name).
pub fn exe_name(exe: &str) -> String {
    exe.rsplit(['\\', '/']).next().unwrap_or(exe).to_string()
}

/// The window to give the foreground back to on close: none when there is no foreground window, or when it is
/// PlayOut's own (the overlay itself, or the main window: hiding the overlay already lands there).
pub fn overlay_target(
    fg: Option<&ForegroundWindow>,
    own_hwnd: Option<&str>,
    is_play_out_window: impl Fn(&str) -> bool,
) -> Option<OverlayTarget> {
    let fg = fg?;
    if fg.hwnd.is_empty() {
        return None;
    }
    if Some(fg.hwnd.as_str()) == own_hwnd || is_play_out_window(&fg.hwnd) {
        return None;
    }
    Some(OverlayTarget {
        hwnd: fg.hwnd.clone(),
        pid: fg.pid,
        exclusive: fg.exclusive,
        program: exe_name(&fg.exe),
    })
}

/// Programs never paused under the overlay: Windows' own shell and system windows, Steam (it runs the game's overlay
/// and controller support), PlayOut and other launchers' helpers. Pausing one of them could freeze the desktop.
static NEVER_PAUSE: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "explorer.exe",
        "dwm.exe",
        "applicationframehost.exe",
        "searchhost.exe",
        "searchapp.exe",
        "startmenuexperiencehost.exe",
        "shellexperiencehost.exe",
        "textinputhost.exe",
        "lockapp.exe",
        "systemsettings.exe",
        "taskmgr.exe",
        "csrss.exe",
        "winlogon.exe",
        "steam.exe",
        "steamwebhelper.exe",
        "gamebar.exe",
        "gamebarftserver.exe",
        "playout.exe",
        "electron.exe",
        "whservice.exe",
        "winhanced.exe",
        "winhanced.usersessionhost.exe",
        "winhancedkeyboard.exe",
    ])
});

/// Windows' shell, Steam, PlayOut, Winhanced and the like (the programs never paused): never a game, so the overlay's
/// frame limit and performance overlay never act on one (a RivaTuner limit on explorer.exe would outlive PlayOut).
pub fn is_shell_program(program: &str) -> bool {
    NEVER_PAUSE.contains(program.trim().to_lowercase().as_str())
}

/// Whether the overlay may pause the program it opened over.
pub fn pausable(target: Option<&OverlayTarget>, own_pid: i64) -> bool {
    let Some(target) = target else {
        return false;
    };
    // `!target.pid || target.pid <= 4`: 0 (unknown) is below 4 as well.
    if target.pid <= 4 || target.pid == own_pid {
        return false;
    }
    let name = target.program.to_lowercase();
    !name.is_empty() && !NEVER_PAUSE.contains(name.as_str())
}

/// Anti-cheat services: a game running under one of them is never suspended, by the overlay's pause or for sleep (it
/// could be flagged or kicked). In the order they are looked for.
pub static ANTI_CHEAT: LazyLock<IndexSet<&'static str>> = LazyLock::new(|| {
    IndexSet::from([
        "easyanticheat.exe",
        "easyanticheat_eos.exe",
        "beservice.exe",
        "beservice_x64.exe",
        "vgc.exe",
        "faceitservice.exe",
        "faceit.exe",
        "eaanticheat.gameservice.exe",
        "eaanticheat.gameservicelauncher.exe",
        "pnkbstra.exe",
        "pnkbstrb.exe",
        "xigncode.exe",
        "gameguard.exe",
        "ricochet.exe",
    ])
});

/// The anti-cheat service among the running programs (lower-case image names), or `None` when none runs.
pub fn anti_cheat_running(images: &HashSet<String>) -> Option<String> {
    ANTI_CHEAT
        .iter()
        .find(|name| images.contains(**name))
        .map(|name| (*name).to_string())
}

/// Whether a resume needs no retry: it worked, or the process is gone (another process now has the id: 'gone'; or it
/// cannot be opened: 'access', which for a process PlayOut opened to pause it means it has ended). Anything else (the
/// host timed out or restarted) leaves the record, so the next close, quit or start tries again.
pub fn resume_settled(result: &PauseResult) -> bool {
    result.ok || matches!(result.error.as_deref(), Some("gone") | Some("access"))
}

/// The overlay's bounds in DIP: the whole of the foreground window's monitor, else the primary display. The native
/// rectangle is in physical pixels; it is converted to DIP first (Windows) and then snapped to the matching display's
/// own bounds, so rounding in the conversion never leaves a 1 px gap or spills onto the next monitor.
pub fn overlay_bounds<S: OverlayScreen + ?Sized>(
    screen: &S,
    fg: Option<&ForegroundWindow>,
) -> Rect {
    // The monitor when the host could read it, else the window itself (its display is matched below).
    let monitor = [
        fg.and_then(|f| f.monitor.as_ref()).map(|m| m.rect),
        fg.map(|f| f.rect),
    ]
    .into_iter()
    .flatten()
    .find(|r| r.width > 0 && r.height > 0);
    let Some(monitor) = monitor else {
        return screen.get_primary_display().bounds;
    };
    let dip = match screen.screen_to_dip_rect(monitor) {
        Some(Ok(dip)) => dip,
        // Keep physical: right on 100 % scaling, near enough to pick the display otherwise.
        Some(Err(_)) | None => monitor,
    };
    match screen.get_display_matching(dip) {
        Ok(display) => display.bounds,
        Err(_) => screen.get_primary_display().bounds,
    }
}

/// The state after opening. A running PlayOut game (`running`: its id) is the game the overlay opened over; otherwise
/// the foreground program's exe is named (nothing when the overlay opened over PlayOut itself).
pub fn opened_state(target: Option<&OverlayTarget>, running: Option<&str>) -> OverlayState {
    if let Some(game_id) = running.filter(|id| !id.is_empty()) {
        return OverlayState {
            open: true,
            game_id: Some(game_id.to_string()),
            ..CLOSED_STATE
        };
    }
    if let Some(target) = target {
        return OverlayState {
            open: true,
            program: Some(target.program.clone()),
            ..CLOSED_STATE
        };
    }
    OverlayState {
        open: true,
        ..CLOSED_STATE
    }
}

pub const CLOSED_STATE: OverlayState = OverlayState {
    open: false,
    game_id: None,
    program: None,
    paused: None,
    ingame: None,
};

/// Same state, so an unchanged state is not broadcast twice.
pub fn same_state(a: &OverlayState, b: &OverlayState) -> bool {
    a.open == b.open
        && a.game_id == b.game_id
        && a.program == b.program
        && a.paused.unwrap_or(false) == b.paused.unwrap_or(false)
}
