// Manual (.exe) provider: user-added executables and the "scan a folder for games" heuristics (docs/ARCHITECTURE.md §4.3,
// docs/research/playnite-stores.md §3). Titles and icons come from the executables themselves via PowerShell: the
// PE version resource (FileDescription / ProductName) and the largest image of the first icon group.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::anticheat_names::ANTICHEAT_NAME_PATTERNS;
use playout_shared::platforms::PC_PLATFORM;
use playout_shared::translate_vars;
use playout_shared::types::{
    ClientInfo, Game, LaunchOption, LaunchOptionSource, LaunchSpec, MediaKind, Platform,
    ScannedGame, SourceId, TrackingSpec,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::convert::god::locale_compare;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::services::library_service::LibraryService;
use crate::system::powershell::{ps_quote, run_power_shell_json, RunPowerShellJsonOptions};
use crate::util::fs::{ensure_dir, is_directory, is_file, list_dir, stat_safe, Stats};
use crate::util::hash::sha1_hex;
use crate::util::ids::new_id;
use crate::util::paths::{known_folders, lexical_normalize, normalize_path, resolve};

use super::types::{GameProvider, ManualGameInput, ManualProvider, ScanContext};

/// The part of the library the manual provider reads (TS `Pick<LibraryService, 'games'>`).
///
/// PORT-NOTE: a trait instead of the structural pick, so tests hand in a closure (`|| Vec::new()`) the way the TS
/// tests handed in `{ games: () => [] }`.
pub trait ManualLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
}

impl ManualLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }
}

impl<F> ManualLibrary for F
where
    F: Fn() -> Vec<Game> + Send + Sync,
{
    fn games(&self) -> Vec<Game> {
        self()
    }
}

#[derive(Clone)]
pub struct ManualProviderDeps {
    pub library: Arc<dyn ManualLibrary>,
    pub log: Logger,
    /// Where extracted icon PNGs are written. Default: %LOCALAPPDATA%\PlayOut\icon-extract.
    pub icon_dir: Option<PathBuf>,
}

/// How many directory levels below a game folder are searched for executables.
pub const MAX_SCAN_DEPTH: usize = 3;

// ---------------------------------------------------------------------------
// JavaScript text semantics the heuristics depend on
// ---------------------------------------------------------------------------

/// JS `\s` as a character class (white space and line terminators, U+FEFF included; the `regex` crate's own `\s`
/// has U+0085 and lacks U+FEFF).
const JS_SPACE: &str = r"[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";

/// What JS `/\s/` matches.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// JS `String.prototype.trim`.
fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_space)
}

/// JS `string.length` (UTF-16 code units).
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Every pattern of this file is a literal of the source: it always compiles.
fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid pattern literal")
}

/// A JS `/source/i` literal made of ASCII only. Without the `u` flag JS never folds a non-ASCII character onto an
/// ASCII one (U+212A KELVIN SIGN is not `k`) and `\d` / `\b` are ASCII, which is the `regex` crate with Unicode off.
fn ci(source: &str) -> Regex {
    pattern(&format!("(?i-u){source}"))
}

/// A pattern whose `\s` is JavaScript's.
fn js(source: &str) -> Regex {
    pattern(&source.replace(r"\s", JS_SPACE))
}

// ---------------------------------------------------------------------------
// File-name heuristics
// ---------------------------------------------------------------------------

/// Executables that are never the game (matched against the file name, case-insensitive, unanchored unless the
/// pattern says otherwise). Playnite's scanFileExclusionMasks plus the helpers found in real store folders.
static EXCLUDED_NAME_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let mut patterns: Vec<Regex> = [
        // installers, uninstallers, redistributables
        r"uninst",
        r"unins\d+",
        r"setup",
        r"install",
        r"redist",
        r"vcredist",
        r"vc_redist",
        r"dxsetup",
        r"directx",
        r"dotnet",
        r"^ndp\d",
        r"cleanup",
        r"cleaner",
        // crash and error reporting
        r"crashhandler",
        r"crash_?report",
        r"crashsender",
        r"crashclient",
        r"crashpad",
        r"crashlog",
        r"crashdump",
        r"createdump",
        r"bugsplat",
        r"bssndrpt",
        r"bugtrap",
        r"bugreport",
        r"sendreport",
        r"err(or)?rep",
        // helpers, updaters, embedded runtimes
        r"helper",
        r"handler",
        r"update",
        r"patcher",
        r"config",
        r"^python(w)?\.exe$",
        r"^zsync(make)?\.exe$",
        r"qtwebengine",
        r"cefsharp",
        r"webview",
        r"msedge",
        r"proxy",
        r"usvfs",
        r"^7z",
        r"unrar",
        r"unzip",
        r"winrar",
        r"^mono\.exe$",
        r"^node\.exe$",
        r"^java(w)?\.exe$",
        r"^ffmpeg",
        r"^vlc",
        r"regsvr",
        r"^register",
        r"^activat",
        r"dxdiag",
        r"sysinfo",
        r"diagnos",
        r"\.vshost\.exe$",
        // store clients, anti-cheat, drivers
        r"^steam(service|errorreporter|webhelper|_monitor)?\.exe$",
        r"galaxyclient",
        r"epicgameslauncher",
        r"epiconlineservices",
        r"epicwebhelper",
        r"^origin\.exe$",
        r"eadesktop",
        r"ealink",
        r"ubisoftconnect",
        r"^uplay",
    ]
    .into_iter()
    .map(ci)
    .collect();
    patterns.extend(ANTICHEAT_NAME_PATTERNS.iter().cloned());
    patterns.extend(
        [
            r"physx",
            r"nvidia",
            r"vigem",
            // documents and decorations
            r"readme",
            r"^manual\.exe$",
            r"license",
            r"eula",
            r"wallpaper",
            r"screensaver",
        ]
        .into_iter()
        .map(ci),
    );
    patterns
});

/// Executables that are only chosen when nothing better exists in the folder (launchers, servers, editors, tools).
static DEPRIORITIZED_NAME_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"launcher",
        r"^launch",
        r"bootstrap",
        r"loader",
        r"^start_",
        r"^startgame",
        r"^start\.exe$",
        r"editor",
        r"server",
        r"dedicated",
        r"pitboss",
        r"multiplayer",
        r"mp\.exe$",
        r"benchmark",
        r"^test(app|web|client|_)",
        r"tool",
        r"mod_?manager",
        r"modorganizer",
        r"settings",
        r"options",
        r"sdk",
        r"browser",
        r"console",
        r"cli\.exe$",
        r"debug",
        r"demo",
        r"trial",
        r"_be\.exe$",
        r"(32|x86)\.exe$",
        r"win32",
    ]
    .into_iter()
    .map(ci)
    .collect()
});

