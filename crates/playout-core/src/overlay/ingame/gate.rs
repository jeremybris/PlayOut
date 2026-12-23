//! Whether the in-game overlay may be injected into the game under the overlay (docs/home-overlay.md, "In-game
//! overlay"). The rule is the PeerParty one (peerparty/eligibility.ts): never a game with anti-cheat, and anything
//! not known counts as anti-cheat. The game must be an installed PC game of the library, with no anti-cheat known by
//! its title, its tags, Steam's listing (a Steam game needs Steam's answer: no Valve Anti-Cheat) or its folder; at
//! the moment of the press no anti-cheat service may run, and the helper's probe of the process must find an x64,
//! ordinary (not elevated, protected or AppContainer) Direct3D 11 / DXGI process with no anti-cheat driver or
//! module. The cheap checks come first.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::anticheat_names::is_anti_cheat_launcher_name;
use playout_shared::peerparty::{
    is_xbox360_backward_compatible, peer_party_block_tags, peer_party_kernel_anti_cheat,
};
use playout_shared::recomp_play::recomp_only_key;
use playout_shared::types::{Game, LaunchSpec, Settings, SourceId};
use regex::Regex;

use super::helper::{IngameHelper, ProbeOk, ProbeResult};
use crate::logger::Logger;
use crate::overlay::overlay_logic::{anti_cheat_running, ForegroundWindow, OverlayTarget};
use crate::upgrades::anticheat::{scan_anti_cheat, AntiCheatScan};

macro_rules! gate_reasons {
    ($($variant:ident => $s:literal),+ $(,)?) => {
        /// Why the in-game overlay is not used.
        #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum GateReason {
            $( #[serde(rename = $s)] $variant ),+
        }

        impl GateReason {
            /// The original string.
            pub const fn as_str(&self) -> &'static str {
                match self { $(GateReason::$variant => $s),+ }
            }
        }

        impl std::str::FromStr for GateReason {
            type Err = anyhow::Error;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($s => Ok(GateReason::$variant),)+
                    _ => Err(anyhow::anyhow!("unknown gate reason '{s}'")),
                }
            }
        }

        impl std::fmt::Display for GateReason {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

gate_reasons! {
    Off => "off",
    NoExe => "no-exe",
    UnknownGame => "unknown-game",
    Never => "never",
    Remote => "remote",
    Rom => "rom",
    Recomp => "recomp",
    NotInstalled => "not-installed",
    NoFolder => "no-folder",
    Xbox360 => "xbox360",
    Windowsapps => "windowsapps",
    KernelAntiCheat => "kernel-anti-cheat",
    Tags => "tags",
    Competitive => "competitive",
    Vac => "vac",
    VacUnknown => "vac-unknown",
    ScanPending => "scan-pending",
    AntiCheat => "anti-cheat",
    AntiCheatUnknown => "anti-cheat-unknown",
    RunningUnknown => "running-unknown",
    AntiCheatRunning => "anti-cheat-running",
    HelperMissing => "helper-missing",
    ProbeFailed => "probe-failed",
    Arch => "arch",
    Elevated => "elevated",
    Protected => "protected",
    AppContainer => "app-container",
    AntiCheatLoaded => "anti-cheat-loaded",
    Graphics => "graphics",
}

/// A refusal: the reason, and what it was about when there is something to name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateBlock {
    pub reason: GateReason,
    pub detail: Option<String>,
}

impl GateBlock {
    fn new(reason: GateReason) -> Self {
        GateBlock {
            reason,
            detail: None,
        }
    }

    fn with(reason: GateReason, detail: impl Into<String>) -> Self {
        GateBlock {
            reason,
            detail: Some(detail.into()),
        }
    }
}

/// PORT-NOTE: the TS union was told apart by its `ok` field; here by the variant (`Ok` is `ok: true`).
#[derive(Debug, Clone, PartialEq)]
pub enum GateResult {
    Ok {
        game: Game,
        probe: ProbeOk,
    },
    Blocked {
        reason: GateReason,
        detail: Option<String>,
    },
}

impl GateResult {
    pub fn ok(&self) -> bool {
        matches!(self, GateResult::Ok { .. })
    }

    /// Why not (`None` when it is let through).
    pub fn reason(&self) -> Option<GateReason> {
        match self {
            GateResult::Ok { .. } => None,
            GateResult::Blocked { reason, .. } => Some(*reason),
        }
    }

