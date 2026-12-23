use playout_shared::online_multiplayer::is_competitive_online;
use playout_shared::types::Game;

use crate::util::text::js_trim;

/// Lower-case, forward slashes, no trailing slash (Windows paths compared as Windows does).
fn norm(p: &str) -> String {
    js_trim(p)
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

/// Whether `file` lies inside `dir`.
fn inside(file: &str, dir: &str) -> bool {
    let d = norm(dir);
    !d.is_empty() && norm(file).starts_with(&format!("{d}/"))
}

/// Node's `path.basename` of a path whose separators are forward slashes: the last segment, trailing slashes left
/// out; on Windows a leading drive (`C:`) is never part of it.
fn basename(path: &str) -> &str {
    let bytes = path.as_bytes();
    let rest = if cfg!(windows)
        && bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
    {
        &path[2..]
    } else {
        path
    };
    let trimmed = rest.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(at) => &trimmed[at + 1..],
        None => trimmed,
    }
}

/// The program under the overlay (TS: the inline `{ program: string; exe: string | null }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompetitiveTarget {
    /// Its exe name.
    pub program: String,
    /// Its full path, when known.
    pub exe: Option<String>,
}

/// The competitive online game under the overlay (Filters > Online Multiplayer > All Competitive), which the overlay
/// never pauses: the game PlayOut is running, or a library game the program under the overlay belongs to (started
/// elsewhere, from Steam say): its exe, or a program inside its install folder. Games are passed as the library shows
/// them (the user's and the cloud's tag edits applied), as the filter sees them. Returns why, or null.
pub fn competitive_under(
    target: &CompetitiveTarget,
    running_game: Option<&Game>,
    games: impl FnOnce() -> Vec<Game>,
) -> Option<String> {
    let why = |g: &Game| format!("{} is a competitive online game", g.title);
    if let Some(running) = running_game {
        if is_competitive_online(running) {
            return Some(why(running));
        }
    }
    let program = js_trim(&target.program).to_lowercase();
    // An empty path counts as none (TS: `!target.exe`).
    let exe = target.exe.as_deref().filter(|e| !e.is_empty());
    if program.is_empty() && exe.is_none() {
        return None;
    }
    for g in games() {
        if g.remote.is_some() || !is_competitive_online(&g) {
            continue;
        }
        if let Some(exe_path) = g.exe_path.as_deref().filter(|p| !p.is_empty()) {
            if let Some(exe) = exe {
                if norm(exe_path) == norm(exe) {
                    return Some(why(&g));
                }
            }
            if !program.is_empty()
                && basename(&exe_path.replace('\\', "/")).to_lowercase() == program
            {
                return Some(why(&g));
            }
        }
        if let (Some(install_dir), Some(exe)) =
            (g.install_dir.as_deref().filter(|d| !d.is_empty()), exe)
        {
            if inside(exe, install_dir) {
                return Some(why(&g));
            }
        }
    }
    None
}