/// Directories that never hold the game executable; they are not entered.
static SKIPPED_DIR_NAMES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "redist",
        "_redist",
        "__redist",
        "_commonredist",
        "_customredists",
        "redistributables",
        "directx",
        "dotnet",
        "vcredist",
        "support",
        "prerequisites",
        "prereq",
        "installer",
        "installers",
        "__installer",
        "install",
        "uninstall",
        "tools",
        "tool",
        "sdk",
        "mono",
        "monobleedingedge",
        "engine",
        "thirdparty",
        "third_party",
        "third-party",
        "easyanticheat",
        "battleye",
        "crashreporter",
        "crashsender",
        "logs",
        "log",
        "saves",
        "savegames",
        "screenshots",
        "mods",
        "plugins",
        "node_modules",
        "docs",
        "documentation",
        "manual",
        "manuals",
        "drivers",
        "locales",
        "localization",
        "resources",
        "launcher",
        "epiconlineservices",
        "$recycle.bin",
        "system volume information",
    ])
});

/// Directory names that typically contain the main executable (bin, Binaries\Win64, x64 ...).
static BINARY_DIR_NAMES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "bin",
        "bin64",
        "bin32",
        "binaries",
        "win64",
        "win32",
        "x64",
        "x86",
        "game",
        "app",
        "release",
        "retail",
        "windows",
        "windowsnoeditor",
        "wingdk",
        "win",
        "exe",
        "client",
    ])
});

pub fn is_excluded_executable(file_name: &str) -> bool {
    EXCLUDED_NAME_PATTERNS.iter().any(|p| p.is_match(file_name))
}

pub fn is_deprioritized_executable(file_name: &str) -> bool {
    DEPRIORITIZED_NAME_PATTERNS
        .iter()
        .any(|p| p.is_match(file_name))
}

pub fn is_skipped_directory(dir_name: &str) -> bool {
    let lower = dir_name.to_lowercase();
    SKIPPED_DIR_NAMES.contains(lower.as_str()) || lower.ends_with("_data")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExeCandidate {
    pub path: String,
    /// Path relative to the game folder (backslashes), e.g. 'bin\\x64\\factorio.exe'.
    pub relative_path: String,
    pub name: String,
    pub size: u64,
    /// 0 = directly inside the game folder.
    pub depth: usize,
}

static NOT_LETTERS_OR_DIGITS: LazyLock<Regex> = LazyLock::new(|| pattern(r"[^\p{L}\p{N}]+"));

/// Lower-case letters and digits only: 'Mafia: Definitive Edition' -> 'mafiadefinitiveedition'.
pub fn normalize_name(value: &str) -> String {
    NOT_LETTERS_OR_DIGITS
        .replace_all(&value.to_lowercase(), "")
        .into_owned()
}

static PLATFORM_SUFFIXES: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(win64shipping|win32shipping|shipping|win64|win32|x64|x86|dx9|dx10|dx11|dx12|vulkan|vk|64|32)+$",
    )
});

/// Normalised executable stem without platform suffixes: 'Palworld-Win64-Shipping' -> 'palworld', 'DOOMx64vk' -> 'doom'.
pub fn normalize_exe_stem(stem: &str) -> String {
    let normalized = normalize_name(stem);
    let stripped = PLATFORM_SUFFIXES.replace(&normalized, "").into_owned();
    if utf16_len(&stripped) >= 2 {
        stripped
    } else {
        normalized
    }
}

/// First letters of the words of a folder name, digits kept whole: 'EARTH DEFENSE FORCE 6' -> 'edf6'.
fn acronym(folder_name: &str) -> String {
    let mut out = String::new();
    for word in NOT_LETTERS_OR_DIGITS.split(folder_name) {
        if word.is_empty() {
            continue;
        }
        if word.chars().all(char::is_numeric) {
            out.push_str(word);
        } else if let Some(first) = word.chars().next() {
            // PORT-NOTE: TS took `word[0]`, a UTF-16 code unit (half a character for a letter outside the BMP);
            // the whole first character is taken here.
            out.push(first);
        }
    }
    out.to_lowercase()
}

/// Node's `basename(path)`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Node's `dirname(path)`.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        Some(_) => ".".to_string(),
        // A root is its own parent.
        None => path.to_string(),
    }
}