    pub fn detail(&self) -> Option<&str> {
        match self {
            GateResult::Ok { .. } => None,
            GateResult::Blocked { detail, .. } => detail.as_deref(),
        }
    }
}

impl From<GateBlock> for GateResult {
    fn from(block: GateBlock) -> Self {
        GateResult::Blocked {
            reason: block.reason,
            detail: block.detail,
        }
    }
}

/// The PlayOut game running now, with the launch option it was started with and the program that launch ran
/// (shared launch_options).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngameRunning {
    pub game_id: String,
    pub launch_option_id: Option<String>,
    pub launched_exe: Option<String>,
}

/// A folder scan (tests pass their own).
pub type IngameScan =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<AntiCheatScan>> + Send + Sync>;

#[derive(Clone)]
pub struct IngameGateDeps {
    pub log: Logger,
    pub settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    /// The PlayOut game running now, if any (it is preferred when the program under the overlay is in its folder),
    /// with the launch option it was started with and the program that launch ran (shared launch_options).
    pub running: Arc<dyn Fn() -> Option<IngameRunning> + Send + Sync>,
    /// A game as the library shows it (tag edits applied).
    pub game: Arc<dyn Fn(&str) -> Option<Game> + Send + Sync>,
    /// Every game as the library shows it.
    pub games: Arc<dyn Fn() -> Vec<Game> + Send + Sync>,
    /// Lower-case image names of the running processes, or `None` when unknown.
    pub running_images: Arc<dyn Fn() -> BoxFuture<'static, Option<HashSet<String>>> + Send + Sync>,
    /// Only `probe` and `available` are used.
    pub helper: Arc<dyn IngameHelper>,
    /// Tests.
    pub scan: Option<IngameScan>,
}

#[async_trait]
pub trait IngameGate: Send + Sync {
    /// The verdict for the window the overlay opens over. Never fails.
    async fn check(&self, target: &OverlayTarget, fg: &ForegroundWindow) -> GateResult;
    /// Start the folder scan of a game ahead of the first press (a game session started).
    fn prewarm(&self, game_id: &str);
}

/// Lower-case, forward slashes, no trailing slash.
fn norm(p: &str) -> String {
    p.trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

fn inside(file: &str, dir: &str) -> bool {
    let d = norm(dir);
    !d.is_empty() && norm(file).starts_with(&format!("{d}/"))
}

fn filled(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|t| !t.is_empty())
}

static WINDOWS_APPS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\\/])windowsapps(?:[\\/]|$)").expect("valid WindowsApps pattern")
});
/// Store clients a launch may start (GOG Galaxy, Battle.net, EA app, Ubisoft Connect, Epic, Steam): never the game.
static STORE_CLIENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:galaxyclient|battle\.net(?: launcher)?|eadesktop|ealauncher|origin|upc|ubisoftconnect|ubisoftgamelauncher|epicgameslauncher|steam)\.exe$",
    )
    .expect("valid store client pattern")
});

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// Node's `path.win32.basename`: the last part of a Windows path (either separator; a drive prefix is no part).
fn basename(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let start = if chars.len() >= 2 && chars[0].is_ascii_alphabetic() && chars[1] == ':' {
        2
    } else {
        0
    };
    let mut end = chars.len();
    while end > start && is_sep(chars[end - 1]) {
        end -= 1;
    }
    let mut begin = end;
    while begin > start && !is_sep(chars[begin - 1]) {
        begin -= 1;
    }
    chars[begin..end].iter().collect()
}

/// Node's `path.win32.dirname`: the folder of a Windows path (a drive or a share root stays whole).
fn dirname(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return ".".to_string();
    }
    if len == 1 {
        return if is_sep(chars[0]) {
            path.to_string()
        } else {
            ".".to_string()
        };
    }
    let mut root_end: Option<usize> = None;
    let mut offset = 0usize;
    if is_sep(chars[0]) {
        // A rooted path, possibly a UNC one.
        root_end = Some(1);
        offset = 1;
        if is_sep(chars[1]) {
            let mut j = 2;
            let mut last = j;
            while j < len && !is_sep(chars[j]) {
                j += 1;
            }
            if j < len && j != last {
                last = j;
                while j < len && is_sep(chars[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_sep(chars[j]) {
                        j += 1;
                    }
                    if j == len {
                        // Only a UNC root.
                        return path.to_string();
                    }
                    if j != last {
                        root_end = Some(j + 1);
                        offset = j + 1;
                    }
                }
            }
        }
    } else if chars[0].is_ascii_alphabetic() && chars[1] == ':' {
        let end = if len > 2 && is_sep(chars[2]) { 3 } else { 2 };
        root_end = Some(end);
        offset = end;
    }
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    let mut i = len;
    while i > offset {
        i -= 1;
        if is_sep(chars[i]) {
            if !matched_slash {
                end = Some(i);
                break;
            }
        } else {
            // The first character that is no separator: the last part starts here.
            matched_slash = false;
        }
    }
    let end = match (end, root_end) {
        (Some(end), _) => end,
        (None, Some(root_end)) => root_end,
        (None, None) => return ".".to_string(),
    };
    chars[..end].iter().collect()
}

