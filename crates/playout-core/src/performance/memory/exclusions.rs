// Which processes a memory cleanup pass may trim. One function decides (trim_exclusion); trim_targets applies it to
// a process list. The list is a moment old when the trim happens, so the C# of the tier that does it (trim_cs)
// checks each opened process again: one created after the list was read is left alone (its process id was reused,
// or it is new: either way nothing here decided about it), and Windows' folder, security software, anti-cheat and
// streaming are refused by image path there too.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::names::{
    is_anti_cheat_name, is_critical_name, is_emulator_name, is_launcher_name, is_security_name,
    is_streaming_name, normalize_image,
};
use super::trim_cs::TRIM_CS_MAX_PIDS;
use crate::launcher::launcher::is_protected_process;
use crate::launcher::process_monitor::ProcessInfo;
use crate::overlay::overlay_logic::is_shell_program;
use crate::util::paths::is_inside;

/// At most this many pids per pass (both tiers refuse more).
pub const MAX_TRIM_PIDS: usize = TRIM_CS_MAX_PIDS as usize;

/// Why a process is left alone.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrimReason {
    #[serde(rename = "system")]
    System,
    #[serde(rename = "playout")]
    Playout,
    #[serde(rename = "game")]
    Game,
    #[serde(rename = "launcher")]
    Launcher,
    #[serde(rename = "emulator")]
    Emulator,
    #[serde(rename = "foreground")]
    Foreground,
    #[serde(rename = "windows")]
    Windows,
    #[serde(rename = "security")]
    Security,
    #[serde(rename = "anti-cheat")]
    AntiCheat,
    #[serde(rename = "streaming")]
    Streaming,
}

impl TrimReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            TrimReason::System => "system",
            TrimReason::Playout => "playout",
            TrimReason::Game => "game",
            TrimReason::Launcher => "launcher",
            TrimReason::Emulator => "emulator",
            TrimReason::Foreground => "foreground",
            TrimReason::Windows => "windows",
            TrimReason::Security => "security",
            TrimReason::AntiCheat => "anti-cheat",
            TrimReason::Streaming => "streaming",
        }
    }
}

impl std::fmt::Display for TrimReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TrimReason {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "system" => Ok(TrimReason::System),
            "playout" => Ok(TrimReason::Playout),
            "game" => Ok(TrimReason::Game),
            "launcher" => Ok(TrimReason::Launcher),
            "emulator" => Ok(TrimReason::Emulator),
            "foreground" => Ok(TrimReason::Foreground),
            "windows" => Ok(TrimReason::Windows),
            "security" => Ok(TrimReason::Security),
            "anti-cheat" => Ok(TrimReason::AntiCheat),
            "streaming" => Ok(TrimReason::Streaming),
            other => Err(anyhow::anyhow!("unknown TrimReason: {other}")),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrimContext {
    /// PlayOut's main process and the process that started it.
    pub own_pid: u32,
    pub own_parent_pid: u32,
    /// PlayOut's own image names (any spelling: 'PlayOut.exe', 'electron').
    pub own_names: Vec<String>,
    /// A game session is running (launcher.running()).
    pub game_running: bool,
    /// The running game's processes (launcher.game_processes()); their children count as the game too.
    pub game_pids: Vec<u32>,
    /// The running game's install folder, when it has one: everything under it is the game.
    pub game_dir: Option<String>,
    /// The process of the window in front. None when unknown: the memory service runs no pass then (it cannot tell
    /// which program is in use); here it only means explorer is never trimmed.
    pub foreground_pid: Option<u32>,
    /// Windows' folder (C:\Windows): its programs are never trimmed.
    pub windows_dir: String,
}

/// A context with the process list's trees worked out once (trim_scope).
#[derive(Debug, Clone, PartialEq)]
pub struct TrimScope {
    pub ctx: TrimContext,
    pub own_tree: HashSet<u32>,
    pub own_names: HashSet<String>,
    pub game_tree: HashSet<u32>,
    pub foreground_tree: HashSet<u32>,
    /// The foreground program's image name: its other processes (a browser's tabs) are the foreground too.
    pub foreground_name: Option<String>,
    /// The window in front is a Store (packaged) app's frame: its window belongs to ApplicationFrameHost.exe, not
    /// to the app, so the app's own process cannot be told from the pid. Every packaged app is left alone then.
    pub foreground_packaged: bool,
    /// The window in front belongs to the running game: the only time explorer.exe may be trimmed.
    pub game_in_foreground: bool,
}

/// `roots` and every process below them (by parent pid).
pub fn process_tree(list: &[ProcessInfo], roots: impl IntoIterator<Item = u32>) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in list {
        let Some(parent_pid) = p.parent_pid else {
            continue;
        };
        if parent_pid == p.pid {
            continue;
        }
        children.entry(parent_pid).or_default().push(p.pid);
    }
    let mut tree: HashSet<u32> = HashSet::new();
    let mut queue: Vec<u32> = roots.into_iter().filter(|pid| *pid > 4).collect();
    while let Some(pid) = queue.pop() {
        if !tree.insert(pid) {
            continue;
        }
        if let Some(below) = children.get(&pid) {
            queue.extend(below.iter().copied());
        }
    }
    tree
}