/// Node's `basename(path, extname(path))`: the file name without its last extension.
fn exe_stem(exe_path: &str) -> String {
    Path::new(exe_path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 3 = the executable is named after the folder, 2 = partial or acronym match, 1 = unrelated.
pub fn name_match_score(folder_name: &str, file_name: &str) -> u8 {
    let folder = normalize_name(folder_name);
    let stem = normalize_exe_stem(&exe_stem(file_name));
    if folder.is_empty() || stem.is_empty() {
        return 1;
    }
    if folder == stem {
        return 3;
    }
    let shorter = utf16_len(&folder).min(utf16_len(&stem));
    if shorter >= 3 && (folder.contains(&stem) || stem.contains(&folder)) {
        return 2;
    }
    let short = acronym(folder_name);
    if utf16_len(&short) >= 2
        && (stem == short
            || (stem.starts_with(&short) && utf16_len(&stem) - utf16_len(&short) <= 2))
    {
        return 2;
    }
    1
}

fn path_segments(relative_path: &str) -> Vec<&str> {
    let mut segments: Vec<&str> = relative_path.split(['\\', '/']).collect();
    segments.pop();
    segments
}

/// 3 = in the game folder itself, 2 = in a bin/binaries style folder, 1 = elsewhere.
pub fn location_score(candidate: &ExeCandidate) -> u8 {
    if candidate.depth == 0 {
        return 3;
    }
    if path_segments(&candidate.relative_path)
        .iter()
        .any(|s| BINARY_DIR_NAMES.contains(s.to_lowercase().as_str()))
    {
        2
    } else {
        1
    }
}

static THIRTY_TWO_BIT_NAME: LazyLock<Regex> = LazyLock::new(|| ci(r"(32|x86)\.exe$"));

/// 2 = 64-bit or unspecified build, 1 = a 32-bit variant (x86 / win32 folders or suffixes).
fn architecture_score(candidate: &ExeCandidate) -> u8 {
    let thirty_two_bit_folder = path_segments(&candidate.relative_path).iter().any(|s| {
        let s = s.to_lowercase();
        s == "x86" || s == "win32" || s == "32bit" || s == "bin32"
    });
    if thirty_two_bit_folder || THIRTY_TWO_BIT_NAME.is_match(&candidate.name) {
        1
    } else {
        2
    }
}

/// Order the executables of one game folder from most to least likely main executable: excluded names are dropped,
/// launchers/servers/tools go last, then the name that matches the folder, then root/bin locations, then 64-bit
/// builds, then the largest file.
pub fn rank_candidates(folder_name: &str, candidates: &[ExeCandidate]) -> Vec<ExeCandidate> {
    struct Scored<'a> {
        candidate: &'a ExeCandidate,
        primary: u8,
        name: u8,
        location: u8,
        arch: u8,
    }
    let mut scored: Vec<Scored<'_>> = candidates
        .iter()
        .filter(|c| c.size > 0 && !is_excluded_executable(&c.name))
        .map(|c| Scored {
            candidate: c,
            primary: if is_deprioritized_executable(&c.name) {
                0
            } else {
                1
            },
            name: name_match_score(folder_name, &c.name),
            location: location_score(c),
            arch: architecture_score(c),
        })
        .collect();
    // `sort_by` is stable, as Array.prototype.sort is.
    scored.sort_by(|a, b| {
        b.primary
            .cmp(&a.primary)
            .then_with(|| b.name.cmp(&a.name))
            .then_with(|| b.location.cmp(&a.location))
            .then_with(|| b.arch.cmp(&a.arch))
            .then_with(|| b.candidate.size.cmp(&a.candidate.size))
            .then_with(|| locale_compare(&a.candidate.relative_path, &b.candidate.relative_path))
    });
    scored.into_iter().map(|s| s.candidate.clone()).collect()
}

pub fn pick_executable(folder_name: &str, candidates: &[ExeCandidate]) -> Option<ExeCandidate> {
    rank_candidates(folder_name, candidates).into_iter().next()
}

/// Linux: what a game's start file is called (Unity's Game.x86_64, an AppImage, a start script, or no extension).
static LINUX_PROGRAM: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(\.(?i-u:x86_64|x86|amd64|appimage|sh|run|bin)|^[^.]+)$"));

static WINDOWS_PROGRAM: LazyLock<Regex> = LazyLock::new(|| ci(r"\.exe$"));

fn is_candidate_name(name: &str) -> bool {
    if cfg!(windows) {
        WINDOWS_PROGRAM.is_match(name)
    } else {
        LINUX_PROGRAM.is_match(name)
    }
}

/// `(stats.mode & 0o111) !== 0`.
#[cfg(unix)]
fn has_execute_bit(stats: &Stats) -> bool {
    use std::os::unix::fs::PermissionsExt;
    stats.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn has_execute_bit(_stats: &Stats) -> bool {
    true
}

/// Every *.exe under `dir`, at most `max_depth` directory levels down (default [`MAX_SCAN_DEPTH`]), skipping hidden
/// entries and the folders that only hold redistributables, engines, tools and the like. Never throws on unreadable
/// folders.
pub async fn collect_executables(
    dir: impl AsRef<Path>,
    max_depth: Option<usize>,
) -> Vec<ExeCandidate> {
    let max_depth = max_depth.unwrap_or(MAX_SCAN_DEPTH);
    let mut found: Vec<ExeCandidate> = Vec::new();
    // (path, path relative to `dir`, depth)
    let mut queue: VecDeque<(PathBuf, String, usize)> = VecDeque::new();
    queue.push_back((dir.as_ref().to_path_buf(), String::new(), 0));
    while let Some((current_path, current_relative, depth)) = queue.pop_front() {
        for entry in list_dir(&current_path).await {
            if entry.name.starts_with('.') {
                continue;
            }
            // Node's `join` normalizes: a folder given as `C:/Games/Foo` yields `C:\Games\Foo\foo.exe`, which is persisted.
            let entry_path = lexical_normalize(current_path.join(&entry.name));
            let relative = if current_relative.is_empty() {
                entry.name.clone()
            } else {
                format!("{current_relative}\\{}", entry.name)
            };
            if entry.is_directory() {
                if depth < max_depth && !is_skipped_directory(&entry.name) {
                    queue.push_back((entry_path, relative, depth + 1));
                }
            } else if entry.is_file() && is_candidate_name(&entry.name) {
                let stats = stat_safe(&entry_path).await;
                // Linux: a program is a file with the execute bit, whatever its name.
                if !cfg!(windows) && !stats.as_ref().is_some_and(has_execute_bit) {
                    continue;
                }
                found.push(ExeCandidate {
                    path: entry_path.to_string_lossy().into_owned(),
                    relative_path: relative,
                    name: entry.name.clone(),
                    size: stats.map_or(0, |s| s.len()),
                    depth,
                });
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------
// Titles
// ---------------------------------------------------------------------------

static GENERIC_TITLES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "game",
        "launcher",
        "application",
        "app",
        "main",
        "player",
        "client",
        "unity",
        "unity player",
        "unreal",
        "unreal engine",
        "ue4",
        "ue5",
        "godot",
        "godot engine",
        "windows",
        "microsoft windows operating system",
        "console application",
        "windows application",
        "win32 application",
        "wpf application",
        "executable",
        "program",
        "untitled",
        "setup/uninstall",
        "crash handler",
    ])
});

static TITLE_MARK_SIGNS: LazyLock<Regex> = LazyLock::new(|| pattern(r"[™®©]"));
static TITLE_MARK_TEXT: LazyLock<Regex> = LazyLock::new(|| ci(r"\((tm|r|c)\)"));
static SPACE_RUN: LazyLock<Regex> = LazyLock::new(|| js(r"\s+"));
static TITLE_KIND_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    js(r"\s+(?i-u:application|client|executable|game client|game executable|main executable|exe)$")
});
static TITLE_TRAILING_PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| js(r"[\s.,:;\-–—]+$"));
static TITLE_TODO: LazyLock<Regex> = LazyLock::new(|| ci(r"todo"));
static TITLE_FILE_NAME: LazyLock<Regex> = LazyLock::new(|| ci(r"\.(exe|dll)$"));
static TITLE_TOOL_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| ci(r"\b(engine|launcher|updater|installer|helper|crash handler)$"));

/// A usable title from a PE version string (FileDescription or ProductName), or None when the string is empty,
/// generic ('Unity', 'Game'), an engine/launcher name, a template placeholder or an internal identifier.
pub fn clean_version_info_title(value: Option<&str>) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    let title = TITLE_MARK_SIGNS.replace_all(value, "");
    let title = TITLE_MARK_TEXT.replace_all(&title, "");
    let title = SPACE_RUN.replace_all(&title, " ");
    let title = js_trim(&title);
    let title = TITLE_KIND_SUFFIX.replace(title, "");
    let title = TITLE_TRAILING_PUNCTUATION.replace_all(&title, "");
    let title = js_trim(&title);
    if title.is_empty() || utf16_len(title) > 120 {
        return None;
    }
    if TITLE_TODO.is_match(title) {
        return None;
    }
    if TITLE_FILE_NAME.is_match(title) {
        return None;
    }
    if TITLE_TOOL_SUFFIX.is_match(title) {
        return None;
    }
    if GENERIC_TITLES.contains(title.to_lowercase().as_str()) {
        return None;
    }
    // 'sputm90r': a lower-case identifier with digits is a build name, not a title
    if title
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && title.chars().any(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(title.to_string())
}