fn is_store_client(exe: &str) -> bool {
    STORE_CLIENT.is_match(&basename(&exe.replace('\\', "/")))
}

/// The folder of a launched program outside the game's install folder that counts as the game's: deep enough not to
/// be a drive or a top-level folder holding other programs (else only the exact program counts).
fn launched_dir(launched_exe: &str) -> Option<String> {
    let dir = norm(&dirname(launched_exe));
    (dir.split('/').filter(|part| !part.is_empty()).count() >= 3).then_some(dir)
}

/// The library game the program `exe` (full path) belongs to: its exe, or a program inside its install folder. The
/// running game also owns the program its launch option started (`launched_exe`) and, when that program lies outside
/// the install folder, the programs beside it.
pub fn game_of_exe(
    exe: &str,
    running: Option<&Game>,
    games: impl Fn() -> Vec<Game>,
    launched_exe: Option<&str>,
) -> Option<Game> {
    if exe.is_empty() || !exe.contains(is_sep) {
        return None;
    }
    let exact = |g: &Game| filled(&g.exe_path).is_some_and(|path| norm(path) == norm(exe));
    let owns = |g: &Game| {
        g.remote.is_none()
            && (exact(g) || filled(&g.install_dir).is_some_and(|dir| inside(exe, dir)))
    };
    if let Some(running) = running {
        if owns(running) {
            return Some(running.clone());
        }
        if let Some(launched_exe) = launched_exe.filter(|l| !l.is_empty()) {
            if running.remote.is_none() && !is_store_client(launched_exe) {
                if norm(launched_exe) == norm(exe) {
                    return Some(running.clone());
                }
                if let Some(dir) = launched_dir(launched_exe) {
                    let in_install = filled(&running.install_dir)
                        .is_some_and(|install| inside(launched_exe, install));
                    if !in_install && inside(exe, &dir) {
                        return Some(running.clone());
                    }
                }
            }
        }
    }
    let mut all: Vec<Game> = games().into_iter().filter(|g| owns(g)).collect();
    // The exact exe first, then the deepest install folder.
    if let Some(at) = all.iter().position(|g| exact(g)) {
        return Some(all.swap_remove(at));
    }
    // JS string lengths (UTF-16 units); the sort is stable, as `Array.sort` is.
    let depth = |g: &Game| {
        norm(g.install_dir.as_deref().unwrap_or(""))
            .encode_utf16()
            .count()
    };
    all.sort_by_key(|g| std::cmp::Reverse(depth(g)));
    all.into_iter().next()
}

/// The block the program a launch option started shows, else `None`: a program that starts the game under
/// anti-cheat (EasyAntiCheat / BattlEye bootstrappers) or a packaged app's.
pub fn launched_block(launched_exe: Option<&str>) -> Option<GateBlock> {
    let launched_exe = launched_exe.filter(|l| !l.is_empty())?;
    if is_anti_cheat_launcher_name(launched_exe) {
        return Some(GateBlock::with(
            GateReason::AntiCheat,
            basename(launched_exe),
        ));
    }
    if WINDOWS_APPS.is_match(launched_exe) {
        return Some(GateBlock::new(GateReason::Windowsapps));
    }
    None
}

/// The folders checked for anti-cheat: the install folder, plus the launched program's own when it lies outside.
pub fn gate_folders(game: &Game, launched_exe: Option<&str>) -> Vec<String> {
    let install_dir = filled(&game.install_dir);
    let mut dirs: Vec<String> = install_dir.iter().map(|dir| dir.to_string()).collect();
    if let Some(launched_exe) = launched_exe.filter(|l| !l.is_empty()) {
        if !install_dir.is_some_and(|dir| inside(launched_exe, dir)) {
            dirs.push(dirname(launched_exe));
        }
    }
    dirs
}

/// The program a game's record is checked for (`recordBlock`'s `target`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordBlockTarget {
    pub program: String,
    pub exe: Option<String>,
}