/// `!!value`: a string that is there and not empty.
fn truthy(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

pub fn trim_scope(list: &[ProcessInfo], ctx: &TrimContext) -> TrimScope {
    let game_tree = process_tree(list, ctx.game_pids.iter().copied());
    let fg = ctx.foreground_pid.filter(|pid| *pid > 4);
    let foreground_tree = match fg {
        Some(fg) => process_tree(list, [fg]),
        None => HashSet::new(),
    };
    let fg_process = fg.and_then(|fg| list.iter().find(|p| p.pid == fg));
    let in_game_dir = match (
        fg_process.and_then(|p| truthy(p.path.as_deref())),
        truthy(ctx.game_dir.as_deref()),
    ) {
        (Some(path), Some(game_dir)) => safe_inside(game_dir, path),
        _ => false,
    };
    let foreground_name = fg_process
        .map(|p| normalize_image(&p.name))
        .filter(|name| !name.is_empty());
    let foreground_packaged = foreground_name.as_deref() == Some(FRAME_HOST);
    let game_in_foreground =
        ctx.game_running && fg.is_some_and(|fg| game_tree.contains(&fg) || in_game_dir);
    TrimScope {
        ctx: ctx.clone(),
        own_tree: process_tree(list, [ctx.own_pid]),
        own_names: ctx
            .own_names
            .iter()
            .map(|name| normalize_image(name))
            .filter(|name| !name.is_empty())
            .collect(),
        game_tree,
        foreground_tree,
        foreground_name,
        foreground_packaged,
        game_in_foreground,
    }
}

/// The process that owns the window of every Store (UWP) app.
const FRAME_HOST: &str = "applicationframehost";

static WINDOWS_APPS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[\\/]windowsapps[\\/]").expect("a valid pattern"));

/// A packaged (Store) app's program: they are all installed under a WindowsApps folder.
pub fn is_packaged_app_path(path: Option<&str>) -> bool {
    truthy(path).is_some_and(|path| WINDOWS_APPS.is_match(path))
}

/// PORT-NOTE: the TS wrapped is_inside in a try / catch; the Rust is_inside cannot fail.
fn safe_inside(dir: &str, path: &str) -> bool {
    is_inside(dir, path)
}

/// Why `p` must not be trimmed, or None when it may be. Never trimmed: pids up to 4; PlayOut (its process tree, its
/// parent and anything with its image name); the running game (its process tree and everything under its install
/// folder) and, while a game runs, the store clients and overlay tools; emulators; the program in front (all of its
/// processes; every Store app while a Store app's window is in front); Windows' critical processes and everything in
/// Windows' folder; security software; anti-cheat services; Sunshine and Moonlight; and a process without a known
/// image path while the game's folder or a Store app in front would need it to decide. explorer.exe is let through
/// only while the running game's window is in front.
pub fn trim_exclusion(p: &ProcessInfo, scope: &TrimScope) -> Option<TrimReason> {
    let ctx = &scope.ctx;
    if p.pid <= 4 {
        return Some(TrimReason::System);
    }
    let path = truthy(p.path.as_deref());
    // `p.name || p.path || ''`
    let name = normalize_image(truthy(Some(p.name.as_str())).or(path).unwrap_or(""));
    if name.is_empty() {
        return Some(TrimReason::System);
    }
    if p.pid == ctx.own_pid
        || p.pid == ctx.own_parent_pid
        || scope.own_tree.contains(&p.pid)
        || scope.own_names.contains(&name)
    {
        return Some(TrimReason::Playout);
    }
    if scope.game_tree.contains(&p.pid) {
        return Some(TrimReason::Game);
    }
    let game_dir = truthy(ctx.game_dir.as_deref());
    if let (Some(game_dir), Some(path)) = (game_dir, path) {
        if safe_inside(game_dir, path) {
            return Some(TrimReason::Game);
        }
    }
    if is_emulator_name(&name) {
        return Some(TrimReason::Emulator);
    }
    if scope.foreground_tree.contains(&p.pid)
        || scope.foreground_name.as_deref() == Some(name.as_str())
    {
        return Some(TrimReason::Foreground);
    }
    if scope.foreground_packaged && is_packaged_app_path(path) {
        return Some(TrimReason::Foreground);
    }
    if is_critical_name(&name) {
        return Some(TrimReason::System);
    }
    if is_security_name(&name) {
        return Some(TrimReason::Security);
    }
    if is_anti_cheat_name(&name) {
        return Some(TrimReason::AntiCheat);
    }
    if is_streaming_name(&name) {
        return Some(TrimReason::Streaming);
    }
    if ctx.game_running && is_launcher_name(&name) {
        return Some(TrimReason::Launcher);
    }
    if name == "explorer" {
        return if scope.game_in_foreground {
            None
        } else {
            Some(TrimReason::Windows)
        };
    }
    if is_shell_program(&format!("{name}.exe")) {
        return Some(TrimReason::Windows);
    }
    if path.is_some_and(|path| safe_inside(&ctx.windows_dir, path)) {
        return Some(TrimReason::Windows);
    }
    // The launcher's own list of processes a session never closes (Windows' shell hosts, Sunshine, PlayOut).
    if is_protected_process(i64::from(p.pid), &p.name, p.path.as_deref()) {
        return Some(TrimReason::Windows);
    }
    // A process whose image path could not be read (an elevated or protected one) cannot be told from the game's
    // folder, nor from a Store app while one is in front: it is left alone. (PlayOut's own trim could not open it
    // anyway; the helper could.)
    if path.is_none() {
        if game_dir.is_some() {
            return Some(TrimReason::Game);
        }
        if scope.foreground_packaged {
            return Some(TrimReason::Foreground);
        }
    }
    None
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrimTargets {
    /// The pids to trim, at most MAX_TRIM_PIDS.
    pub pids: Vec<u32>,
    /// Processes left alone, by reason.
    pub excluded: IndexMap<TrimReason, u32>,
    /// How many were left alone (the excluded ones, and any beyond MAX_TRIM_PIDS).
    pub skipped: u32,
    /// explorer.exe may be trimmed (the game is in front): passed on to the C#, which refuses it otherwise.
    pub shell: bool,
}

pub fn trim_targets(list: &[ProcessInfo], ctx: &TrimContext) -> TrimTargets {
    let scope = trim_scope(list, ctx);
    let mut pids: Vec<u32> = Vec::new();
    let mut excluded: IndexMap<TrimReason, u32> = IndexMap::new();
    let mut skipped = 0;
    let mut seen: HashSet<u32> = HashSet::new();
    for p in list {
        if !seen.insert(p.pid) {
            continue;
        }
        match trim_exclusion(p, &scope) {
            Some(why) => {
                *excluded.entry(why).or_insert(0) += 1;
                skipped += 1;
            }
            None if pids.len() >= MAX_TRIM_PIDS => skipped += 1,
            None => pids.push(p.pid),
        }
    }
    TrimTargets {
        pids,
        excluded,
        skipped,
        shell: scope.game_in_foreground,
    }
}