static FOLDER_BRACKETS: LazyLock<Regex> = LazyLock::new(|| js(r"\s*\[[^\]]*\]"));
static FOLDER_VERSION: LazyLock<Regex> = LazyLock::new(|| js(r"\s+[vV]?[0-9]+(\.[0-9]+)+$"));

/// 'Super_Game [GOG] v1.2.3' -> 'Super Game'.
pub fn clean_folder_title(folder_name: &str) -> String {
    let title = folder_name.replace('_', " ");
    let title = FOLDER_BRACKETS.replace_all(&title, "");
    let title = FOLDER_VERSION.replace(&title, "");
    let title = SPACE_RUN.replace_all(&title, " ");
    let title = js_trim(&title);
    if title.is_empty() {
        folder_name.to_string()
    } else {
        title.to_string()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExeVersionInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
}

/// Title precedence: FileDescription, ProductName, the game folder name, the file name. A version string that merely
/// repeats the file name ('FalloutNV', 'skate.') loses to the folder name ('Fallout New Vegas', 'Skate').
pub fn resolve_title(info: &ExeVersionInfo, exe_stem: &str, folder_name: Option<&str>) -> String {
    let from_info = clean_version_info_title(info.description.as_deref())
        .or_else(|| clean_version_info_title(info.product.as_deref()));
    let from_folder = folder_name
        .filter(|name| !name.is_empty())
        .map(clean_folder_title);
    if let (Some(info_title), Some(folder_title)) = (&from_info, &from_folder) {
        if normalize_name(info_title) == normalize_name(exe_stem) {
            return folder_title.clone();
        }
    }
    from_info
        .or(from_folder)
        .unwrap_or_else(|| exe_stem.to_string())
}

// ---------------------------------------------------------------------------
// Launch arguments
// ---------------------------------------------------------------------------

/// Split a command-line string into argv tokens: whitespace separates, "double" and 'single' quotes group, \" escapes.
pub fn tokenize_args(input: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(input) = input.filter(|text| !text.is_empty()) else {
        return out;
    };
    let chars: Vec<char> = input.chars().collect();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            } else if ch == '\\' && open == '"' && next == Some('"') {
                current.push('"');
                i += 1;
            } else {
                current.push(ch);
            }
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            has_token = true;
        } else if is_js_space(ch) {
            if has_token {
                out.push(std::mem::take(&mut current));
                has_token = false;
            }
        } else if ch == '\\' && next == Some('"') {
            current.push('"');
            has_token = true;
            i += 1;
        } else {
            current.push(ch);
            has_token = true;
        }
        i += 1;
    }
    if has_token {
        out.push(current);
    }
    out
}

// ---------------------------------------------------------------------------
// PowerShell: version info + icon extraction
// ---------------------------------------------------------------------------

/// PORT-NOTE: TS `ExeInspection extends ExeVersionInfo`; the two inherited fields are repeated here and
/// [`ExeInspection::version_info`] gives them as the base record.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExeInspection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    pub path: String,
    /// Absolute path of the extracted PNG, when an icon was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_width: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_height: Option<i64>,
    /// 'png' = PNG frame copied as-is, 'ico' = DIB frame converted, 'associated' = shell icon, 'none' = PE without icons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_method: Option<String>,
}

impl ExeInspection {
    fn for_path(path: &str) -> Self {
        ExeInspection {
            path: path.to_string(),
            ..Default::default()
        }
    }