/// The block a game's own record shows, else `None` (no folder scan, nothing about the process).
pub fn record_block(
    game: &Game,
    settings: &Settings,
    target: &RecordBlockTarget,
) -> Option<GateBlock> {
    if settings.input.ingame_never.contains(&game.id) {
        return Some(GateBlock::new(GateReason::Never));
    }
    if game.remote.is_some() {
        return Some(GateBlock::new(GateReason::Remote));
    }
    if game.source == SourceId::Rom || matches!(game.launch, LaunchSpec::Emulator { .. }) {
        return Some(GateBlock::new(GateReason::Rom));
    }
    if recomp_only_key(game).is_some_and(|key| !key.is_empty()) {
        return Some(GateBlock::new(GateReason::Recomp));
    }
    if !game.installed {
        return Some(GateBlock::new(GateReason::NotInstalled));
    }
    let Some(install_dir) = filled(&game.install_dir) else {
        return Some(GateBlock::new(GateReason::NoFolder));
    };
    let exe = filled(&target.exe);
    if is_xbox360_backward_compatible(game, target.exe.as_deref()) {
        return Some(GateBlock::new(GateReason::Xbox360));
    }
    if WINDOWS_APPS.is_match(install_dir) || exe.is_some_and(|exe| WINDOWS_APPS.is_match(exe)) {
        return Some(GateBlock::new(GateReason::Windowsapps));
    }
    if let Some(kernel) = peer_party_kernel_anti_cheat(&game.title).filter(|k| !k.is_empty()) {
        return Some(GateBlock::with(GateReason::KernelAntiCheat, kernel));
    }
    let tags = peer_party_block_tags(game);
    if !tags.is_empty() {
        return Some(GateBlock::with(GateReason::Tags, tags.join(", ")));
    }
    // A plain online PvP game is not blocked (Filters > All Competitive is broader than anti-cheat): only real
    // anti-cheat signs are, as for PeerParty (the user's "Real anti-cheat only" choice).
    let vac = game.metadata.steam_tags.as_ref().and_then(|tags| tags.vac);
    if vac == Some(true) {
        return Some(GateBlock::new(GateReason::Vac));
    }
    if game.source == SourceId::Steam && vac != Some(false) {
        return Some(GateBlock::new(GateReason::VacUnknown));
    }
    None
}

/// The block the helper's probe shows, else `None`.
pub fn probe_block(probe: Option<&ProbeResult>) -> Option<GateBlock> {
    let Some(probe) = probe else {
        return Some(GateBlock::new(GateReason::ProbeFailed));
    };
    let probe = match probe {
        ProbeResult::Ok(probe) => probe,
        ProbeResult::Failed(failure) => {
            return Some(GateBlock::with(
                GateReason::ProbeFailed,
                format!("{}: {}", failure.step, failure.error),
            ))
        }
    };
    if probe.arch != "x64" {
        return Some(GateBlock::with(GateReason::Arch, probe.arch.clone()));
    }
    if probe.elevated {
        return Some(GateBlock::new(GateReason::Elevated));
    }
    if probe.protected {
        return Some(GateBlock::new(GateReason::Protected));
    }
    if probe.app_container {
        return Some(GateBlock::new(GateReason::AppContainer));
    }
    if !probe.anti_cheat.is_empty() {
        return Some(GateBlock::with(
            GateReason::AntiCheatLoaded,
            probe.anti_cheat.join(", "),
        ));
    }
    // Anti-cheat counts as unknown (blocked) unless every source was read: the kernel drivers, the running
    // processes and the game's own modules.
    let read = probe
        .checked
        .is_some_and(|c| c.drivers != 0 && c.processes != 0 && c.modules != 0);
    if !read {
        return Some(GateBlock::with(
            GateReason::AntiCheatLoaded,
            "unknown (the helper could not read every source)",
        ));
    }
    let has = |api: &str| probe.graphics.iter().any(|g| g == api);
    if !has("d3d11") && !has("dxgi") {
        let listed = probe.graphics.join(", ");
        return Some(GateBlock::with(
            GateReason::Graphics,
            if listed.is_empty() {
                "none".to_string()
            } else {
                listed
            },
        ));
    }
    None
}

/// How long a press waits for a game's first folder scan (usually a few milliseconds) before the window overlay is
/// used instead; the scan goes on and the next press uses its answer.
pub const SCAN_WAIT_MS: u64 = 2000;

