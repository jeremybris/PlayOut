//! The command that starts a game through PeerParty: `peerparty.exe --log-dir <logs> <game.exe> [game args]`, or for
//! split-screen `peerparty.exe --log-dir <logs> --copy-saves --split-screen --instances N --inputs auto [--no-kbm]
//! --stagger smart <game.exe> [game args]` (PeerParty's options always come before the game). PeerParty
//! stays running until the last of the game's programs ends and then returns the game's exit code, so PlayOut tracks
//! it as the spawned process (its children are the game) and also watches the game's folder (an Xbox app game is
//! started by Windows, not by PeerParty).
//!
//! Port of `src/main/peerparty/launch.ts`.

use std::path::Path;
use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::launch_options::tokenize_args;
use playout_shared::types::{Game, LaunchSpec, SourceId};
use regex::Regex;

use crate::util::paths::resolve;

/// The process environment a command starts with (TS `NodeJS.ProcessEnv`).
pub type ProcessEnv = IndexMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerPartyCommand {
    pub file: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: ProcessEnv,
}

fn same_path(a: &str, b: &str) -> bool {
    resolve(a).to_string_lossy().to_lowercase() == resolve(b).to_string_lossy().to_lowercase()
}

/// Node's `path.dirname`: the folder of a path, "." for a bare name, the root for a root.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if parent.as_os_str().is_empty() => ".".to_string(),
        Some(parent) => parent.to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

/// Split-screen: `players` copies on this PC (`BuildPeerPartyCommandOptions::split`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildPeerPartyCommandSplit {
    pub players: i64,
    pub keyboard_mouse: bool,
}

/// What [`build_peer_party_command`] is given (the TS function's inline `input` object).
///
/// PORT-NOTE: no `Default` (a game and a `handoff_dir` are always needed); `game` is the whole `Game` where the TS
/// took a `Pick` of it.
#[derive(Clone)]
pub struct BuildPeerPartyCommandOptions<'a> {
    pub peer_party_exe: String,
    pub logs_dir: String,
    pub game_exe: String,
    pub game: &'a Game,
    pub env: ProcessEnv,
    pub handoff_dir: &'a (dyn Fn(Option<&str>) -> Option<String> + Send + Sync),
    /// Split-screen: `players` copies on this PC. PeerParty picks the layout for the count (no --layout), each pane
    /// takes the first controller pressed in it (--inputs auto), players 2 and up start from player 1's saves
    /// (--copy-saves), each copy waits for the one before to show a window (--stagger smart), and the keyboard and
    /// mouse are left out (--no-kbm) when every player has a controller (`keyboard_mouse` false).
    pub split: Option<BuildPeerPartyCommandSplit>,
    /// Offline Mode (Offline Mode's own PeerParty, offline_release.rs): no internet room and internet play off
    /// (`--room off --set internet=off`, and PEERPARTY_INTERNET=0, since PeerParty lets the environment win over its
    /// flags), the game's extra arguments after its own (as a normal Play passes them), and PEERPARTY_ROOM and
    /// PEERPARTY_DATA_DIR left out so the portable peerparty-data folder beside it applies.
    pub offline: Option<bool>,
}

/// `peer_party_exe` is PlayOut's copy, `game_exe` the program resolve_peer_party_exe chose. The game's own launch
/// arguments go along only when PlayOut starts that same program itself (an exec launch). A Steam game gets
/// SteamAppId and SteamGameId (PeerParty finds the app id from them when the game is not started by Steam).
/// PEERPARTY_GAME_ROOT names the game's folder when it is a safe one (`handoff_dir` gives None for a drive root or a
/// system folder).
pub fn build_peer_party_command(input: BuildPeerPartyCommandOptions<'_>) -> PeerPartyCommand {
    let game = input.game;
    let game_args: Vec<String> = match &game.launch {
        LaunchSpec::Exec { file, args, .. } if same_path(file, &input.game_exe) => args.clone(),
        _ => Vec::new(),
    };
    let mut env: ProcessEnv = input.env.clone();
    // An empty root counts as none (JS truthiness).
    match (input.handoff_dir)(game.install_dir.as_deref()).filter(|root| !root.is_empty()) {
        Some(root) => {
            env.insert("PEERPARTY_GAME_ROOT".to_string(), root);
        }
        None => {
            env.shift_remove("PEERPARTY_GAME_ROOT");
        }
    }
    if game.source == SourceId::Steam
        && !game.external_id.is_empty()
        && game.external_id.bytes().all(|b| b.is_ascii_digit())
    {
        env.insert("SteamAppId".to_string(), game.external_id.clone());
        env.insert("SteamGameId".to_string(), game.external_id.clone());
    }
    if input.offline == Some(true) {
        env.insert("PEERPARTY_INTERNET".to_string(), "0".to_string());
        env.shift_remove("PEERPARTY_ROOM");
        env.shift_remove("PEERPARTY_DATA_DIR");
        let mut args: Vec<String> = vec![
            "--log-dir".to_string(),
            input.logs_dir.clone(),
            "--room".to_string(),
            "off".to_string(),
            "--set".to_string(),
            "internet=off".to_string(),
            input.game_exe.clone(),
        ];
        args.extend(game_args);
        args.extend(tokenize_args(game.user.extra_args.as_deref().unwrap_or("")));
        return PeerPartyCommand {
            file: input.peer_party_exe,
            args,
            cwd: dirname(&input.game_exe),
            env,
        };
    }
    let mut args: Vec<String> = vec!["--log-dir".to_string(), input.logs_dir.clone()];
    args.extend(split_args(input.split));
    args.push(input.game_exe.clone());
    args.extend(game_args);
    PeerPartyCommand {
        file: input.peer_party_exe,
        args,
        cwd: dirname(&input.game_exe),
        env,
    }
}

fn split_args(split: Option<BuildPeerPartyCommandSplit>) -> Vec<String> {
    let Some(split) = split else {
        return Vec::new();
    };
    let mut args: Vec<String> = vec![
        "--copy-saves".to_string(),
        "--split-screen".to_string(),
        "--instances".to_string(),
        split.players.to_string(),
        "--inputs".to_string(),
        "auto".to_string(),
    ];
    if !split.keyboard_mouse {
        args.push("--no-kbm".to_string());
    }
    args.push("--stagger".to_string());
    args.push("smart".to_string());
    args
}

/// A line break as `stderr.split(/\r?\n/)` cuts.
static LINE_BREAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\r?\n").expect("valid line break pattern"));
/// JS `/^\s*peerparty:\s*(.+?)\s*$/i`: `\s` also takes the byte order mark, `.` no line terminator.
static FAILURE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^[\s\x{FEFF}]*peerparty:[\s\x{FEFF}]*([^\n\r\x{2028}\x{2029}]+?)[\s\x{FEFF}]*$",
    )
    .expect("valid PeerParty failure pattern")
});

/// PeerParty's own failure line (`peerparty: <error>`) in what it wrote to stderr, else None.
pub fn peer_party_failure(stderr: &str) -> Option<String> {
    let lines: Vec<&str> = LINE_BREAK.split(stderr).collect();
    lines.into_iter().rev().find_map(|line| {
        FAILURE_LINE
            .captures(line)
            .and_then(|m| m.get(1))
            .map(|m| m.as_str().to_string())
    })
}