    pub fn version_info(&self) -> ExeVersionInfo {
        ExeVersionInfo {
            description: self.description.clone(),
            product: self.product.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct InspectRequest {
    path: String,
    /// Output PNG path, or '' to skip icon extraction.
    icon: String,
}

/// One executable to inspect (inline in TS: `{ path: string; iconPath?: string }`).
#[derive(Debug, Clone)]
struct InspectItem {
    path: String,
    icon_path: Option<String>,
}

const INSPECT_CHUNK_SIZE: usize = 25;
const INSPECT_TIMEOUT_MS: u64 = 60_000;

// Reads the first RT_GROUP_ICON of a PE file and returns its largest image: PNG frames as-is, DIB frames wrapped in a
// single-image .ico that System.Drawing can decode. C# 5 syntax: PowerShell 5.1 compiles this with the .NET 4 csc.
// The C# and PowerShell texts below are the original ones, character for character (Windows runs them).
// NOT-PORTED: the icon reader (C# compiled by PowerShell's Add-Type) and the inspection script (PowerShell) stay in
// their own languages: Windows PowerShell runs them, and System.Drawing decodes the icon frames.
const ICON_CSHARP: &str = r#"
using System;
using System.IO;
using System.Runtime.InteropServices;

public sealed class PlayOutIconResult
{
    public bool Loaded;
    public bool Png;
    public byte[] Data;
    public int Width;
    public int Height;
}

public static class PlayOutIcon
{
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr LoadLibraryExW(string path, IntPtr file, uint flags);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool FreeLibrary(IntPtr module);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool EnumResourceNamesW(IntPtr module, IntPtr type, EnumResNameProc callback, IntPtr param);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode, EntryPoint = "FindResourceW")]
    static extern IntPtr FindResourceById(IntPtr module, IntPtr name, IntPtr type);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode, EntryPoint = "FindResourceW")]
    static extern IntPtr FindResourceByName(IntPtr module, string name, IntPtr type);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr LoadResource(IntPtr module, IntPtr resource);
    [DllImport("kernel32.dll")]
    static extern IntPtr LockResource(IntPtr handle);
    [DllImport("kernel32.dll")]
    static extern uint SizeofResource(IntPtr module, IntPtr resource);

    delegate bool EnumResNameProc(IntPtr module, IntPtr type, IntPtr name, IntPtr param);

    const uint LOAD_LIBRARY_AS_DATAFILE = 0x00000002;
    const uint LOAD_LIBRARY_AS_IMAGE_RESOURCE = 0x00000020;
    static readonly IntPtr RT_ICON = (IntPtr)3;
    static readonly IntPtr RT_GROUP_ICON = (IntPtr)14;

    static byte[] ReadResource(IntPtr module, IntPtr handle)
    {
        if (handle == IntPtr.Zero) return null;
        IntPtr loaded = LoadResource(module, handle);
        if (loaded == IntPtr.Zero) return null;
        IntPtr data = LockResource(loaded);
        uint size = SizeofResource(module, handle);
        if (data == IntPtr.Zero || size == 0) return null;
        byte[] bytes = new byte[size];
        Marshal.Copy(data, bytes, 0, (int)size);
        return bytes;
    }

    public static PlayOutIconResult Largest(string path)
    {
        PlayOutIconResult result = new PlayOutIconResult();
        IntPtr module = LoadLibraryExW(path, IntPtr.Zero, LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE);
        if (module == IntPtr.Zero) return result;
        result.Loaded = true;
        try
        {
            IntPtr firstId = IntPtr.Zero;
            string firstName = null;
            EnumResourceNamesW(module, RT_GROUP_ICON, delegate(IntPtr m, IntPtr t, IntPtr name, IntPtr p)
            {
                if (((long)name >> 16) == 0) firstId = name; else firstName = Marshal.PtrToStringUni(name);
                return false;
            }, IntPtr.Zero);
            if (firstId == IntPtr.Zero && firstName == null) return result;
            IntPtr group = firstName != null ? FindResourceByName(module, firstName, RT_GROUP_ICON) : FindResourceById(module, firstId, RT_GROUP_ICON);
            byte[] dir = ReadResource(module, group);
            if (dir == null || dir.Length < 6) return result;
            int count = BitConverter.ToUInt16(dir, 4);
            int best = -1;
            long bestArea = -1;
            int bestBits = -1;
            for (int i = 0; i < count; i++)
            {
                int o = 6 + i * 14;
                if (o + 14 > dir.Length) break;
                int w = dir[o] == 0 ? 256 : dir[o];
                int h = dir[o + 1] == 0 ? 256 : dir[o + 1];
                int bits = BitConverter.ToUInt16(dir, o + 6);
                long area = (long)w * h;
                if (area > bestArea || (area == bestArea && bits > bestBits)) { best = i; bestArea = area; bestBits = bits; }
            }
            if (best < 0) return result;
            int e = 6 + best * 14;
            byte[] image = ReadResource(module, FindResourceById(module, (IntPtr)BitConverter.ToUInt16(dir, e + 12), RT_ICON));
            if (image == null) return result;
            result.Width = dir[e] == 0 ? 256 : dir[e];
            result.Height = dir[e + 1] == 0 ? 256 : dir[e + 1];
            if (image.Length > 24 && image[0] == 0x89 && image[1] == 0x50 && image[2] == 0x4E && image[3] == 0x47)
            {
                result.Png = true;
                result.Data = image;
                result.Width = (image[16] << 24) | (image[17] << 16) | (image[18] << 8) | image[19];
                result.Height = (image[20] << 24) | (image[21] << 16) | (image[22] << 8) | image[23];
                return result;
            }
            using (MemoryStream ms = new MemoryStream())
            using (BinaryWriter bw = new BinaryWriter(ms))
            {
                bw.Write((ushort)0);
                bw.Write((ushort)1);
                bw.Write((ushort)1);
                bw.Write(dir, e, 8);
                bw.Write((uint)image.Length);
                bw.Write((uint)22);
                bw.Write(image);
                result.Data = ms.ToArray();
            }
            return result;
        }
        finally
        {
            FreeLibrary(module);
        }
    }
}
"#;
const INSPECT_SCRIPT_HEAD: &str = r#"
Add-Type -AssemblyName System.Drawing
# PowerShell 5.1 runs in .NET 4.5 compatibility mode where Icon.ToBitmap() cannot decode PNG frames; opt out.
try { [System.AppContext]::SetSwitch('Switch.System.Drawing.DontSupportPngFramesInIcons', $false) } catch {}
$resourceReader = $true
try { Add-Type -TypeDefinition @'
"#;
const INSPECT_SCRIPT_MIDDLE: &str = r#"
'@ } catch { $resourceReader = $false }
$items = @(Get-Content -LiteralPath "#;
const INSPECT_SCRIPT_TAIL: &str = r#" -Raw -Encoding UTF8 | ConvertFrom-Json)
foreach ($item in $items) {
  $r = [ordered]@{ path = [string]$item.path; description = ''; product = ''; icon = ''; width = 0; height = 0; method = ''; error = '' }
  try {
    $vi = (Get-Item -LiteralPath $item.path -Force).VersionInfo
    $r.description = [string]$vi.FileDescription
    $r.product = [string]$vi.ProductName
  } catch { $r.error = 'version: ' + $_.Exception.Message }
  if ($item.icon) {
    try {
      $saved = $false
      if ($resourceReader) {
        $res = [PlayOutIcon]::Largest($item.path)
        if ($res.Data) {
          if ($res.Png) {
            [System.IO.File]::WriteAllBytes($item.icon, $res.Data)
            $r.width = $res.Width
            $r.height = $res.Height
            $r.method = 'png'
          } else {
            $ms = New-Object System.IO.MemoryStream(,$res.Data)
            $ico = New-Object System.Drawing.Icon($ms)
            $bmp = $ico.ToBitmap()
            $bmp.Save($item.icon, [System.Drawing.Imaging.ImageFormat]::Png)
            $r.width = $bmp.Width
            $r.height = $bmp.Height
            $r.method = 'ico'
            $bmp.Dispose()
            $ico.Dispose()
            $ms.Dispose()
          }
          $saved = $true
        } elseif ($res.Loaded) {
          # A PE file without icon resources: the shell would only offer the generic executable icon.
          $r.method = 'none'
        }
      }
      if (-not $saved -and $r.method -ne 'none') {
        $ico = [System.Drawing.Icon]::ExtractAssociatedIcon($item.path)
        if ($ico) {
          $bmp = $ico.ToBitmap()
          $bmp.Save($item.icon, [System.Drawing.Imaging.ImageFormat]::Png)
          $r.width = $bmp.Width
          $r.height = $bmp.Height
          $r.method = 'associated'
          $bmp.Dispose()
          $ico.Dispose()
          $saved = $true
        }
      }
      if ($saved) { $r.icon = [string]$item.icon }
    } catch { $r.error = $r.error + ' icon: ' + $_.Exception.Message }
  }
  [pscustomobject]$r
}
"#;

fn inspect_script(request_file: &str) -> String {
    [
        INSPECT_SCRIPT_HEAD,
        ICON_CSHARP,
        INSPECT_SCRIPT_MIDDLE,
        &ps_quote(request_file),
        INSPECT_SCRIPT_TAIL,
    ]
    .concat()
}

/// PowerShell's answer as rows (TS `asArray`): nothing for no answer, a lone object as one row (PowerShell 5.1
/// unrolls single-element arrays).
///
/// PORT-NOTE: done here over `serde_json::Value` instead of through powershell's `as_array`, because the rows are
/// read leniently field by field, as the TS did with its all-optional `InspectRow`.
fn inspect_rows(value: Option<Value>) -> Vec<Value> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(rows)) => rows,
        Some(other) => vec![other],
    }
}

