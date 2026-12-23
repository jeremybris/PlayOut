// Steam provider: locates the client through the registry, enumerates every library's appmanifest_*.acf, reads play
// time from the active user's localconfig.vdf and picks up Steam's own cached artwork.
// Recipes: docs/research/playnite-stores.md §4.1 and docs/research/metadata-apis.md §5.4.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::bail;
use async_trait::async_trait;
use indexmap::{IndexMap, IndexSet};
use num_bigint::BigInt;
use parking_lot::Mutex;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::translate_vars;
use playout_shared::types::{
    ClientInfo, GameMetadata, GameMetadataLinks, LaunchSpec, MediaKind, Platform, ScannedGame,
    SourceId, StoreSourceId, TrackingSpec,
};
use regex::Regex;
use serde_json::Value;

use super::types::{GameProvider, ScanContext};
use crate::favorites::favorites_file::without_lone_surrogates;
use crate::i18n::t_main;
use crate::logger::{create_logger, Logger};
use crate::system::registry::{read_registry_key, ReadRegistryKeyOptions, RegistryHive};
use crate::util::fs::{is_directory, is_file, list_dir, read_text_if_exists, stat_safe, StatsExt};
use crate::util::paths::{known_folders, lexical_normalize, normalize_path};
use crate::util::text::js_trim;
use crate::util::vdf::{parse_vdf, vdf_get, vdf_number, vdf_string, VdfObject, VdfValue};

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("steam"));

/// steamid64 = STEAM_ID64_BASE + accountid. The 64-bit ids do not fit a double, hence a big integer.
const STEAM_ID64_BASE: u64 = 76_561_197_960_265_728;
/// AppState.StateFlags bit for FullyInstalled (Playnite's AppStateFlags).
const STATE_FULLY_INSTALLED: i64 = 4;
/// The scan service detects the client right before scanning; a fresh detection is reused for this long.
const DETECT_CACHE_MS: u64 = 60_000;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

// JS `\d` is an ASCII digit and `\b` an ASCII word boundary: spelled out, since the `regex` crate's are Unicode.
static MANIFEST_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i-u)^appmanifest_([0-9]+)\.acf$"));
static SHA1_NAME_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^[0-9a-f]{40}$"));
static ICON_FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^[0-9a-f]{40}\.(jpg|jpeg|png|ico)$"));

const COVER_FILES: &[&str] = &[
    "library_600x900_2x.jpg",
    "library_600x900.jpg",
    "library_capsule.jpg",
];
const HERO_FILES: &[&str] = &["library_hero.jpg"];
const LOGO_FILES: &[&str] = &["logo.png"];