/// A folder scan: running, done, or failed (anti-cheat unknown).
#[derive(Debug, Clone)]
enum ScanState {
    Running,
    Done(AntiCheatScan),
    Failed(String),
}

type ScanWait = Shared<BoxFuture<'static, ()>>;

struct Gate {
    deps: IngameGateDeps,
    scan: IngameScan,
    /// Folder scans per game id and install folder.
    scans: Mutex<HashMap<String, ScanState>>,
    /// The running scans, to wait for on a press.
    running: Mutex<HashMap<String, ScanWait>>,
}

fn key_of(game: &Game, dir: &str) -> String {
    format!("{}|{}", game.id, norm(dir))
}

fn done() -> ScanWait {
    futures::future::ready(()).boxed().shared()
}

impl Gate {
    fn start_scan(self: &Arc<Self>, game: &Game, dir: &str) -> ScanWait {
        let key = key_of(game, dir);
        // Held until the scan is on the list: the scan takes itself off it when it ends.
        let mut running = self.running.lock();
        if let Some(now) = running.get(&key) {
            return now.clone();
        }
        if dir.is_empty() || self.scans.lock().contains_key(&key) {
            return done();
        }
        // The scan goes on whether or not anyone waits for it (TS started it at once, without awaiting it).
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.deps.log.warn(format!(
                "ingame: {}'s folder cannot be scanned for anti-cheat outside the async runtime",
                game.title
            ));
            return done();
        };
        self.scans.lock().insert(key.clone(), ScanState::Running);
        let started = Instant::now();
        let (finished, wait) = tokio::sync::oneshot::channel::<()>();
        let gate = self.clone();
        let title = game.title.clone();
        let dir = dir.to_string();
        let task_key = key.clone();
        runtime.spawn(async move {
            match crate::main_process::caught((gate.scan)(dir.clone())).await {
                Ok(result) => {
                    gate.deps.log.info(format!(
                        "ingame: scanned {title} ({dir}) for anti-cheat in {} ms: {}{}",
                        started.elapsed().as_millis(),
                        if result.names.is_empty() {
                            "none".to_string()
                        } else {
                            result.names.join(", ")
                        },
                        if result.complete { "" } else { " (incomplete)" }
                    ));
                    gate.scans
                        .lock()
                        .insert(task_key.clone(), ScanState::Done(result));
                }
                Err(err) => {
                    gate.scans
                        .lock()
                        .insert(task_key.clone(), ScanState::Failed(err.to_string()));
                    gate.deps.log.info(format!(
                        "ingame: {title}'s folder could not be checked for anti-cheat {err}"
                    ));
                }
            }
            gate.running.lock().remove(&task_key);
            let _ = finished.send(());
        });
        let work: ScanWait = async move {
            let _ = wait.await;
        }
        .boxed()
        .shared();
        running.insert(key, work.clone());
        work
    }

    /// The folders' scans, started now if needed, waited for up to SCAN_WAIT_MS.
    async fn scanned(self: &Arc<Self>, game: &Game, dirs: &[String]) {
        let scans: Vec<ScanWait> = dirs.iter().map(|d| self.start_scan(game, d)).collect();
        let _ = tokio::time::timeout(
            Duration::from_millis(SCAN_WAIT_MS),
            futures::future::join_all(scans),
        )
        .await;
    }

    fn scan_of(&self, game: &Game, dir: &str) -> Option<ScanState> {
        self.scans.lock().get(&key_of(game, dir)).cloned()
    }

    async fn check_inner(
        self: &Arc<Self>,
        target: &OverlayTarget,
        fg: &ForegroundWindow,
    ) -> GateResult {
        let deps = &self.deps;
        let no =
            |reason: GateReason, detail: Option<String>| GateResult::Blocked { reason, detail };
        let settings = (deps.settings)();
        if !settings.input.ingame_overlay {
            return no(GateReason::Off, None);
        }
        let exe = if fg.exe.contains(is_sep) {
            fg.exe.as_str()
        } else {
            ""
        };
        if exe.is_empty() {
            return no(GateReason::NoExe, None);
        }
        let running = (deps.running)();
        let running_game = running.as_ref().and_then(|r| (deps.game)(&r.game_id));
        let game = game_of_exe(
            exe,
            running_game.as_ref(),
            || (deps.games)(),
            running.as_ref().and_then(|r| r.launched_exe.as_deref()),
        );
        let Some(game) = game else {
            return no(GateReason::UnknownGame, Some(basename(exe)));
        };
        let record = record_block(
            &game,
            &settings,
            &RecordBlockTarget {
                program: target.program.clone(),
                exe: Some(exe.to_string()),
            },
        );
        if let Some(record) = record {
            return record.into();
        }
        // The launch option actually started (never the game's default exe by assumption).
        let launched_exe: Option<String> = running
            .as_ref()
            .filter(|r| r.game_id == game.id)
            .and_then(|r| r.launched_exe.clone());
        if let Some(launched) = launched_block(launched_exe.as_deref()) {
            return launched.into();
        }

        // Every folder must be scanned and clean: the install folder, and the launched program's own when outside
        // it. A folder that ships anti-cheat blocks whichever program of it was started.
        let dirs = gate_folders(&game, launched_exe.as_deref());
        if dirs.is_empty() {
            return no(GateReason::NoFolder, None);
        }
        let all_done = dirs
            .iter()
            .all(|d| matches!(self.scan_of(&game, d), Some(ScanState::Done(_))));
        if !all_done {
            self.scanned(&game, &dirs).await;
        }
        for dir in &dirs {
            match self.scan_of(&game, dir) {
                None | Some(ScanState::Running) => {
                    deps.log.info(format!(
                        "ingame: {} is still being scanned for anti-cheat; the next press uses the answer",
                        game.title
                    ));
                    return no(GateReason::ScanPending, None);
                }
                Some(ScanState::Failed(error)) => {
                    return no(GateReason::AntiCheatUnknown, Some(error))
                }
                Some(ScanState::Done(scan)) => {
                    if !scan.names.is_empty() {
                        return no(GateReason::AntiCheat, Some(scan.names.join(", ")));
                    }
                    if !scan.complete {
                        return no(
                            GateReason::AntiCheatUnknown,
                            Some("incomplete scan".to_string()),
                        );
                    }
                }
            }
        }

        let Some(images) = (deps.running_images)().await else {
            return no(GateReason::RunningUnknown, None);
        };
        if let Some(service) = anti_cheat_running(&images) {
            return no(GateReason::AntiCheatRunning, Some(service.to_string()));
        }

        if !deps.helper.available().await {
            return no(GateReason::HelperMissing, None);
        }
        let probe = deps.helper.probe(target.pid).await;
        if let Some(blocked) = probe_block(probe.as_ref()) {
            return blocked.into();
        }
        match probe {
            Some(ProbeResult::Ok(probe)) => GateResult::Ok { game, probe },
            _ => no(GateReason::ProbeFailed, None),
        }
    }
}