/// A row's non-empty text field (`row.field || undefined`).
fn row_text(row: &serde_json::Map<String, Value>, field: &str) -> Option<String> {
    row.get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn row_number(row: &serde_json::Map<String, Value>, field: &str) -> Option<i64> {
    let value = row.get(field)?;
    value.as_i64().or_else(|| value.as_f64().map(|n| n as i64))
}

/// Read version info and extract icons for several executables in as few PowerShell runs as possible. Never throws:
/// an executable that could not be inspected gets an entry without title or icon.
async fn inspect_executables(
    items: &[InspectItem],
    icon_dir: &Path,
    log: &Logger,
) -> Vec<ExeInspection> {
    let mut results: IndexMap<String, ExeInspection> = IndexMap::new();
    for item in items {
        results.insert(
            normalize_path(&item.path),
            ExeInspection::for_path(&item.path),
        );
    }
    if items.is_empty() {
        return Vec::new();
    }
    let collect = |results: &IndexMap<String, ExeInspection>| -> Vec<ExeInspection> {
        items
            .iter()
            .map(|item| {
                results
                    .get(&normalize_path(&item.path))
                    .cloned()
                    .unwrap_or_else(|| ExeInspection::for_path(&item.path))
            })
            .collect()
    };
    // Version resources and embedded icons are a Windows executable's; elsewhere the file name is all there is.
    if !cfg!(windows) {
        return collect(&results);
    }
    let wants_icons = items
        .iter()
        .any(|item| item.icon_path.as_deref().is_some_and(|p| !p.is_empty()));
    if wants_icons {
        if let Err(err) = ensure_dir(icon_dir).await {
            log.warn(format!(
                "icon directory {} could not be created: {err}",
                icon_dir.display()
            ));
        }
    }
    let request_dir: PathBuf = if wants_icons && is_directory(icon_dir).await {
        icon_dir.to_path_buf()
    } else {
        known_folders().local_app_data
    };
    for chunk in items.chunks(INSPECT_CHUNK_SIZE) {
        let request: Vec<InspectRequest> = chunk
            .iter()
            .map(|item| InspectRequest {
                path: item.path.clone(),
                icon: item.icon_path.clone().unwrap_or_default(),
            })
            .collect();
        let request_file = request_dir.join(format!("{}.json", new_id("inspect")));
        let outcome: anyhow::Result<()> = async {
            tokio::fs::write(&request_file, serde_json::to_string(&request)?).await?;
            let rows = inspect_rows(
                run_power_shell_json::<Value>(
                    &inspect_script(&request_file.to_string_lossy()),
                    RunPowerShellJsonOptions {
                        timeout_ms: Some(INSPECT_TIMEOUT_MS),
                        ..Default::default()
                    },
                )
                .await,
            );
            if rows.is_empty() {
                log.warn(format!(
                    "executable inspection returned nothing for {} file(s)",
                    chunk.len()
                ));
                return Ok(());
            }
            for row in &rows {
                let Some(row) = row.as_object() else {
                    continue;
                };
                let Some(row_path) = row.get("path").and_then(Value::as_str) else {
                    continue;
                };
                let key = normalize_path(row_path);
                if !results.contains_key(&key) {
                    continue;
                }
                // The media cache ignores files under 64 bytes; a PNG that small is not an image anyway.
                let mut saved_icon: Option<String> = None;
                if let Some(icon) = row_text(row, "icon") {
                    if stat_safe(&icon)
                        .await
                        .is_some_and(|stats| stats.len() >= 64)
                    {
                        saved_icon = Some(icon);
                    }
                }
                let Some(entry) = results.get_mut(&key) else {
                    continue;
                };
                entry.description = row_text(row, "description");
                entry.product = row_text(row, "product");
                if saved_icon.is_some() {
                    entry.icon = saved_icon;
                    entry.icon_width = row_number(row, "width");
                    entry.icon_height = row_number(row, "height");
                }
                entry.icon_method = row_text(row, "method");
                if let Some(error) = row_text(row, "error") {
                    log.debug(format!("inspect {row_path}: {}", js_trim(&error)));
                }
            }
            Ok(())
        }
        .await;
        if let Err(err) = outcome {
            log.warn(format!("executable inspection failed: {err}"));
        }
        let _ = tokio::fs::remove_file(&request_file).await;
    }
    collect(&results)
}

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------

fn default_icon_dir() -> PathBuf {
    known_folders()
        .local_app_data
        .join("PlayOut")
        .join("icon-extract")
}

/// %LOCALAPPDATA%\PlayOut\icon-extract\<sha1 of the lower-cased path>.png (`icon_dir`: None = that default folder).
pub fn icon_path_for(exe_path: &str, icon_dir: Option<&Path>) -> PathBuf {
    let icon_dir = icon_dir.map_or_else(default_icon_dir, Path::to_path_buf);
    icon_dir.join(format!("{}.png", sha1_hex(&normalize_path(exe_path))))
}

/// The options of [`build_scanned_game`] (inline in TS).
#[derive(Debug, Clone, Default)]
struct BuildScannedGameOptions {
    args: Option<Vec<String>>,
    cwd: Option<String>,
    install_dir: Option<String>,
    icon: Option<String>,
    launch_options: Option<Vec<LaunchOption>>,
}

fn build_scanned_game(
    exe_path: &str,
    title: &str,
    options: BuildScannedGameOptions,
) -> ScannedGame {
    let dir = dirname(exe_path);
    ScannedGame {
        source: SourceId::Manual,
        external_id: normalize_path(exe_path),
        platform_id: PC_PLATFORM.id.clone(),
        title: title.to_string(),
        install_dir: Some(options.install_dir.unwrap_or_else(|| dir.clone())),
        exe_path: Some(exe_path.to_string()),
        rom_path: None,
        launch: LaunchSpec::Exec {
            file: exe_path.to_string(),
            args: options.args.unwrap_or_default(),
            cwd: Some(options.cwd.filter(|cwd| !cwd.is_empty()).unwrap_or(dir)),
        },
        tracking: TrackingSpec::Spawned,
        launch_options: options.launch_options,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media: options
            .icon
            .filter(|icon| !icon.is_empty())
            .map(|icon| IndexMap::from([(MediaKind::Icon, icon)])),
        metadata: None,
        extra: None,
    }
}

/// How many other programs of a game folder are kept as launch options.
pub const MAX_SCAN_OPTIONS: usize = 6;

/// The other programs of a game folder as suggested launch options (the folder scan's ranking after the picked exe;
/// excluded names such as anti-cheat, installers and store clients are never among them). Ids come from the path
/// inside the folder, so they survive rescans.
pub fn scan_launch_options(
    folder_name: &str,
    candidates: &[ExeCandidate],
    picked: &str,
) -> Vec<LaunchOption> {
    let mut out: Vec<LaunchOption> = Vec::new();
    let picked = normalize_path(picked);
    for c in rank_candidates(folder_name, candidates) {
        if normalize_path(&c.path) == picked {
            continue;
        }
        let hash = sha1_hex(&c.relative_path.to_lowercase());
        out.push(LaunchOption {
            id: format!("scan:{}", &hash[..hash.len().min(10)]),
            name: exe_stem(&c.path),
            spec: LaunchSpec::Exec {
                file: c.path.clone(),
                args: Vec::new(),
                cwd: Some(dirname(&c.path)),
            },
            is_play: true,
            source: LaunchOptionSource::Scan,
            exe_path: None,
            suggested: Some(true),
        });
        if out.len() >= MAX_SCAN_OPTIONS {
            break;
        }
    }
    out
}

/// A folder too broad to search for one game's programs: a drive or file-system root, the system and user roots.
pub fn too_broad_to_search(dir: impl AsRef<Path>) -> bool {
    let full = resolve(dir);
    // `dirname(full) === full`: a root is its own parent.
    if full.parent().is_none() {
        return true;
    }
    let norm = normalize_path(&full);
    let folders = known_folders();
    let system_root = std::env::var("SystemRoot")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("windir").ok().filter(|v| !v.is_empty()))
        .unwrap_or_default();
    let roots: [PathBuf; 10] = [
        folders.user_profile,
        folders.app_data,
        folders.local_app_data,
        folders.program_data,
        folders.program_files,
        folders.program_files_x86,
        folders.public_dir,
        PathBuf::from(system_root),
        PathBuf::from("/usr"),
        PathBuf::from("/home"),
    ];
    roots
        .iter()
        .filter(|root| !root.as_os_str().is_empty())
        .any(|root| normalize_path(resolve(root)) == norm)
}