#[derive(Debug, Clone, PartialEq)]
pub struct SteamAppManifest {
    pub app_id: i64,
    /// Display name without trademark symbols; empty when the manifest carries no name.
    pub name: String,
    /// Folder name under steamapps\common (a name, not a path); empty when missing.
    pub install_dir: String,
    pub state_flags: i64,
    /// Unix seconds; 0 when the app was never played on this machine.
    pub last_played: i64,
    /// Bytes; 0 when unknown.
    pub size_on_disk: i64,
    /// Installed build; 0 until Steam commits a fresh install (the manifest then describes a download in progress).
    pub build_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SteamAppStats {
    pub playtime_minutes: Option<i64>,
    /// Unix seconds.
    pub last_played: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SteamLoginUser {
    pub steam_id64: String,
    /// The userdata\<accountId> folder name.
    pub account_id: String,
    pub account_name: String,
    pub most_recent: bool,
    pub auto_login: bool,
    pub timestamp: i64,
}

/// `Partial<Record<'cover' | 'hero' | 'logo' | 'icon', string>>`: only ever those four kinds.
pub type SteamLocalMedia = IndexMap<MediaKind, String>;

#[derive(Debug, Clone, PartialEq)]
pub struct SteamDetection {
    pub info: ClientInfo,
    /// Steam install directory (backslashes, no trailing separator); None when not installed.
    pub root: Option<String>,
    /// HKCU AutoLoginUser account name; helps pick the userdata folder that holds play time.
    pub auto_login_user: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SteamScanOptions {
    pub auto_login_user: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SteamScanResult {
    pub games: Vec<ScannedGame>,
    /// Libraries of libraryfolders.vdf this scan could not look into (an unplugged or sleeping drive, an unreadable
    /// steamapps folder). Nothing is known about their games: they are neither installed nor uninstalled by this
    /// scan.
    pub unreachable_libraries: Vec<String>,
}

// ---------------------------------------------------------------------------
// Non-game manifests
// ---------------------------------------------------------------------------

/// Tools, runtimes and helper apps that ship with their own appmanifest but are not games. The research only names
/// 228980 (Playnite's single exclusion); the others are Valve's well-known tool app ids plus 4099820, which Ubisoft
/// titles install next to themselves (verified on the development machine).
const NON_GAME_APP_IDS: &[(i64, &str)] = &[
    (228980, "Steamworks Common Redistributables"),
    (1007, "Steamworks SDK Redist"),
    (250820, "SteamVR"),
    (323910, "SteamVR Performance Test"),
    (1070560, "Steam Linux Runtime 1.0 (scout)"),
    (1391110, "Steam Linux Runtime 2.0 (soldier)"),
    (1628350, "Steam Linux Runtime 3.0 (sniper)"),
    (858280, "Proton 3.7"),
    (930400, "Proton 3.7 Beta"),
    (961940, "Proton 3.16"),
    (996510, "Proton 3.16 Beta"),
    (1054830, "Proton 4.2"),
    (1113280, "Proton 4.11"),
    (1245040, "Proton 5.0"),
    (1420170, "Proton 5.13"),
    (1580130, "Proton 6.3"),
    (1887720, "Proton 7.0"),
    (2348590, "Proton 8.0"),
    (2805730, "Proton 9.0"),
    (1493710, "Proton Experimental"),
    (2180100, "Proton Hotfix"),
    (1826330, "Proton EasyAntiCheat Runtime"),
    (1161040, "Proton BattlEye Runtime"),
    (4099820, "Ubisoft Connect Services"),
];

/// Valve's Proton tools are named "Proton <major>.<minor>", "Proton Experimental", "Proton Hotfix",
/// "Proton EasyAntiCheat Runtime" and "Proton BattlEye Runtime" (install folder "Proton - Experimental"). A bare
/// /^proton\b/ would also drop real games such as "Proton Pulse" (appid 295070).
const PROTON_TOOL_PATTERN: &str = r"(?i-u)^proton (?:- )?(?:[0-9]+\.[0-9]+|experimental|hotfix|easyanticheat runtime|battleye runtime)\b";

struct NonGameRule {
    pattern: Regex,
    reason: &'static str,
}

fn rule(pattern: &str, reason: &'static str) -> NonGameRule {
    NonGameRule {
        pattern: re(pattern),
        reason,
    }
}

// `(?i-u)`: JS ignores case without Unicode folding here (no `u` flag) and its `\b` is the ASCII one.
static NON_GAME_NAME_RULES: LazyLock<Vec<NonGameRule>> = LazyLock::new(|| {
    vec![
        rule(PROTON_TOOL_PATTERN, "Proton compatibility tool"),
        rule(r"(?i-u)^steam linux runtime\b", "Steam Linux Runtime"),
        rule(r"(?i-u)^steamworks\b", "Steamworks tool"),
        rule(r"(?i-u)^steamvr\b", "SteamVR tool"),
        rule(r"(?i-u)\bredistributables?\b", "redistributable package"),
        rule(r"(?i-u)\bdedicated server\b", "dedicated server"),
        rule(
            r"(?i-u)\b(sdk|authoring tools|developer tools|dev tools|mod(?:ding)? tools|workshop tools|creation kit)\b",
            "development tool",
        ),
        rule(r"(?i-u)\b(soundtrack|original score|ost)$", "soundtrack"),
        rule(r"(?i-u)^ubisoft connect services$", "launcher helper"),
    ]
});

/// Fallback when a manifest has no name: Valve's tool install folders follow fixed patterns.
static NON_GAME_INSTALLDIR_RULES: LazyLock<Vec<NonGameRule>> = LazyLock::new(|| {
    vec![
        rule(r"(?i-u)^steamlinuxruntime", "Steam Linux Runtime"),
        rule(PROTON_TOOL_PATTERN, "Proton compatibility tool"),
        rule(
            r"(?i-u)^steamworks shared$",
            "Steamworks Common Redistributables",
        ),
    ]
});

// ---------------------------------------------------------------------------
// Pure parsers (unit-tested with inline fixtures)
// ---------------------------------------------------------------------------

/// parse_vdf from util/vdf.rs rejects a quoted value that is not closed before the end of the text
/// (@node-steam/vdf would loop forever on it). Steam writes manifests via .tmp + rename, but a crash can still
/// leave a half-written .acf and one such file must not freeze the main process.
pub fn parse_steam_vdf(text: &str) -> anyhow::Result<VdfObject> {
    parse_vdf(text)
}

/// @node-steam/vdf keeps backslash escapes verbatim; Valve's KeyValues text escapes \\, \", \n and \t.
pub fn unescape_vdf(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek() {
                Some('n') => {
                    chars.next();
                    out.push('\n');
                    continue;
                }
                Some('t') => {
                    chars.next();
                    out.push('\t');
                    continue;
                }
                Some(&c @ ('\\' | '"')) => {
                    chars.next();
                    out.push(c);
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out
}

/// What JS `\s` matches.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// Playnite's RemoveTrademarks plus whitespace cleanup.
pub fn normalize_steam_title(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut in_space = false;
    for c in name.chars() {
        if matches!(c, '™' | '®' | '©') {
            continue;
        }
        if is_js_space(c) {
            in_space = true;
            continue;
        }
        if in_space && !out.is_empty() {
            out.push(' ');
        }
        in_space = false;
        out.push(c);
    }
    out
}

fn vdf_text(value: Option<&VdfValue>) -> Option<String> {
    vdf_string(value).map(|text| unescape_vdf(&text))
}

/// `Number(value)` of a VDF field as a whole number.
///
/// PORT-NOTE: the TS fields are doubles; Steam only ever writes whole numbers there, and a fraction is dropped.
fn vdf_integer(value: Option<&VdfValue>) -> Option<i64> {
    vdf_number(value).map(|n| n.trunc() as i64)
}

fn is_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Backslashes, no trailing separator, but keep the separator of a bare drive root ("D:\").
fn to_windows_path(path: &str) -> String {
    // Linux: Steam writes ordinary POSIX paths, only the trailing separator goes.
    if !cfg!(windows) {
        let trimmed = js_trim(path).trim_end_matches('/');
        return if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        };
    }
    let win = js_trim(path).replace('/', "\\");
    let win = win.trim_end_matches('\\');
    let bytes = win.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        format!("{win}\\")
    } else {
        win.to_string()
    }
}

/// Library roots from steamapps\libraryfolders.vdf: numeric keys hold either a path string (old clients) or an object
/// with a `path` child. The Steam folder itself is always included because old clients did not list it.
pub fn parse_library_folders(text: &str, steam_root: &str) -> anyhow::Result<Vec<String>> {
    let parsed = parse_steam_vdf(text)?;
    let folders = vdf_get(&parsed, &["libraryfolders"]);
    let mut paths: Vec<String> = Vec::new();
    if let Some(VdfValue::Object(folders)) = folders {
        for (key, value) in folders {
            if !is_ascii_digits(key) {
                continue;
            }
            let path = match value {
                VdfValue::Object(_) => vdf_text(vdf_get(value, &["path"])),
                // `typeof null === 'object'`: looked into, and nothing is there.
                VdfValue::Null => None,
                other => vdf_text(Some(other)),
            };
            if let Some(path) = path {
                if !js_trim(&path).is_empty() {
                    paths.push(path);
                }
            }
        }
    }
    paths.push(steam_root.to_string());
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for path in paths {
        let win = to_windows_path(&path);
        let key = normalize_path(&win);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        out.push(win);
    }
    Ok(out)
}

/// Parse one appmanifest_<appid>.acf. None when there is no AppState block or no usable app id.
pub fn parse_app_manifest(text: &str) -> anyhow::Result<Option<SteamAppManifest>> {
    let parsed = parse_steam_vdf(text)?;
    let Some(state @ VdfValue::Object(_)) = vdf_get(&parsed, &["AppState"]) else {
        return Ok(None);
    };
    let app_id = match vdf_number(vdf_get(state, &["appid"])) {
        Some(n) if n.fract() == 0.0 && n > 0.0 => n as i64,
        _ => return Ok(None),
    };
    let name = vdf_text(vdf_get(state, &["name"]))
        .or_else(|| vdf_text(vdf_get(state, &["UserConfig", "name"])))
        .unwrap_or_default();
    let install_dir = vdf_text(vdf_get(state, &["installdir"])).unwrap_or_default();
    Ok(Some(SteamAppManifest {
        app_id,
        name: normalize_steam_title(&name),
        install_dir: js_trim(&install_dir).to_string(),
        state_flags: vdf_integer(vdf_get(state, &["StateFlags"])).unwrap_or(0),
        last_played: vdf_integer(vdf_get(state, &["LastPlayed"])).unwrap_or(0),
        size_on_disk: vdf_integer(vdf_get(state, &["SizeOnDisk"])).unwrap_or(0),
        build_id: vdf_integer(vdf_get(state, &["buildid"])).unwrap_or(0),
    }))
}

/// StateFlags bits that mean Steam is writing the app right now (UpdateRunning, UpdateStarted, Preallocating,
/// Downloading, Staging, Committing). UpdateRequired (2) and UpdatePaused (512) are not among them: an installed game
/// with a pending update is still installed.
const STATE_INSTALLING_BITS: i64 = 256 | 1024 | 524288 | 1048576 | 2097152 | 4194304;

/// Bit 4 (FullyInstalled), unless the manifest is a fresh install still in flight: Steam sets bit 4 early (StateFlags
/// 1030 / 1542 mid-download) but writes `buildid` only at the commit, so an installing bit together with `buildid 0`
/// is a download in progress, not an installed game. An installed game being updated keeps its old build id.
///
/// `build_id` is 1 when left out.
pub fn is_fully_installed(state_flags: i64, build_id: Option<i64>) -> bool {
    let build_id = build_id.unwrap_or(1);
    if state_flags & STATE_FULLY_INSTALLED == 0 {
        return false;
    }
    !(build_id == 0 && state_flags & STATE_INSTALLING_BITS != 0)
}

/// Why a manifest is not a game (tool, runtime, redistributable, soundtrack...), or None when it is one.
///
/// PORT-NOTE: TS takes `Pick<SteamAppManifest, 'appId' | 'name' | 'installDir'>`; the three fields are the
/// parameters here.
pub fn non_game_reason(app_id: i64, name: &str, install_dir: &str) -> Option<&'static str> {
    if let Some((_, known)) = NON_GAME_APP_IDS.iter().find(|(id, _)| *id == app_id) {
        return Some(known);
    }
    for rule in NON_GAME_NAME_RULES.iter() {
        if rule.pattern.is_match(name) {
            return Some(rule.reason);
        }
    }
    for rule in NON_GAME_INSTALLDIR_RULES.iter() {
        if rule.pattern.is_match(install_dir) {
            return Some(rule.reason);
        }
    }
    None
}

/// `Math.round`: halves go up.
fn js_round(n: f64) -> f64 {
    (n + 0.5).floor()
}

/// Per-app play time from userdata\<accountid>\config\localconfig.vdf. Only the nested
/// UserLocalConfigStore > Software > Valve > Steam > apps block is read; the root-level "apps" block holds controller
/// settings. Mod entries ("70_1234") are ignored.
pub fn parse_local_config(text: &str) -> anyhow::Result<IndexMap<i64, SteamAppStats>> {
    let mut stats: IndexMap<i64, SteamAppStats> = IndexMap::new();
    let parsed = parse_steam_vdf(text)?;
    let apps = vdf_get(
        &parsed,
        &["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"],
    );
    let Some(VdfValue::Object(apps)) = apps else {
        return Ok(stats);
    };
    for (key, value) in apps {
        if !is_ascii_digits(key) || !value.is_object() {
            continue;
        }
        let playtime = vdf_number(vdf_get(value, &["Playtime"]));
        let disconnected = vdf_number(vdf_get(value, &["PlaytimeDisconnected"]));
        let last_played = vdf_number(vdf_get(value, &["LastPlayed"]));
        let mut entry = SteamAppStats::default();
        if playtime.is_some() || disconnected.is_some() {
            // Steam's own total adds offline minutes to the synced ones (Playnite: playtime_forever +
            // playtime_disconnected).
            let total = js_round(playtime.unwrap_or(0.0) + disconnected.unwrap_or(0.0));
            entry.playtime_minutes = Some(total.max(0.0) as i64);
        }
        if let Some(last_played) = last_played.filter(|n| *n > 0.0) {
            entry.last_played = Some(last_played.floor() as i64);
        }
        if entry.playtime_minutes.is_some() || entry.last_played.is_some() {
            // `Number(key)`: a whole number (digits only), beyond 2^53 as a double would hold it.
            let app_id = key
                .parse::<i64>()
                .unwrap_or_else(|_| key.parse::<f64>().map_or(i64::MAX, |n| n as i64));
            stats.insert(app_id, entry);
        }
    }
    Ok(stats)
}

/// Users from config\loginusers.vdf (keys are steamid64 values).
pub fn parse_login_users(text: &str) -> anyhow::Result<Vec<SteamLoginUser>> {
    let parsed = parse_steam_vdf(text)?;
    let mut out = Vec::new();
    let Some(VdfValue::Object(users)) = vdf_get(&parsed, &["users"]) else {
        return Ok(out);
    };
    let base = BigInt::from(STEAM_ID64_BASE);
    for (steam_id64, value) in users {
        if !is_ascii_digits(steam_id64) || !value.is_object() {
            continue;
        }
        let Ok(id) = steam_id64.parse::<BigInt>() else {
            continue;
        };
        let account_id = id - &base;
        if account_id <= BigInt::from(0) {
            continue;
        }
        out.push(SteamLoginUser {
            steam_id64: steam_id64.clone(),
            account_id: account_id.to_string(),
            account_name: vdf_text(vdf_get(value, &["AccountName"])).unwrap_or_default(),
            most_recent: vdf_number(vdf_get(value, &["MostRecent"])) == Some(1.0),
            auto_login: vdf_number(vdf_get(value, &["AutoLogin"])) == Some(1.0),
            timestamp: vdf_integer(vdf_get(value, &["timestamp"])).unwrap_or(0),
        });
    }
    Ok(out)
}

/// Account ids to try for play time, most likely active user first: MostRecent "1" (older clients), the registry's
/// AutoLoginUser, AutoLogin "1", then the newest timestamp. userdata folders that loginusers.vdf does not mention come
/// last, in the order given.
pub fn order_account_candidates(
    users: &[SteamLoginUser],
    userdata_folders: &[String],
    auto_login_user: Option<&str>,
) -> Vec<String> {
    let mut by_time: Vec<&SteamLoginUser> = users.iter().collect();
    // Stable, like Array.prototype.sort.
    by_time.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    let wanted = auto_login_user
        .map(|name| js_trim(name).to_lowercase())
        .filter(|name| !name.is_empty());
    let mut ordered: IndexSet<String> = IndexSet::new();
    for user in by_time.iter().filter(|u| u.most_recent) {
        ordered.insert(user.account_id.clone());
    }
    if let Some(wanted) = &wanted {
        for user in by_time
            .iter()
            .filter(|u| u.account_name.to_lowercase() == *wanted)
        {
            ordered.insert(user.account_id.clone());
        }
    }
    for user in by_time.iter().filter(|u| u.auto_login) {
        ordered.insert(user.account_id.clone());
    }
    for user in &by_time {
        ordered.insert(user.account_id.clone());
    }
    for folder in userdata_folders.iter().filter(|f| is_ascii_digits(f)) {
        ordered.insert(folder.clone());
    }
    ordered.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Local artwork
// ---------------------------------------------------------------------------

/// Node's `join`: the parts under `base`, normalized without touching the disk.
fn join(base: impl AsRef<Path>, parts: &[&str]) -> PathBuf {
    let mut path = base.as_ref().to_path_buf();
    for part in parts {
        path.push(part);
    }
    lexical_normalize(path)
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Local art from appcache\librarycache. Current clients keep one folder per app (`<appid>\library_600x900.jpg`,
/// `logo.png`, `library_hero.jpg`, the icon as `<sha1>.jpg`, and `<sha1>\` subfolders with the newest assets, which
/// win over the top-level files only when those are missing); clients before mid-2024 used flat
/// `<appid>_library_600x900.jpg` style names. Returns absolute paths.
pub async fn find_library_cache_art(cache_dir: impl AsRef<Path>, app_id: i64) -> SteamLocalMedia {
    let cache_dir = cache_dir.as_ref();
    let mut media: SteamLocalMedia = IndexMap::new();
    let app_dir = join(cache_dir, &[&app_id.to_string()]);
    let entries = list_dir(&app_dir).await;
    if !entries.is_empty() {
        let mut dated: Vec<(PathBuf, f64)> = Vec::new();
        for entry in entries
            .iter()
            .filter(|e| e.is_directory() && SHA1_NAME_RE.is_match(&e.name))
        {
            let path = join(&app_dir, &[&entry.name]);
            let mtime = stat_safe(&path).await.map_or(0.0, |s| s.mtime_ms());
            dated.push((path, mtime));
        }
        dated.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let mut dirs: Vec<PathBuf> = vec![app_dir.clone()];
        dirs.extend(dated.into_iter().map(|(path, _)| path));
        for (index, dir) in dirs.iter().enumerate() {
            let listed;
            let files = if index == 0 {
                &entries
            } else {
                listed = list_dir(dir).await;
                &listed
            };
            // A `Map`: a second file of the same lower-cased name replaces the path and keeps the first one's place.
            let mut names: IndexMap<String, String> = IndexMap::new();
            for file in files.iter().filter(|f| f.is_file()) {
                names.insert(
                    file.name.to_lowercase(),
                    path_text(&join(dir, &[&file.name])),
                );
            }
            // Only set a kind when a file was found: no kind is ever reported without a path.
            let mut assign = |kind: MediaKind, candidates: &[&str]| {
                if media.get(&kind).is_some_and(|path| !path.is_empty()) {
                    return;
                }
                for candidate in candidates {
                    if let Some(path) = names.get(*candidate).filter(|path| !path.is_empty()) {
                        media.insert(kind, path.clone());
                        return;
                    }
                }
            };
            assign(MediaKind::Cover, COVER_FILES);
            assign(MediaKind::Hero, HERO_FILES);
            assign(MediaKind::Logo, LOGO_FILES);
            if !media.contains_key(&MediaKind::Icon) {
                if let Some((_, path)) = names.iter().find(|(name, _)| ICON_FILE_RE.is_match(name))
                {
                    media.insert(MediaKind::Icon, path.clone());
                }
            }
        }
    }
    let flat: [(MediaKind, String); 4] = [
        (MediaKind::Cover, format!("{app_id}_library_600x900.jpg")),
        (MediaKind::Hero, format!("{app_id}_library_hero.jpg")),
        (MediaKind::Logo, format!("{app_id}_logo.png")),
        (MediaKind::Icon, format!("{app_id}_icon.jpg")),
    ];
    for (kind, name) in flat {
        if media.contains_key(&kind) {
            continue;
        }
        let path = join(cache_dir, &[&name]);
        if is_file(&path).await {
            media.insert(kind, path_text(&path));
        }
    }
    media
}

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

/// `new Date(seconds * 1000).toISOString()`, None for no time or one a JS Date cannot hold.
fn unix_to_iso(seconds: Option<i64>) -> Option<String> {
    let seconds = seconds.filter(|s| *s > 0)?;
    let millis = seconds.checked_mul(1000)?;
    // The range of a JS Date: 8.64e15 ms either side of the epoch.
    if millis > 8_640_000_000_000_000 {
        return None;
    }
    let date = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(millis)?;
    use chrono::Datelike;
    if date.year() > 9999 {
        // toISOString's expanded years: "+275760-09-13T00:00:00.000Z".
        return Some(format!(
            "+{:06}{}",
            date.year(),
            date.format("-%m-%dT%H:%M:%S%.3fZ")
        ));
    }
    Some(date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

struct LibraryFolders {
    existing: Vec<String>,
    unreachable: Vec<String>,
}

/// The libraries to scan and the ones that cannot be reached. A library whose own folder is gone (the drive is not
/// there) is unreachable; one whose folder is there without a steamapps folder is not a library any more (skipped).
async fn read_library_folders(root: &str, logger: &Logger) -> LibraryFolders {
    let file = join(root, &["steamapps", "libraryfolders.vdf"]);
    let text = read_text_if_exists(&file).await;
    let mut libraries = vec![root.to_string()];
    match text {
        None => logger.info(format!(
            "steam: {} not found; scanning the Steam folder only",
            file.display()
        )),
        Some(text) => match parse_library_folders(&text, root) {
            Ok(parsed) => libraries = parsed,
            Err(err) => logger.warn(format!(
                "steam: cannot parse {}: {err}; scanning the Steam folder only",
                file.display()
            )),
        },
    }
    let mut existing = Vec::new();
    let mut unreachable = Vec::new();
    for library in libraries {
        if is_directory(join(&library, &["steamapps"])).await {
            existing.push(library);
        } else if is_directory(&library).await {
            logger.debug(format!(
                "steam: library {library} has no steamapps folder; skipped"
            ));
        } else {
            logger.debug(format!(
                "steam: library {library} cannot be reached (unplugged drive?); games kept"
            ));
            unreachable.push(library);
        }
    }
    LibraryFolders {
        existing,
        unreachable,
    }
}

/// The userdata account ids of this Steam install, most likely active user first.
async fn account_candidates(
    root: &str,
    auto_login_user: Option<&str>,
    logger: &Logger,
) -> Vec<String> {
    let login_file = join(root, &["config", "loginusers.vdf"]);
    let login_text = read_text_if_exists(&login_file).await;
    let mut users: Vec<SteamLoginUser> = Vec::new();
    match login_text {
        None => logger.debug(format!("steam: {} not found", login_file.display())),
        Some(text) => match parse_login_users(&text) {
            Ok(parsed) => users = parsed,
            Err(err) => logger.warn(format!(
                "steam: cannot parse {}: {err}",
                login_file.display()
            )),
        },
    }
    let userdata = join(root, &["userdata"]);
    // The active user's localconfig.vdf is rewritten on every Steam exit: newest first is the best fallback order.
    let mut dated: Vec<(String, f64)> = Vec::new();
    for entry in list_dir(&userdata)
        .await
        .into_iter()
        .filter(|e| e.is_directory() && is_ascii_digits(&e.name))
    {
        let config = join(&userdata, &[&entry.name, "config", "localconfig.vdf"]);
        let mtime = stat_safe(&config).await.map_or(0.0, |s| s.mtime_ms());
        dated.push((entry.name, mtime));
    }
    dated.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let folders: Vec<String> = dated.into_iter().map(|(name, _)| name).collect();
    order_account_candidates(&users, &folders, auto_login_user)
}

/// Play time of the most likely active user; an empty map when no localconfig.vdf can be read.
async fn read_user_stats(
    root: &str,
    auto_login_user: Option<&str>,
    logger: &Logger,
) -> IndexMap<i64, SteamAppStats> {
    let userdata = join(root, &["userdata"]);
    for account_id in account_candidates(root, auto_login_user, logger).await {
        let file = join(&userdata, &[&account_id, "config", "localconfig.vdf"]);
        let Some(text) = read_text_if_exists(&file).await else {
            continue;
        };
        match parse_local_config(&text) {
            Ok(stats) => {
                logger.debug(format!(
                    "steam: play time from {} ({} apps)",
                    file.display(),
                    stats.len()
                ));
                return stats;
            }
            Err(err) => logger.warn(format!("steam: cannot parse {}: {err}", file.display())),
        }
    }
    logger.info("steam: no readable localconfig.vdf; play time and last played are unavailable");
    IndexMap::new()
}

fn steam_platform() -> Platform {
    STORE_PLATFORMS
        .get(&StoreSourceId::Steam)
        .cloned()
        .expect("the Steam platform row")
}

fn build_scanned_game(
    manifest: &SteamAppManifest,
    install_dir: String,
    media: SteamLocalMedia,
    stats: Option<&SteamAppStats>,
) -> ScannedGame {
    let app_id = manifest.app_id;
    let last_played = stats
        .and_then(|s| s.last_played)
        .or_else(|| (manifest.last_played > 0).then_some(manifest.last_played));
    let mut extra: IndexMap<String, Value> = IndexMap::new();
    extra.insert("steamAppId".to_string(), Value::from(app_id));
    // Always written (0 = unknown): scans merge extra, so a stale size must be overwritten, not left behind.
    extra.insert(
        "sizeOnDisk".to_string(),
        Value::from(manifest.size_on_disk.max(0)),
    );
    let title = if !manifest.name.is_empty() {
        manifest.name.clone()
    } else if !manifest.install_dir.is_empty() {
        manifest.install_dir.clone()
    } else {
        format!("Steam app {app_id}")
    };
    ScannedGame {
        source: SourceId::Steam,
        external_id: app_id.to_string(),
        platform_id: steam_platform().id,
        title,
        install_dir: Some(install_dir.clone()),
        exe_path: None,
        rom_path: None,
        launch: LaunchSpec::Uri {
            uri: format!("steam://rungameid/{app_id}"),
        },
        tracking: TrackingSpec::InstallDir { install_dir },
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: stats.and_then(|s| s.playtime_minutes),
        last_played: unix_to_iso(last_played),
        local_media: (!media.is_empty()).then_some(media),
        metadata: Some(GameMetadata {
            links: Some(GameMetadataLinks {
                store: Some(format!("https://store.steampowered.com/app/{app_id}")),
                ..Default::default()
            }),
            ..Default::default()
        }),
        extra: Some(extra),
    }
}

/// `corrupt` marks a file that should not exist in that shape (unreadable, no AppState); routine skips stay at debug
/// level.
enum ManifestOutcome {
    Game(Box<ScannedGame>),
    Skip { reason: String, corrupt: bool },
}

fn skip(reason: impl Into<String>) -> ManifestOutcome {
    ManifestOutcome::Skip {
        reason: reason.into(),
        corrupt: false,
    }
}

fn corrupt(reason: &str) -> ManifestOutcome {
    ManifestOutcome::Skip {
        reason: reason.to_string(),
        corrupt: true,
    }
}

/// `basename(dir) === dir`: a plain name, no folder in front of it.
fn is_plain_name(dir: &str) -> bool {
    if dir.contains('/') {
        return false;
    }
    if cfg!(windows) {
        let bytes = dir.as_bytes();
        // win32.basename also drops a drive ("C:name").
        let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        return !dir.contains('\\') && !drive;
    }
    true
}

async fn scan_manifest(
    file: &Path,
    library: &str,
    cache_dir: &Path,
    stats: &IndexMap<i64, SteamAppStats>,
    seen: &HashSet<i64>,
) -> anyhow::Result<ManifestOutcome> {
    let Some(text) = read_text_if_exists(file).await else {
        return Ok(corrupt("unreadable"));
    };
    let Some(manifest) = parse_app_manifest(&text)? else {
        return Ok(corrupt("no AppState block or app id"));
    };
    if seen.contains(&manifest.app_id) {
        return Ok(skip(format!(
            "app {} already found in another library",
            manifest.app_id
        )));
    }
    if !is_fully_installed(manifest.state_flags, Some(manifest.build_id)) {
        return Ok(skip(format!(
            "not fully installed (StateFlags {}, buildid {})",
            manifest.state_flags, manifest.build_id
        )));
    }
    if let Some(reason) = non_game_reason(manifest.app_id, &manifest.name, &manifest.install_dir) {
        return Ok(skip(format!("not a game: {reason}")));
    }
    let dir = manifest.install_dir.as_str();
    if dir.is_empty() || dir == "." || dir == ".." || !is_plain_name(dir) {
        return Ok(skip("no usable installdir"));
    }
    let install_dir = join(library, &["steamapps", "common", dir]);
    if !is_directory(&install_dir).await {
        let soundtrack = is_directory(join(library, &["steamapps", "music", dir])).await;
        return Ok(skip(if soundtrack {
            "soundtrack".to_string()
        } else {
            format!("install folder missing: {}", install_dir.display())
        }));
    }
    let media = find_library_cache_art(cache_dir, manifest.app_id).await;
    Ok(ManifestOutcome::Game(Box::new(build_scanned_game(
        &manifest,
        path_text(&install_dir),
        media,
        stats.get(&manifest.app_id),
    ))))
}

/// Scan every library of the Steam install at `root`. Exported so tests can run it on a fixture folder.
pub async fn scan_steam_root(
    root: &str,
    ctx: &ScanContext,
    options: SteamScanOptions,
) -> Vec<ScannedGame> {
    scan_steam_libraries(root, ctx, options).await.games
}

/// The appmanifest files of a steamapps folder, by app id; an error when the folder cannot be listed.
async fn list_manifests(steamapps: &Path) -> std::io::Result<Vec<(PathBuf, f64)>> {
    let mut manifests: Vec<(PathBuf, f64)> = Vec::new();
    let mut entries = tokio::fs::read_dir(steamapps).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(found) = MANIFEST_RE.captures(&name) else {
            continue;
        };
        let is_file = entry.file_type().await.is_ok_and(|t| t.is_file());
        if is_file {
            let app_id = found[1].parse::<f64>().unwrap_or(f64::NAN);
            manifests.push((join(steamapps, &[&name]), app_id));
        }
    }
    manifests.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(manifests)
}

/// `scan_steam_root` plus the libraries the scan could not reach (their games must not be marked uninstalled).
pub async fn scan_steam_libraries(
    root: &str,
    ctx: &ScanContext,
    options: SteamScanOptions,
) -> SteamScanResult {
    let logger = &ctx.log;
    let LibraryFolders {
        existing: libraries,
        mut unreachable,
    } = read_library_folders(root, logger).await;
    let stats = read_user_stats(root, options.auto_login_user.as_deref(), logger).await;
    let cache_dir = join(root, &["appcache", "librarycache"]);
    let mut games: Vec<ScannedGame> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut skipped = 0usize;
    for library in &libraries {
        ctx.progress(
            games.len(),
            Some(&t_main(
                "mainApp.scan.steamLibrary",
                Some(&translate_vars! { "folder" => library }),
            )),
        );
        let steamapps = join(library, &["steamapps"]);
        // Not `list_dir`: it answers an unreadable folder with an empty list, which would read as "nothing
        // installed".
        let manifests = match list_manifests(&steamapps).await {
            Ok(manifests) => manifests,
            Err(err) => {
                unreachable.push(library.clone());
                logger.debug(format!(
                    "steam: library {library} cannot be read ({err}); games kept"
                ));
                continue;
            }
        };
        let mut found = 0usize;
        for (file, _) in &manifests {
            match scan_manifest(file, library, &cache_dir, &stats, &seen).await {
                Ok(ManifestOutcome::Game(game)) => {
                    if let Ok(app_id) = game.external_id.parse::<i64>() {
                        seen.insert(app_id);
                    }
                    games.push(*game);
                    found += 1;
                }
                Ok(ManifestOutcome::Skip { reason, corrupt }) => {
                    skipped += 1;
                    if corrupt {
                        logger.warn(format!("steam: {}: skipped, {reason}", file.display()));
                    } else {
                        logger.debug(format!("steam: {}: {reason}", file.display()));
                    }
                }
                Err(err) => {
                    skipped += 1;
                    logger.warn(format!("steam: {}: skipped, {err}", file.display()));
                }
            }
        }
        ctx.progress(
            games.len(),
            Some(&t_main(
                "mainApp.scan.steamLibraryFound",
                Some(&translate_vars! { "folder" => library, "count" => found }),
            )),
        );
    }
    logger.info(format!(
        "steam: {} installed games in {} {}, {skipped} manifests skipped",
        games.len(),
        libraries.len(),
        if libraries.len() == 1 {
            "library"
        } else {
            "libraries"
        }
    ));
    if !unreachable.is_empty() {
        logger.info(format!(
            "steam: unreachable library folders, games kept: {}",
            unreachable.join(", ")
        ));
    }
    SteamScanResult {
        games,
        unreachable_libraries: unreachable,
    }
}

// ---------------------------------------------------------------------------
// Client detection
// ---------------------------------------------------------------------------

/// A registry value as text. Read through the value's JSON form (text, a number, a list of texts or null), so this
/// does not depend on how the registry module names its variants.
fn registry_string<T: serde::Serialize>(value: Option<&T>) -> Option<String> {
    let non_empty = |text: &str| {
        let text = js_trim(text);
        (!text.is_empty()).then(|| text.to_string())
    };
    match serde_json::to_value(value?).ok()? {
        Value::String(text) => non_empty(&text),
        Value::Number(n) => Some(match n.as_i64() {
            Some(whole) => whole.to_string(),
            None => n.to_string(),
        }),
        Value::Array(items) => items.first().and_then(Value::as_str).and_then(non_empty),
        _ => None,
    }
}

/// Node's `dirname` for a registry path.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => path_text(parent),
        _ => ".".to_string(),
    }
}

/// Locate the Steam client: HKCU SteamPath / SteamExe, then the 32-bit HKLM InstallPath, then the default folder.
/// A candidate only counts when steam.exe exists in it.
///
/// PORT-NOTE: the TS wrapped each registry lookup in a try/catch that logged "registry lookup failed";
/// `read_registry_key` answers None instead of failing, so there is nothing to catch.
pub async fn detect_steam(logger: Option<Logger>) -> SteamDetection {
    let logger = logger.unwrap_or_else(|| LOG.clone());
    if cfg!(target_os = "linux") {
        return detect_steam_linux(Some(logger), None).await;
    }
    let mut auto_login_user: Option<String> = None;
    for source in 0..3 {
        let candidates: Vec<String> = match source {
            0 => {
                let key = read_registry_key(
                    RegistryHive::Hkcu,
                    "Software\\Valve\\Steam",
                    ReadRegistryKeyOptions {
                        depth: Some(0),
                        ..Default::default()
                    },
                )
                .await;
                match key {
                    None => Vec::new(),
                    Some(key) => {
                        auto_login_user = registry_string(key.values.get("AutoLoginUser"));
                        let steam_path = registry_string(key.values.get("SteamPath"));
                        let steam_exe = registry_string(key.values.get("SteamExe"));
                        [steam_path, steam_exe.map(|exe| dirname(&exe))]
                            .into_iter()
                            .flatten()
                            .filter(|p| !p.is_empty())
                            .collect()
                    }
                }
            }
            1 => {
                let key = read_registry_key(
                    RegistryHive::Hklm,
                    "SOFTWARE\\WOW6432Node\\Valve\\Steam",
                    ReadRegistryKeyOptions {
                        depth: Some(0),
                        ..Default::default()
                    },
                )
                .await;
                key.and_then(|key| registry_string(key.values.get("InstallPath")))
                    .into_iter()
                    .collect()
            }
            _ => vec![path_text(&join(
                known_folders().program_files_x86,
                &["Steam"],
            ))],
        };
        for candidate in candidates {
            let root = to_windows_path(&candidate);
            if is_file(join(&root, &["steam.exe"])).await {
                return SteamDetection {
                    info: ClientInfo {
                        installed: true,
                        path: Some(root.clone()),
                        version: None,
                    },
                    root: Some(root),
                    auto_login_user,
                };
            }
            logger.debug(format!("steam: no steam.exe in {root}"));
        }
    }
    SteamDetection {
        info: ClientInfo {
            installed: false,
            path: None,
            version: None,
        },
        root: None,
        auto_login_user,
    }
}

/// Where a Linux Steam install keeps its data, most common first: the `~/.steam` symlinks every package sets up, the
/// XDG data folder, then the Flatpak and Snap sandboxes.
pub fn linux_steam_candidates(home: impl AsRef<Path>) -> Vec<PathBuf> {
    let home = home.as_ref();
    let flatpak: [&str; 3] = [".var", "app", "com.valvesoftware.Steam"];
    vec![
        join(home, &[".steam", "steam"]),
        join(home, &[".steam", "root"]),
        join(home, &[".local", "share", "Steam"]),
        join(home, &[".steam", "debian-installation"]),
        join(
            home.join(flatpak.iter().collect::<PathBuf>()),
            &[".local", "share", "Steam"],
        ),
        join(
            home.join(flatpak.iter().collect::<PathBuf>()),
            &[".steam", "steam"],
        ),
        join(
            home,
            &["snap", "steam", "common", ".local", "share", "Steam"],
        ),
        join(home, &["snap", "steam", "common", ".steam", "steam"]),
    ]
}

/// AutoLoginUser from Steam's `registry.vdf` (its stand-in for the Windows registry on Linux).
pub fn parse_steam_registry_vdf(text: &str) -> Option<String> {
    let parsed = parse_steam_vdf(text).ok()?;
    let steam = vdf_get(&parsed, &["Registry", "HKCU", "Software", "Valve", "Steam"]);
    vdf_text(vdf_get(steam, &["AutoLoginUser"])).filter(|user| !user.is_empty())
}

/// `fs.realpath`: `canonicalize` without the `\\?\` prefix it puts on Windows paths.
async fn realpath(path: &Path) -> std::io::Result<PathBuf> {
    let real = tokio::fs::canonicalize(path).await?;
    let text = real.to_string_lossy();
    if let Some(unc) = text.strip_prefix("\\\\?\\UNC\\") {
        return Ok(PathBuf::from(format!("\\\\{unc}")));
    }
    if let Some(plain) = text.strip_prefix("\\\\?\\") {
        return Ok(PathBuf::from(plain));
    }
    Ok(real)
}

/// Linux: the first candidate that holds a `steamapps` folder; symlinks are resolved so one install is one root.
/// `home` is the user's home folder when left out.
pub async fn detect_steam_linux(logger: Option<Logger>, home: Option<PathBuf>) -> SteamDetection {
    let logger = logger.unwrap_or_else(|| LOG.clone());
    let home = home.unwrap_or_else(crate::util::paths::home_dir);
    for candidate in linux_steam_candidates(&home) {
        if !is_directory(join(&candidate, &["steamapps"])).await {
            continue;
        }
        let root = match realpath(&candidate).await {
            Ok(real) => real,
            Err(err) => {
                logger.debug(format!(
                    "steam: {} not resolved: {err}",
                    candidate.display()
                ));
                candidate.clone()
            }
        };
        let root = path_text(&root);
        let registry = read_text_if_exists(join(&home, &[".steam", "registry.vdf"])).await;
        let auto_login_user = registry
            .filter(|text| !text.is_empty())
            .and_then(|text| parse_steam_registry_vdf(&text));
        return SteamDetection {
            info: ClientInfo {
                installed: true,
                path: Some(root.clone()),
                version: None,
            },
            root: Some(root),
            auto_login_user,
        };
    }
    SteamDetection {
        info: ClientInfo {
            installed: false,
            path: None,
            version: None,
        },
        root: None,
        auto_login_user: None,
    }
}

static LAST_DETECTION: Mutex<Option<(SteamDetection, Instant)>> = Mutex::new(None);

async fn detect(logger: &Logger, max_age_ms: u64) -> SteamDetection {
    let cached = LAST_DETECTION.lock().clone();
    if let Some((detection, at)) = cached {
        if at.elapsed() < Duration::from_millis(max_age_ms) {
            return detection;
        }
    }
    let detection = detect_steam(Some(logger.clone())).await;
    *LAST_DETECTION.lock() = Some((detection.clone(), Instant::now()));
    detection
}

/// JS truthiness of a JSON value.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `JSON.parse`, None where it throws.
///
/// PORT-NOTE: JSON.parse takes half a surrogate pair (a collection name cut in the middle of an emoji); serde_json
/// refuses the whole text, which would lose the list. No Rust string can hold one, so it is read as U+FFFD.
fn json_parse(text: &str) -> Option<Value> {
    serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&without_lone_surrogates(text)))
        .ok()
}

/// The appids in the Hidden collection of Steam's cloud-storage file: a JSON array of `[key, { value, is_deleted }]`
/// whose `user-collections.hidden` value is itself JSON, `{ added: number[], removed: number[] }`. An account that
/// never hid a game has no such entry (an empty set). None when the file cannot be understood, so a torn read while
/// Steam writes it never reads as "nothing is hidden".
pub fn parse_hidden_collection(text: &str) -> Option<HashSet<i64>> {
    let entries = json_parse(text)?;
    let entries = entries.as_array()?;
    let entry = entries.iter().find(|e| {
        e.as_array()
            .and_then(|pair| pair.first())
            .and_then(Value::as_str)
            == Some("user-collections.hidden")
    });
    let record = entry.and_then(|e| e.get(1));
    let Some(record) = record.filter(|record| js_truthy(record)) else {
        return Some(HashSet::new());
    };
    if record.get("is_deleted") == Some(&Value::Bool(true)) {
        return Some(HashSet::new());
    }
    let value = record.get("value")?.as_str()?;
    let collection = json_parse(value)?;
    // Destructuring `null` throws in JS; anything else that is no object simply has no `added`.
    let added = collection.get("added")?.as_array()?;
    let gone: Vec<f64> = collection
        .get("removed")
        .and_then(Value::as_array)
        .map(|removed| removed.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    Some(
        added
            .iter()
            .filter_map(Value::as_f64)
            .filter(|id| id.is_finite() && id.fract() == 0.0 && !gone.contains(id))
            .map(|id| id as i64)
            .collect(),
    )
}

/// The games hidden in the Steam client by its most likely active user, read from the local disk, or None when that
/// cannot be told (no Steam, no account, unreadable file), which leaves the library as it is. sharedconfig.vdf also
/// has `Hidden` flags, but they are stale since Steam moved to collections, so they are not read.
///
/// PORT-NOTE: nothing in here fails (as in TS, where every step catches its own errors); the `Result` is what the
/// caller in main_process matches on.
pub async fn read_steam_hidden_apps(
    logger: Option<Logger>,
) -> anyhow::Result<Option<HashSet<i64>>> {
    let logger = logger.unwrap_or_else(|| LOG.clone());
    let detection = detect(&logger, DETECT_CACHE_MS).await;
    let Some(root) = detection.root else {
        return Ok(None);
    };
    // The active user only: a locked file must not fall through to another account's list.
    let candidates = account_candidates(&root, detection.auto_login_user.as_deref(), &logger).await;
    let Some(account_id) = candidates.first().filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let file = join(
        &root,
        &[
            "userdata",
            account_id,
            "config",
            "cloudstorage",
            "cloud-storage-namespace-1.json",
        ],
    );
    let Some(text) = read_text_if_exists(&file).await else {
        return Ok(None);
    };
    let hidden = parse_hidden_collection(&text);
    if hidden.is_none() {
        logger.warn(format!(
            "steam: cannot read the Hidden collection in {}",
            file.display()
        ));
    }
    Ok(hidden)
}

/// The libraries the last `scan_installed` could not reach (GameProvider.unreachable_roots).
static LAST_UNREACHABLE_LIBRARIES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The Steam provider (TS `steamProvider`).
#[derive(Debug, Clone, Copy, Default)]
pub struct SteamProvider;

#[async_trait]
impl GameProvider for SteamProvider {
    fn id(&self) -> SourceId {
        SourceId::Steam
    }

    fn name(&self) -> String {
        "Steam".to_string()
    }

    fn platforms(&self) -> Vec<Platform> {
        vec![steam_platform()]
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(detect(&LOG, 0).await.info)
    }

    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        let detection = detect(&ctx.log, DETECT_CACHE_MS).await;
        // The scan service only calls this after a positive detection; no root here means the lookup just failed.
        let Some(root) = detection.root else {
            bail!("Steam client not found");
        };
        // Cleared first: a scan that fails must not leave the previous scan's list behind.
        LAST_UNREACHABLE_LIBRARIES.lock().clear();
        let result = scan_steam_libraries(
            &root,
            ctx,
            SteamScanOptions {
                auto_login_user: detection.auto_login_user,
            },
        )
        .await;
        *LAST_UNREACHABLE_LIBRARIES.lock() = result.unreachable_libraries;
        Ok(result.games)
    }

    fn unreachable_roots(&self) -> Vec<String> {
        LAST_UNREACHABLE_LIBRARIES.lock().clone()
    }
}

/// TS `steamProvider`: the one Steam provider of the app.
pub fn steam_provider() -> Arc<dyn GameProvider> {
    Arc::new(SteamProvider)
}