/// The gate as [`create_ingame_gate`] makes it.
struct GateHandle(Arc<Gate>);

#[async_trait]
impl IngameGate for GateHandle {
    async fn check(&self, target: &OverlayTarget, fg: &ForegroundWindow) -> GateResult {
        // PORT-NOTE: TS caught whatever the check threw (a dependency that failed) and answered 'probe-failed';
        // none of the dependencies can fail here (they answer `None` instead), so there is nothing to catch.
        self.0.check_inner(target, fg).await
    }

    fn prewarm(&self, game_id: &str) {
        let gate = &self.0;
        let deps = &gate.deps;
        let settings = (deps.settings)();
        if !settings.input.ingame_overlay {
            return;
        }
        let Some(game) = (deps.game)(game_id) else {
            return;
        };
        let now = (deps.running)();
        let launched_exe: Option<String> = now
            .filter(|r| r.game_id == game_id)
            .and_then(|r| r.launched_exe);
        let target = RecordBlockTarget {
            program: String::new(),
            exe: launched_exe.clone().or_else(|| game.exe_path.clone()),
        };
        if record_block(&game, &settings, &target).is_some() {
            return;
        }
        if launched_block(launched_exe.as_deref()).is_some() {
            return;
        }
        for dir in gate_folders(&game, launched_exe.as_deref()) {
            let _ = gate.start_scan(&game, &dir);
        }
    }
}

fn default_scan(dir: String) -> BoxFuture<'static, anyhow::Result<AntiCheatScan>> {
    async move { Ok(scan_anti_cheat(dir.as_ref(), None).await?) }.boxed()
}

pub fn create_ingame_gate(deps: IngameGateDeps) -> Arc<dyn IngameGate> {
    let scan: IngameScan = deps.scan.clone().unwrap_or_else(|| Arc::new(default_scan));
    Arc::new(GateHandle(Arc::new(Gate {
        deps,
        scan,
        scans: Mutex::new(HashMap::new()),
        running: Mutex::new(HashMap::new()),
    })))
}