/// JS `${value}` of an optional value.
fn js_optional<T: std::fmt::Display>(value: &Option<T>) -> String {
    value
        .as_ref()
        .map_or_else(|| "undefined".to_string(), ToString::to_string)
}

/// The manual provider (what TS `createManualProvider` returned: a `ManualProvider`).
///
/// PORT-NOTE: every method is an inherent one, and the `GameProvider` / `ManualProvider` impls below only forward
/// to them, so callers holding the concrete type need no trait in scope.
pub struct ManualGameProvider {
    library: Arc<dyn ManualLibrary>,
    log: Logger,
    icon_dir: PathBuf,
}

pub fn create_manual_provider(deps: ManualProviderDeps) -> ManualGameProvider {
    ManualGameProvider {
        library: deps.library,
        log: deps.log,
        icon_dir: deps.icon_dir.unwrap_or_else(default_icon_dir),
    }
}

impl ManualGameProvider {
    pub fn id(&self) -> SourceId {
        SourceId::Manual
    }

    pub fn name(&self) -> String {
        "PC games".to_string()
    }

    pub fn platforms(&self) -> Vec<Platform> {
        vec![PC_PLATFORM.clone()]
    }

    pub async fn detect_client(&self) -> ClientInfo {
        ClientInfo {
            installed: true,
            ..Default::default()
        }
    }

    fn icon_request(&self, exe_path: &str) -> InspectItem {
        InspectItem {
            path: exe_path.to_string(),
            icon_path: Some(
                icon_path_for(exe_path, Some(&self.icon_dir))
                    .to_string_lossy()
                    .into_owned(),
            ),
        }
    }

    /// Build the ScannedGame for a user-chosen executable (does not touch the library).
    pub async fn add_game(&self, input: ManualGameInput) -> anyhow::Result<ScannedGame> {
        let log = &self.log;
        let exe_path = resolve(js_trim(&input.exe_path))
            .to_string_lossy()
            .into_owned();
        if !is_file(&exe_path).await {
            anyhow::bail!(t_main(
                "mainApp.scan.exeMissing",
                Some(&translate_vars! { "path" => exe_path.as_str() }),
            ));
        }
        if cfg!(windows) && !WINDOWS_PROGRAM.is_match(&exe_path) {
            log.warn(format!(
                "{exe_path} is not an .exe file; it will be launched directly anyway"
            ));
        }
        let info = inspect_executables(&[self.icon_request(&exe_path)], &self.icon_dir, log)
            .await
            .into_iter()
            .next()
            .unwrap_or_else(|| ExeInspection::for_path(&exe_path));
        let title = input
            .title
            .as_deref()
            .map(js_trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| resolve_title(&info.version_info(), &exe_stem(&exe_path), None));
        let game = build_scanned_game(
            &exe_path,
            &title,
            BuildScannedGameOptions {
                args: Some(tokenize_args(input.args.as_deref())),
                cwd: input
                    .cwd
                    .as_deref()
                    .map(js_trim)
                    .filter(|cwd| !cwd.is_empty())
                    .map(str::to_string),
                icon: info.icon.clone(),
                ..Default::default()
            },
        );
        let icon_note = if info.icon.as_deref().is_some_and(|icon| !icon.is_empty()) {
            format!(
                " (icon {}x{}, {})",
                js_optional(&info.icon_width),
                js_optional(&info.icon_height),
                js_optional(&info.icon_method)
            )
        } else {
            String::new()
        };
        log.info(format!("manual game {title} -> {exe_path}{icon_note}"));
        Ok(game)
    }

    /// Find executables that look like games under a folder (Playnite-style heuristics).
    pub async fn scan_folder(&self, folder: &str) -> Vec<ScannedGame> {
        struct Group {
            dir: String,
            candidates: Vec<ExeCandidate>,
        }
        struct Pick {
            dir: String,
            exe: ExeCandidate,
            options: Vec<LaunchOption>,
        }

        let log = &self.log;
        let root_path = resolve(folder);
        let root = root_path.to_string_lossy().into_owned();
        if !is_directory(&root_path).await {
            log.warn(format!("scanFolder: {root} is not a directory"));
            return Vec::new();
        }
        // One walk covers both layouts: the folder is a game itself (an exe at its root or under bin/binaries), or it
        // is a library whose direct subfolders are the games (each searched MAX_SCAN_DEPTH levels deep).
        let all = collect_executables(&root_path, Some(MAX_SCAN_DEPTH + 1)).await;
        let root_is_game = all.iter().any(|c| {
            c.depth == 0
                || (c.depth <= MAX_SCAN_DEPTH
                    && path_segments(&c.relative_path)
                        .first()
                        .is_some_and(|s| BINARY_DIR_NAMES.contains(s.to_lowercase().as_str())))
        });
        let mut groups: IndexMap<String, Group> = IndexMap::new();
        if root_is_game {
            groups.insert(
                root.clone(),
                Group {
                    dir: root.clone(),
                    candidates: all
                        .iter()
                        .filter(|c| c.depth <= MAX_SCAN_DEPTH)
                        .cloned()
                        .collect(),
                },
            );
        } else {
            for c in &all {
                if c.depth == 0 {
                    continue;
                }
                let (first, rest) = c
                    .relative_path
                    .split_once('\\')
                    .unwrap_or((c.relative_path.as_str(), ""));
                let dir = root_path.join(first).to_string_lossy().into_owned();
                let group = groups.entry(dir.clone()).or_insert_with(|| Group {
                    dir,
                    candidates: Vec::new(),
                });
                group.candidates.push(ExeCandidate {
                    relative_path: rest.to_string(),
                    depth: c.depth - 1,
                    ..c.clone()
                });
            }
        }

        let mut picks: Vec<Pick> = Vec::new();
        for group in groups.values() {
            let folder_name = basename(&group.dir);
            match pick_executable(&folder_name, &group.candidates) {
                Some(exe) => {
                    let options = scan_launch_options(&folder_name, &group.candidates, &exe.path);
                    picks.push(Pick {
                        dir: group.dir.clone(),
                        exe,
                        options,
                    });
                }
                None => log.debug(format!(
                    "scanFolder: no game executable among {} file(s) in {}",
                    group.candidates.len(),
                    group.dir
                )),
            }
        }
        log.info(format!(
            "scanFolder: {} game(s) among {} executable(s) under {root}",
            picks.len(),
            all.len()
        ));
        if picks.is_empty() {
            return Vec::new();
        }

        let requests: Vec<InspectItem> = picks
            .iter()
            .map(|pick| self.icon_request(&pick.exe.path))
            .collect();
        let infos = inspect_executables(&requests, &self.icon_dir, log).await;
        picks
            .into_iter()
            .enumerate()
            .map(|(i, pick)| {
                let info = infos
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| ExeInspection::for_path(&pick.exe.path));
                let title = resolve_title(
                    &info.version_info(),
                    &exe_stem(&pick.exe.path),
                    Some(&basename(&pick.dir)),
                );
                log.debug(format!(
                    "scanFolder: {title} -> {} ({} KB) in {}",
                    pick.exe.relative_path,
                    (pick.exe.size as f64 / 1024.0).round(),
                    pick.dir
                ));
                build_scanned_game(
                    &pick.exe.path,
                    &title,
                    BuildScannedGameOptions {
                        install_dir: Some(pick.dir),
                        icon: info.icon,
                        launch_options: Some(pick.options),
                        ..Default::default()
                    },
                )
            })
            .collect()
    }

    /// A PC game's other programs, found in its folder on request (Find programs in the game folder).
    pub async fn find_programs(&self, game: &Game) -> anyhow::Result<Vec<LaunchOption>> {
        let dir = game.install_dir.as_deref().unwrap_or("");
        if dir.is_empty() || !is_directory(dir).await {
            anyhow::bail!(t_main(
                "mainApp.scan.notAFolder",
                Some(&translate_vars! { "path" => dir }),
            ));
        }
        if too_broad_to_search(dir) {
            anyhow::bail!(t_main(
                "mainApp.scan.folderTooBroad",
                Some(&translate_vars! { "path" => dir }),
            ));
        }
        let picked: &str = match &game.launch {
            LaunchSpec::Exec { file, .. } => file,
            _ => game.exe_path.as_deref().unwrap_or(""),
        };
        let candidates = collect_executables(dir, Some(MAX_SCAN_DEPTH)).await;
        let options = scan_launch_options(&basename(dir), &candidates, picked);
        self.log.info(format!(
            "findPrograms: {} program(s) among {} in {dir}",
            options.len(),
            candidates.len()
        ));
        Ok(options)
    }

    pub async fn scan_installed(&self, ctx: &ScanContext) -> Vec<ScannedGame> {
        // Re-validate the manual games already in the library; one whose executable disappeared is not reported, so the
        // library marks it uninstalled (it is never deleted automatically).
        let games: Vec<Game> = self
            .library
            .games()
            .into_iter()
            .filter(|g| g.source == SourceId::Manual)
            .collect();
        let mut result: Vec<ScannedGame> = Vec::new();
        for g in games {
            let Some(exe_path) = g.exe_path.clone().filter(|path| !path.is_empty()) else {
                continue;
            };
            if is_file(&exe_path).await {
                result.push(ScannedGame {
                    source: SourceId::Manual,
                    external_id: g.external_id,
                    platform_id: PC_PLATFORM.id.clone(),
                    title: g.title,
                    install_dir: g.install_dir,
                    exe_path: Some(exe_path),
                    rom_path: None,
                    launch: g.launch,
                    tracking: g.tracking,
                    launch_options: None,
                    launch_name: None,
                    store_playtime_minutes: None,
                    last_played: None,
                    local_media: None,
                    metadata: None,
                    extra: None,
                });
                (ctx.progress)(result.len(), None);
            } else {
                ctx.log.info(format!(
                    "manual game {}: executable missing at {exe_path}",
                    g.title
                ));
            }
        }
        result
    }
}

#[async_trait]
impl GameProvider for ManualGameProvider {
    fn id(&self) -> SourceId {
        ManualGameProvider::id(self)
    }

    fn name(&self) -> String {
        ManualGameProvider::name(self)
    }

    fn platforms(&self) -> Vec<Platform> {
        ManualGameProvider::platforms(self)
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(ManualGameProvider::detect_client(self).await)
    }

    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        Ok(ManualGameProvider::scan_installed(self, ctx).await)
    }
}

#[async_trait]
impl ManualProvider for ManualGameProvider {
    async fn add_game(&self, input: ManualGameInput) -> anyhow::Result<ScannedGame> {
        ManualGameProvider::add_game(self, input).await
    }

    async fn scan_folder(&self, folder: &str) -> anyhow::Result<Vec<ScannedGame>> {
        Ok(ManualGameProvider::scan_folder(self, folder).await)
    }

    async fn find_programs(&self, game: &Game) -> anyhow::Result<Vec<LaunchOption>> {
        ManualGameProvider::find_programs(self, game).await
    }
}
