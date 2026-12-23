//! PCSX2's game list for the games PlayOut launches (docs/emulator-setup.md, "PCSX2's game list").
//!
//! Big Picture's "Game Properties" opens only for a game in PCSX2's game list (FullscreenUI::SwitchToGameSettings looks
//! the running disc up by path, then by serial and CRC, and does nothing without an entry). PlayOut starts PCSX2 with
//! `-batch`, and in batch mode PCSX2 only loads its game list cache (GameList::Refresh(false, true)): a game it never
//! scanned, or whose file changed since (the cached modification time must match), is not listed. So:
//! 1. the game's folder becomes a `[GameList] Paths` entry unless a Paths or RecursivePaths entry already covers it
//!    (also right before a launch: it is cheap);
//! 2. when `gamelist.cache` has no up-to-date record of the game, PCSX2 is started once without a window and without
//!    -batch (it then scans its folders), until the record is there, and asked to close (it saves and exits). The
//!    service runs that in the background ("pre-warm"): a launch never waits for it. Two settings are off for that run
//!    and put back after PCSX2 exited (PCSX2 writes the whole PCSX2.ini when it exits): Big Picture (its window would
//!    show) and the update check at startup (its dialog would). A marker file keeps the values to put back if PlayOut
//!    stops in between.
//! 3. each image a scan that ran to its end did not list gets one more attempt counted (with its size and
//!    modification time); after UNLISTED_ATTEMPTS such scans it is not scanned again until the file or PCSX2 changes,
//!    or UNLISTED_TTL_MS after its last attempt. A scan that was stopped counts nothing.
//!
//! The steady state (folder covered, record current) is read-only: no process list is taken. Whether PCSX2 runs is
//! asked only before something is written.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::task::Poll;
use std::time::{Duration, Instant, UNIX_EPOCH};

use futures::future::{BoxFuture, Either};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::ini::{ini_section_of, read_ini_section, replace_ini_section, set_ini_values};
use super::presets::pad_bindings::add_bindings;
use super::presets::types::HiddenProcess;
use crate::logger::Logger;
use crate::util::paths::resolve;

/// How long the hidden scan may take, closing included (ensure_pcsx2_game_listed's default; the pre-warm's).
pub const SCAN_TIMEOUT_MS: u64 = 20_000;
pub const BACKGROUND_SCAN_TIMEOUT_MS: u64 = 60_000;
const POLL_MS: u64 = 250;
/// A poll's sleep that took this long means the PC slept (or stalled): the run stops and records nothing.
pub const SUSPEND_GAP_MS: u64 = 5_000;
/// How often a running scan checks whether another PCSX2 (one the user started) runs.
pub const OTHERS_CHECK_MS: u64 = 2_000;
/// A game file whose stat takes longer (an offline share, a sleeping drive) is skipped for this pass.
pub const STAT_TIMEOUT_MS: u64 = 2_000;
/// Scans that ran to their end without listing an image before it is no longer scanned.
pub const UNLISTED_ATTEMPTS: u32 = 2;
/// An image's attempts are forgotten this long after its last one (and all of them once PCSX2 itself changed).
pub const UNLISTED_TTL_MS: i64 = 14 * 24 * 60 * 60 * 1000;
/// The shorter wait for images whose last attempt ended with PCSX2 quitting by itself (it crashed on an image, or
/// could not run at all: blocked by Windows security, a missing runtime): the cause may be fixed without PCSX2
/// changing.
pub const UNLISTED_EXIT_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// Left next to PCSX2 during a hidden scan: the settings to put back (JSON).
pub const RESTORE_MARKER: &str = ".playout-scan-restore.json";
/// Images scans did not list, with their attempts (JSON), next to PCSX2.
pub const UNLISTED_FILE: &str = ".playout-unlisted.json";
/// At most this many are remembered (the oldest go first).
pub const UNLISTED_MAX: usize = 500;

/// The files PCSX2's game list holds (GameList::IsScannableFilename: disc images and ELFs, suffix, any case).
const SCANNABLE: [&str; 9] = [
    ".iso", ".bin", ".img", ".mdf", ".gz", ".cso", ".zso", ".chd", ".elf",
];
pub fn pcsx2_scannable(rom: impl AsRef<Path>) -> bool {
    let rom = rom.as_ref().to_string_lossy().to_lowercase();
    SCANNABLE.iter().any(|e| rom.ends_with(e))
}

/// The `{ cwd }` options of [`StartHidden`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartHiddenOptions {
    pub cwd: PathBuf,
}

/// Starts a program without a window and without waiting for it (PresetContext's `start_hidden`).
pub type StartHidden =
    Arc<dyn Fn(&Path, &[String], StartHiddenOptions) -> Box<dyn HiddenProcess> + Send + Sync>;
/// Whether a PCSX2 process is running.
pub type IsRunning = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;
/// Asked while the read-only checks and the hidden scan run: true stops them.
pub type ShouldStop = Arc<dyn Fn() -> bool + Send + Sync>;
/// Whether a PCSX2 process other than the given pid (the hidden one) runs.
pub type OthersRunning = Arc<dyn Fn(Option<u32>) -> BoxFuture<'static, bool> + Send + Sync>;
/// Waits that many milliseconds.
pub type SleepFn = Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>;
/// A clock in milliseconds (monotonic).
pub type NowFn = Arc<dyn Fn() -> f64 + Send + Sync>;
/// The wall clock in milliseconds since the epoch.
pub type WallNowFn = Arc<dyn Fn() -> i64 + Send + Sync>;
/// A game file's size and modification time (`None`: no such file).
pub type StatFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<FileStamp>> + Send + Sync>;

#[derive(Clone)]
pub struct Pcsx2GameListDeps {
    /// The PCSX2 folder PlayOut installed (portable: inis\PCSX2.ini).
    pub emu_dir: PathBuf,
    pub exe: PathBuf,
    /// The game's file.
    pub rom: PathBuf,
    pub log: Logger,
    pub start_hidden: StartHidden,
    /// Whether a PCSX2 process is running. Asked only before a write (two instances would share the files, and a
    /// running one writes its own settings over them when it exits); nothing is written while one runs.
    pub is_running: IsRunning,
    /// false (a launch): never scan; the folder is still added, and 'pending' says a scan is needed. Default true.
    pub scan: Option<bool>,
    /// Asked while the hidden scan runs: true closes it (settings put back), with the result 'aborted'.
    pub should_stop: Option<ShouldStop>,
    /// Whether a PCSX2 process other than `except_pid` (the hidden one) runs. Asked about every OTHERS_CHECK_MS
    /// while the hidden scan runs: one the user started stops the scan (both would write the same files).
    pub others_running: Option<OthersRunning>,
    pub timeout_ms: Option<u64>,
    pub sleep: Option<SleepFn>,
    /// A monotonic clock in ms (default: the time since the program started).
    pub now: Option<NowFn>,
    /// The wall clock, for the age of remembered unlisted images (default: the system's).
    pub wall_now: Option<WallNowFn>,
    /// A game file's size and modification time (tests); bounded by stat_timeout_ms.
    pub stat: Option<StatFn>,
    pub stat_timeout_ms: Option<u64>,
}

/// [`Pcsx2GameListDeps`] for several games at once (`Omit<Pcsx2GameListDeps, 'rom'> & { roms }`).
#[derive(Clone)]
pub struct ListPcsx2GamesOptions {
    pub emu_dir: PathBuf,
    pub exe: PathBuf,
    pub roms: Vec<PathBuf>,
    pub log: Logger,
    pub start_hidden: StartHidden,
    pub is_running: IsRunning,
    pub scan: Option<bool>,
    pub should_stop: Option<ShouldStop>,
    pub others_running: Option<OthersRunning>,
    pub timeout_ms: Option<u64>,
    pub sleep: Option<SleepFn>,
    pub now: Option<NowFn>,
    pub wall_now: Option<WallNowFn>,
    pub stat: Option<StatFn>,
    pub stat_timeout_ms: Option<u64>,
}

impl ListPcsx2GamesOptions {
    /// The same dependencies for `roms` (`{ ...rest, roms }`).
    pub fn from_deps(deps: Pcsx2GameListDeps, roms: Vec<PathBuf>) -> Self {
        ListPcsx2GamesOptions {
            emu_dir: deps.emu_dir,
            exe: deps.exe,
            roms,
            log: deps.log,
            start_hidden: deps.start_hidden,
            is_running: deps.is_running,
            scan: deps.scan,
            should_stop: deps.should_stop,
            others_running: deps.others_running,
            timeout_ms: deps.timeout_ms,
            sleep: deps.sleep,
            now: deps.now,
            wall_now: deps.wall_now,
            stat: deps.stat,
            stat_timeout_ms: deps.stat_timeout_ms,
        }
    }

    fn read_deps(&self) -> ReadDeps {
        ReadDeps {
            emu_dir: self.emu_dir.clone(),
            exe: self.exe.clone(),
            log: self.log.clone(),
            should_stop: self.should_stop.clone(),
            wall_now: self.wall_now.clone(),
            stat: self.stat.clone(),
            stat_timeout_ms: self.stat_timeout_ms,
            roms: self.roms.clone(),
        }
    }
}

/// What a game list step did: 'listed' (a current record), 'scanned' (now listed), 'pending' (a scan is needed, not
/// run), 'unlisted' (UNLISTED_ATTEMPTS earlier scans did not list it), 'timeout' (scanned, not listed), 'aborted'
/// (the scan was stopped), 'skipped' (a file PCSX2 never lists, no settings yet, PCSX2 running, or an error).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GameListResult {
    #[serde(rename = "listed")]
    Listed,
    #[serde(rename = "scanned")]
    Scanned,
    #[serde(rename = "pending")]
    Pending,
    #[serde(rename = "unlisted")]
    Unlisted,
    #[serde(rename = "timeout")]
    Timeout,
    #[serde(rename = "aborted")]
    Aborted,
    #[serde(rename = "skipped")]
    Skipped,
}

impl GameListResult {
    pub fn as_str(&self) -> &'static str {
        match self {
            GameListResult::Listed => "listed",
            GameListResult::Scanned => "scanned",
            GameListResult::Pending => "pending",
            GameListResult::Unlisted => "unlisted",
            GameListResult::Timeout => "timeout",
            GameListResult::Aborted => "aborted",
            GameListResult::Skipped => "skipped",
        }
    }
}

impl std::str::FromStr for GameListResult {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "listed" => Ok(GameListResult::Listed),
            "scanned" => Ok(GameListResult::Scanned),
            "pending" => Ok(GameListResult::Pending),
            "unlisted" => Ok(GameListResult::Unlisted),
            "timeout" => Ok(GameListResult::Timeout),
            "aborted" => Ok(GameListResult::Aborted),
            "skipped" => Ok(GameListResult::Skipped),
            other => Err(anyhow::anyhow!("unknown game list result: {other}")),
        }
    }
}

static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\\/]+").expect("valid regex"));
static KEY_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([^=;#]+?)\s*=\s*(.*?)\s*$").expect("valid regex"));
static TRUE_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(true|1)$").expect("valid regex"));

/// A path as PCSX2 may have written it, for comparing: one backslash per separator, no trailing one, any case.
fn canon(p: &str) -> String {
    let p = SEPARATORS.replace_all(p, "\\");
    p.strip_suffix('\\').unwrap_or(&p).to_lowercase()
}
fn norm(p: impl AsRef<Path>) -> String {
    canon(&resolve(p).to_string_lossy())
}

/// Every value of a repeated key in a section (PCSX2 reads repeated keys as a list).
fn values(lines: Option<&[String]>, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in lines.unwrap_or(&[]) {
        if let Some(m) = KEY_VALUE.captures(line) {
            if m[1].to_lowercase() == key.to_lowercase() && !m[2].is_empty() {
                out.push(m[2].to_string());
            }
        }
    }
    out
}

/// Whether `folder` is one of `paths`, or inside one of `recursive`.
pub fn folder_covered(folder: impl AsRef<Path>, paths: &[String], recursive: &[String]) -> bool {
    let f = norm(folder);
    if paths.iter().any(|p| norm(p) == f) {
        return true;
    }
    recursive.iter().any(|r| {
        let root = norm(r);
        f == root || f.starts_with(&format!("{root}\\"))
    })
}

/// The modification time (Unix seconds) of the cache's newest record of `rom`, or `None`. The cache (PCSX2 2.8.2
/// GameList.cpp WriteEntryToCache) is u32 signature, u32 version, then per record five strings (u32 length + UTF-8:
/// path, serial, title, title_sort, title_en), u8 type, u8 region, u64 size, u64 modification time, u32 CRC,
/// u8 compatibility. A later record of a path replaces an earlier one, as PCSX2 reads it.
pub fn cached_modified(cache: Option<&[u8]>, rom: impl AsRef<Path>) -> Option<i64> {
    cached_record(cache, rom).map(|r| r.modified)
}

/// What the cache's newest record of a game holds that PlayOut uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedGame {
    /// Modification time of the file when PCSX2 scanned it (Unix seconds).
    pub modified: i64,
    /// The disc's serial ("SLUS-21282"; empty for an ELF).
    pub serial: String,
    /// The boot ELF's CRC.
    pub crc: u32,
}

fn u32_at(cache: &[u8], off: usize) -> Option<u32> {
    let bytes = cache.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn u64_at(cache: &[u8], off: usize) -> Option<u64> {
    let bytes = cache.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

/// Every record of the cache (layout above) by compared path; the newest record of a path wins.
pub fn cached_records(cache: Option<&[u8]>) -> HashMap<String, CachedGame> {
    let mut found = HashMap::new();
    let Some(cache) = cache else { return found };
    if cache.len() < 8 {
        return found;
    }
    let mut off = 8usize;
    // A record cut short (PCSX2 still writing): what was read so far stands.
    while off < cache.len() {
        let mut path = String::new();
        let mut serial = String::new();
        for i in 0..5 {
            let Some(len) = u32_at(cache, off) else {
                return found;
            };
            let len = len as usize;
            off += 4;
            if off + len > cache.len() {
                return found;
            }
            if i == 0 {
                path = String::from_utf8_lossy(&cache[off..off + len]).into_owned();
            }
            if i == 1 {
                serial = String::from_utf8_lossy(&cache[off..off + len]).into_owned();
            }
            off += len;
        }
        off += 2 + 8;
        if off + 8 + 4 + 1 > cache.len() {
            return found;
        }
        let (Some(modified), Some(crc)) = (u64_at(cache, off), u32_at(cache, off + 8)) else {
            return found;
        };
        off += 8 + 4 + 1;
        found.insert(
            canon(&path),
            CachedGame {
                // A time past i64 is no file's: it never equals a stamp.
                modified: i64::try_from(modified).unwrap_or(i64::MAX),
                serial,
                crc,
            },
        );
    }
    found
}

/// The cache's newest record of `rom` (layout above), or `None`.
pub fn cached_record(cache: Option<&[u8]>, rom: impl AsRef<Path>) -> Option<CachedGame> {
    cached_records(cache).remove(&norm(rom))
}

/// The cache file named by PCSX2.ini's `[Folders]` (`Cache`, relative to PCSX2's folder unless absolute).
fn cache_file_of(emu_dir: &Path, folders: Option<&[String]>) -> PathBuf {
    let cache_dir = values(folders, "Cache")
        .into_iter()
        .next()
        .unwrap_or_else(|| "cache".to_string());
    let cache_dir = Path::new(&cache_dir);
    // `join` keeps an absolute second part as it is.
    emu_dir.join(cache_dir).join("gamelist.cache")
}

/// PCSX2's game list cache file (`[Folders] Cache`, relative to PCSX2's folder unless absolute).
pub async fn pcsx2_cache_file(emu_dir: impl AsRef<Path>) -> anyhow::Result<PathBuf> {
    let emu_dir = emu_dir.as_ref();
    let folders = read_ini_section(emu_dir.join("inis").join("PCSX2.ini"), "Folders", None).await?;
    Ok(cache_file_of(emu_dir, folders.as_deref()))
}

/// A file's modification time as PCSX2 caches it (whole seconds, ConvertFileTimeToUnixTime), and its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub modified: i64,
    pub size: u64,
}

async fn stamp_of(file: PathBuf) -> Option<FileStamp> {
    let st = tokio::fs::metadata(&file).await.ok()?;
    let modified = match st.modified().ok()?.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs() as i64,
        // Before 1970: floor, as Math.floor(mtimeMs / 1000) does.
        Err(before) => {
            let d = before.duration();
            -(d.as_secs() as i64) - i64::from(d.subsec_nanos() > 0)
        }
    };
    Some(FileStamp {
        modified,
        size: st.len(),
    })
}

fn default_stat() -> StatFn {
    Arc::new(|file: &Path| Box::pin(stamp_of(file.to_path_buf())))
}

/// What a bounded stat gave.
enum Stamped {
    Slow,
    Got(Option<FileStamp>),
}

/// stamp_of bounded in time: 'slow' when it takes longer than `ms`.
async fn stamp_within(stat: &StatFn, file: &Path, ms: u64) -> Stamped {
    match tokio::time::timeout(Duration::from_millis(ms), stat(file)).await {
        Ok(stamp) => Stamped::Got(stamp),
        Err(_) => Stamped::Slow,
    }
}

/// Whether the cache has a record of `rom` PCSX2 will use in batch mode: same file, same modification time.
pub async fn cache_is_current(cache: Option<&[u8]>, rom: impl AsRef<Path>) -> bool {
    let rom = rom.as_ref();
    let Some(modified) = cached_modified(cache, rom) else {
        return false;
    };
    stamp_of(rom.to_path_buf())
        .await
        .is_some_and(|s| s.modified == modified)
}

async fn read_file_or_none(file: &Path) -> Option<Vec<u8>> {
    tokio::fs::read(file).await.ok()
}

async fn exists(file: &Path) -> bool {
    tokio::fs::metadata(file).await.is_ok()
}

/// `fs.rm(file, { force: true })`: a file that is not there is fine.
async fn remove_file_forced(file: &Path) -> io::Result<()> {
    match tokio::fs::remove_file(file).await {
        Err(err) if !crate::util::fs::is_missing(&err) => Err(err),
        _ => Ok(()),
    }
}

/// JavaScript's truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

// --- images PCSX2 does not list ------------------------------------------------------------------------------------

/// One remembered image, as the JSON object it is in the file (so a field this version does not know is kept):
/// `path` (the compared full path), `modified`, `size`, `attempts` (scans that ran to their end without listing this
/// very file), `at` (the last of them: wall clock, ms) and `exited` (that last attempt ended with PCSX2 quitting by
/// itself: kept UNLISTED_EXIT_TTL_MS, not UNLISTED_TTL_MS).
type UnlistedImage = Map<String, Value>;

fn image_path(e: &UnlistedImage) -> &str {
    e.get("path").and_then(Value::as_str).unwrap_or_default()
}

fn image_number(e: &UnlistedImage, key: &str) -> f64 {
    e.get(key).and_then(Value::as_f64).unwrap_or(f64::NAN)
}

/// `same_stamp(parsed.exe, exe)`: both absent, or the same size and modification time.
fn same_stamp(a: Option<&Value>, b: Option<&FileStamp>) -> bool {
    let (true, Some(b)) = (truthy(a), b) else {
        return !truthy(a) && b.is_none();
    };
    let field = |key: &str| a.and_then(|a| a.get(key)).and_then(Value::as_f64);
    field("modified") == Some(b.modified as f64) && field("size") == Some(b.size as f64)
}

/// The entries still valid: last attempt less than UNLISTED_TTL_MS ago, by the same PCSX2 executable (same size and
/// modification time; a PCSX2 update forgets them all).
async fn read_unlisted(
    emu_dir: &Path,
    exe: Option<&FileStamp>,
    wall_now: i64,
) -> Vec<UnlistedImage> {
    let Ok(bytes) = tokio::fs::read(emu_dir.join(UNLISTED_FILE)).await else {
        return Vec::new();
    };
    let Ok(Value::Object(parsed)) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(Value::Array(images)) = parsed.get("images") else {
        return Vec::new();
    };
    if !same_stamp(parsed.get("exe"), exe) {
        return Vec::new();
    }
    images
        .iter()
        .filter_map(|e| {
            let e = e.as_object()?;
            if !e.get("path")?.is_string() {
                return None;
            }
            for key in ["modified", "size", "attempts"] {
                if !e.get(key)?.is_number() {
                    return None;
                }
            }
            let at = e.get("at")?.as_f64()?;
            let ttl = if truthy(e.get("exited")) {
                UNLISTED_EXIT_TTL_MS
            } else {
                UNLISTED_TTL_MS
            };
            ((wall_now as f64 - at).abs() < ttl as f64).then(|| e.clone())
        })
        .collect()
}

/// The entry of this very file (same path, size and modification time), if any.
fn entry_of<'a>(
    list: &'a [UnlistedImage],
    rom: &str,
    stamp: Option<&FileStamp>,
) -> Option<&'a UnlistedImage> {
    let stamp = stamp?;
    let path = norm(rom);
    list.iter().find(|e| {
        image_path(e) == path
            && image_number(e, "modified") == stamp.modified as f64
            && image_number(e, "size") == stamp.size as f64
    })
}

/// The attempts counted for this very file (0: none).
fn attempts_of(list: &[UnlistedImage], rom: &str, stamp: Option<&FileStamp>) -> f64 {
    entry_of(list, rom, stamp)
        .map(|e| image_number(e, "attempts"))
        .unwrap_or(0.0)
}

/// Whether UNLISTED_ATTEMPTS scans did not list this very file: it is not scanned again.
fn known_unlisted(list: &[UnlistedImage], rom: &str, stamp: Option<&FileStamp>) -> bool {
    attempts_of(list, rom, stamp) >= f64::from(UNLISTED_ATTEMPTS)
}

/// A count as JSON: an integer when it is one (`2`, not `2.0`).
fn json_count(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// After a scan that ran to its end (not stopped): one more attempt for each game it did not list (a changed file
/// starts again at one), and the listed ones forgotten. Keeps the newest UNLISTED_MAX. Returns the games now given
/// up on.
async fn record_attempts<'a>(
    emu_dir: &Path,
    exe: Option<&FileStamp>,
    missing: &[&'a Look],
    listed: &[&'a Look],
    wall_now: i64,
    log: &Logger,
    exited: bool,
) -> Vec<&'a Look> {
    let before = read_unlisted(emu_dir, exe, wall_now).await;
    let mut fresh: Vec<UnlistedImage> = Vec::new();
    let mut given_up: Vec<&Look> = Vec::new();
    for &l in missing {
        let Some(stamp) = &l.stamp else { continue };
        let attempts = attempts_of(&before, &l.rom, Some(stamp)) + 1.0;
        let mut image = Map::new();
        image.insert("path".into(), json!(norm(&l.rom)));
        image.insert("modified".into(), json!(stamp.modified));
        image.insert("size".into(), json!(stamp.size));
        image.insert("attempts".into(), json_count(attempts));
        image.insert("at".into(), json!(wall_now));
        if exited {
            image.insert("exited".into(), json!(true));
        }
        fresh.push(image);
        if attempts >= f64::from(UNLISTED_ATTEMPTS) {
            given_up.push(l);
        }
    }
    let drop: HashSet<String> = missing
        .iter()
        .chain(listed.iter())
        .map(|l| norm(&l.rom))
        .collect();
    let kept: Vec<UnlistedImage> = before
        .iter()
        .filter(|e| !drop.contains(image_path(e)))
        .cloned()
        .collect();
    if fresh.is_empty() && kept.len() == before.len() {
        return given_up;
    }
    let mut images: Vec<UnlistedImage> = kept.into_iter().chain(fresh).collect();
    if images.len() > UNLISTED_MAX {
        images.drain(..images.len() - UNLISTED_MAX);
    }
    let file = json!({ "exe": exe, "images": images });
    if let Err(err) = tokio::fs::write(emu_dir.join(UNLISTED_FILE), file.to_string()).await {
        log.warn(format!(
            "PCSX2: the list of unlisted images could not be saved: {err}"
        ));
    }
    given_up
}

// --- settings of the hidden scan -----------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RestoreRecord {
    /// StartBigPictureMode was on.
    big_picture: bool,
    /// [AutoUpdater] CheckAtStartup before the run (`None`: absent, PCSX2's default true).
    check_at_startup: Option<String>,
}

fn one(key: &str, value: &str) -> indexmap::IndexMap<String, String> {
    indexmap::IndexMap::from([(key.to_string(), value.to_string())])
}

async fn put_back(ini: &Path, record: &RestoreRecord) -> anyhow::Result<()> {
    if record.big_picture {
        set_ini_values(ini, "UI", &one("StartBigPictureMode", "true"), None).await?;
    }
    set_ini_values(
        ini,
        "AutoUpdater",
        &one(
            "CheckAtStartup",
            record.check_at_startup.as_deref().unwrap_or("true"),
        ),
        None,
    )
    .await?;
    Ok(())
}

/// The marker's content as the original read it (`JSON.parse(..) as RestoreRecord`, unchecked): any JSON value's
/// `bigPicture` by truthiness and `checkAtStartup` as text; `null` has neither, which was an error.
fn restore_record_of(parsed: &Value) -> anyhow::Result<RestoreRecord> {
    if parsed.is_null() {
        anyhow::bail!("Cannot read properties of null (reading 'bigPicture')");
    }
    let check_at_startup = match parsed.get("checkAtStartup") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    };
    Ok(RestoreRecord {
        big_picture: truthy(parsed.get("bigPicture")),
        check_at_startup,
    })
}

/// Puts back the settings of a hidden scan PlayOut could not finish (the marker is still there). Call only while no
/// PCSX2 runs: a running one would write its own values over them when it exits.
pub async fn restore_after_scan(emu_dir: impl AsRef<Path>, log: &Logger) -> anyhow::Result<()> {
    let emu_dir = emu_dir.as_ref();
    let marker = emu_dir.join(RESTORE_MARKER);
    let unreadable = RestoreRecord {
        big_picture: true,
        check_at_startup: None,
    };
    let record = match tokio::fs::read(&marker).await {
        Err(err) if crate::util::fs::is_missing(&err) => return Ok(()),
        Err(_) => unreadable,
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(parsed) => restore_record_of(&parsed)?,
            Err(_) => unreadable,
        },
    };
    put_back(&emu_dir.join("inis").join("PCSX2.ini"), &record).await?;
    remove_file_forced(&marker).await?;
    log.info("PCSX2: settings put back after an unfinished game list scan");
    Ok(())
}

/// Whether a hidden scan's settings still wait to be put back (its marker is there).
pub async fn pcsx2_restore_pending(emu_dir: impl AsRef<Path>) -> bool {
    exists(&emu_dir.as_ref().join(RESTORE_MARKER)).await
}

// --- the step --------------------------------------------------------------------------------------------------

/// One game as the read-only checks found it.
#[derive(Debug, Clone)]
struct Look {
    rom: String,
    folder: String,
    stamp: Option<FileStamp>,
    current: bool,
    unlisted: bool,
}

/// What the read-only checks read once: PCSX2.ini, the parsed cache, the unlisted images.
struct State {
    ini: PathBuf,
    game_list: Option<Vec<String>>,
    cache_file: PathBuf,
    records: HashMap<String, CachedGame>,
    unlisted: Vec<UnlistedImage>,
    /// The PCSX2 executable's stamp (the unlisted images are valid for it only).
    exe: Option<FileStamp>,
}

async fn read_state(emu_dir: &Path, exe: &Path, wall_now: i64) -> Option<State> {
    let ini = emu_dir.join("inis").join("PCSX2.ini");
    let bytes = tokio::fs::read(&ini).await.ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let cache_file = cache_file_of(emu_dir, ini_section_of(&text, "Folders").as_deref());
    let exe_stamp = stamp_of(exe.to_path_buf()).await;
    Some(State {
        game_list: ini_section_of(&text, "GameList"),
        records: cached_records(read_file_or_none(&cache_file).await.as_deref()),
        unlisted: read_unlisted(emu_dir, exe_stamp.as_ref(), wall_now).await,
        ini,
        cache_file,
        exe: exe_stamp,
    })
}

/// Whether the cache's record of `l` is of the file as it stands.
fn listed_in(records: &HashMap<String, CachedGame>, l: &Look) -> bool {
    match (&l.stamp, records.get(&norm(&l.rom))) {
        (Some(stamp), Some(record)) => record.modified == stamp.modified,
        _ => false,
    }
}

/// A game PCSX2 can list (scannable, not excluded) as it stands; `None` for one it never lists, and for one whose
/// file did not answer within `stat_ms` (skipped for this pass).
async fn look(
    state: &State,
    file: &Path,
    stat: &StatFn,
    stat_ms: u64,
    log: &Logger,
) -> Option<Look> {
    let rom_path = resolve(file);
    let rom = rom_path.to_string_lossy().into_owned();
    if !pcsx2_scannable(&rom) {
        return None;
    }
    // PCSX2 skips files under an excluded path (a plain, case-sensitive prefix, GameList.cpp IsPathExcluded).
    if values(state.game_list.as_deref(), "ExcludedPaths")
        .iter()
        .any(|e| rom.starts_with(e.as_str()))
    {
        return None;
    }
    let stamp = match stamp_within(stat, &rom_path, stat_ms).await {
        Stamped::Slow => {
            log.info(format!(
                "PCSX2: {rom} did not answer within {stat_ms} ms; skipped for now"
            ));
            return None;
        }
        Stamped::Got(stamp) => stamp,
    };
    let mut l = Look {
        folder: rom_path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| rom.clone()),
        rom,
        stamp,
        current: false,
        unlisted: false,
    };
    l.current = listed_in(&state.records, &l);
    l.unlisted = !l.current && known_unlisted(&state.unlisted, &l.rom, l.stamp.as_ref());
    Some(l)
}

/// The games' folders no Paths or RecursivePaths entry covers yet (each once).
fn missing_folders(state: &State, looks: &[Look]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let list = state.game_list.as_deref();
    for l in looks {
        if out.iter().any(|f| norm(f) == norm(&l.folder)) {
            continue;
        }
        if !folder_covered(
            &l.folder,
            &values(list, "Paths"),
            &values(list, "RecursivePaths"),
        ) {
            out.push(l.folder.clone());
        }
    }
    out
}

/// What the read-only phase needs
/// (`Pick<Pcsx2GameListDeps, 'emuDir' | 'exe' | 'log' | 'shouldStop' | 'wallNow' | 'stat' | 'statTimeoutMs'> & { roms }`).
#[derive(Clone)]
pub struct ReadDeps {
    pub emu_dir: PathBuf,
    pub exe: PathBuf,
    pub log: Logger,
    pub should_stop: Option<ShouldStop>,
    pub wall_now: Option<WallNowFn>,
    pub stat: Option<StatFn>,
    pub stat_timeout_ms: Option<u64>,
    pub roms: Vec<PathBuf>,
}

fn system_wall_now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn wall_now_of(wall_now: &Option<WallNowFn>) -> i64 {
    match wall_now {
        Some(f) => f(),
        None => system_wall_now(),
    }
}

fn asked_to_stop(should_stop: &Option<ShouldStop>) -> bool {
    should_stop.as_ref().is_some_and(|f| f())
}

/// What the read-only phase found.
enum ReadLooks {
    /// No settings yet.
    None,
    Aborted,
    Read(State, Vec<Look>),
}

/// The read-only phase: the state and each game's look; 'aborted' when should_stop said so between two games.
async fn read_looks(deps: &ReadDeps) -> ReadLooks {
    let Some(state) = read_state(&deps.emu_dir, &deps.exe, wall_now_of(&deps.wall_now)).await
    else {
        return ReadLooks::None;
    };
    let stat = deps.stat.clone().unwrap_or_else(default_stat);
    let mut looks = Vec::new();
    for rom in &deps.roms {
        if asked_to_stop(&deps.should_stop) {
            return ReadLooks::Aborted;
        }
        if let Some(l) = look(
            &state,
            rom,
            &stat,
            deps.stat_timeout_ms.unwrap_or(STAT_TIMEOUT_MS),
            &deps.log,
        )
        .await
        {
            looks.push(l);
        }
    }
    ReadLooks::Read(state, looks)
}

/// What [`pcsx2_games_needing_work`] found (`string[] | 'aborted'`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GamesNeedingWork {
    /// should_stop said so between two games.
    Aborted,
    /// The games that need a write or a scan.
    Roms(Vec<PathBuf>),
}

/// The read-only part of list_pcsx2_games for the background pre-warm, run outside the step chain (a launch never
/// waits for it): of `roms`, the ones that need a write (their folder is not in the game list) or a scan. 'aborted'
/// when should_stop said so between two games. Never fails (an error: none).
///
/// PORT-NOTE: the original caught an exception here and logged "PCSX2: game list check failed"; every step of the
/// read-only phase already turns a failure into "nothing" in this port, so there is nothing left to catch.
pub async fn pcsx2_games_needing_work(deps: ReadDeps) -> GamesNeedingWork {
    let (state, looks) = match read_looks(&deps).await {
        ReadLooks::Aborted => return GamesNeedingWork::Aborted,
        ReadLooks::None => return GamesNeedingWork::Roms(Vec::new()),
        ReadLooks::Read(state, looks) => (state, looks),
    };
    let folders: HashSet<String> = missing_folders(&state, &looks).iter().map(norm).collect();
    GamesNeedingWork::Roms(
        looks
            .iter()
            .filter(|l| {
                (!l.current && !l.unlisted && l.stamp.is_some())
                    || folders.contains(&norm(&l.folder))
            })
            .map(|l| PathBuf::from(&l.rom))
            .collect(),
    )
}

/// Makes sure PCSX2 lists the game (see above): read-only while it does; adds its folder when needed; with `scan`
/// (the default) runs the hidden scan when the record is missing or stale. Never fails; returns what it did.
pub async fn ensure_pcsx2_game_listed(deps: Pcsx2GameListDeps) -> GameListResult {
    let rom = deps.rom.clone();
    list_pcsx2_games(ListPcsx2GamesOptions::from_deps(deps, vec![rom])).await
}

/// Why the scan stopped early: asked (a launch, setup, quitting), another PCSX2, or the PC slept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Asked,
    Other,
    Suspend,
}

impl Stop {
    fn reason(self) -> &'static str {
        match self {
            Stop::Asked => "",
            Stop::Other => " (another PCSX2 started)",
            Stop::Suspend => " (the PC slept or stalled)",
        }
    }
}

// The hidden process, as this step uses it (kept in one place).

type Hidden = Box<dyn HiddenProcess>;

/// Resolves when the process exited.
fn exited_of(proc: &Hidden) -> BoxFuture<'_, Option<i32>> {
    Box::pin(proc.exited())
}

/// `(started.close ?? started.stop).call(started)`: asks it to close (it saves and exits), or kills it when it has
/// no such way.
async fn close_or_stop(proc: &Hidden) {
    proc.close().await;
}

/// The milliseconds since the program first asked (`performance.now()`).
fn monotonic_now() -> f64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64() * 1000.0
}

fn names(looks: &[&Look]) -> String {
    looks
        .iter()
        .map(|l| l.rom.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The step for several games at once (the pre-warm passes one batch: one hidden scan lists them all). For several
/// games the result is 'listed' when every one is, else 'pending' / 'unlisted' / the scan's.
pub async fn list_pcsx2_games(deps: ListPcsx2GamesOptions) -> GameListResult {
    let mut proc: Option<Hidden> = None;
    match list_step(&deps, &mut proc).await {
        Ok(result) => result,
        Err(err) => {
            deps.log
                .warn(format!("PCSX2: game list step failed: {err}"));
            // Never left running hidden.
            if let Some(proc) = proc.take() {
                proc.stop().await;
            }
            if !(deps.is_running)().await {
                // On failure: put back before the next launch or at the next start.
                let _ = restore_after_scan(&deps.emu_dir, &deps.log).await;
            }
            GameListResult::Skipped
        }
    }
}

async fn list_step(
    deps: &ListPcsx2GamesOptions,
    proc: &mut Option<Hidden>,
) -> anyhow::Result<GameListResult> {
    let emu_dir = deps.emu_dir.as_path();
    let log = &deps.log;
    let sleep = |ms: u64| -> BoxFuture<'static, ()> {
        match &deps.sleep {
            Some(sleep) => sleep(ms),
            None => Box::pin(tokio::time::sleep(Duration::from_millis(ms))),
        }
    };
    let now = || -> f64 {
        match &deps.now {
            Some(now) => now(),
            None => monotonic_now(),
        }
    };
    let marker = emu_dir.join(RESTORE_MARKER);

    // An unfinished scan's settings go back first (only while PCSX2 is closed: it writes them when it exits).
    if exists(&marker).await {
        if (deps.is_running)().await {
            return Ok(GameListResult::Skipped);
        }
        restore_after_scan(emu_dir, log).await?;
    }
    // No settings yet: nothing to do.
    let (state, looks) = match read_looks(&deps.read_deps()).await {
        ReadLooks::Aborted => return Ok(GameListResult::Aborted),
        ReadLooks::None => return Ok(GameListResult::Skipped),
        ReadLooks::Read(state, looks) => (state, looks),
    };
    // Only files PCSX2 never lists (an .m3u, a .dump), excluded ones, or ones that did not answer.
    if looks.is_empty() {
        return Ok(GameListResult::Skipped);
    }
    let folders = missing_folders(&state, &looks);
    let to_scan: Vec<&Look> = looks
        .iter()
        .filter(|l| !l.current && !l.unlisted && l.stamp.is_some())
        .collect();
    let scan = deps.scan != Some(false) && !to_scan.is_empty();
    let summary = || -> GameListResult {
        if looks.iter().all(|l| l.current) {
            GameListResult::Listed
        } else if !to_scan.is_empty() {
            GameListResult::Pending
        } else {
            GameListResult::Unlisted
        }
    };
    // The steady state: nothing to write, so no process list either.
    if folders.is_empty() && !scan {
        return Ok(summary());
    }

    if (deps.is_running)().await {
        return Ok(GameListResult::Skipped);
    }
    if !folders.is_empty() {
        let mut list = state.game_list.clone().unwrap_or_default();
        for folder in &folders {
            list = add_bindings(&list, &[("Paths".to_string(), folder.clone())]);
        }
        replace_ini_section(&state.ini, "GameList", &list, None).await?;
        log.info(format!(
            "PCSX2: added {} to the game list folders",
            folders.join(", ")
        ));
    }
    if !scan {
        return Ok(summary());
    }
    if asked_to_stop(&deps.should_stop) {
        return Ok(GameListResult::Aborted);
    }

    // Hidden scan, with Big Picture (its own window) and the update check (its dialog) off for this run.
    let ini = state.ini.as_path();
    let ui = read_ini_section(ini, "UI", None).await?;
    let updater = read_ini_section(ini, "AutoUpdater", None).await?;
    let record = RestoreRecord {
        big_picture: TRUE_VALUE.is_match(
            values(ui.as_deref(), "StartBigPictureMode")
                .first()
                .map(String::as_str)
                .unwrap_or(""),
        ),
        check_at_startup: values(updater.as_deref(), "CheckAtStartup")
            .into_iter()
            .next(),
    };
    tokio::fs::write(&marker, serde_json::to_string(&record)?).await?;
    if record.big_picture {
        set_ini_values(ini, "UI", &one("StartBigPictureMode", "false"), None).await?;
    }
    set_ini_values(ini, "AutoUpdater", &one("CheckAtStartup", "false"), None).await?;

    let listed_of = |records: &HashMap<String, CachedGame>| {
        to_scan
            .iter()
            .copied()
            .filter(|l| listed_in(records, l))
            .collect::<Vec<&Look>>()
    };
    let deadline = now() + deps.timeout_ms.unwrap_or(SCAN_TIMEOUT_MS) as f64;
    *proc = Some((deps.start_hidden)(
        &deps.exe,
        &[],
        StartHiddenOptions {
            cwd: emu_dir.to_path_buf(),
        },
    ));
    let mut stop: Option<Stop> = None;
    let mut ended = false;
    let mut ended_at = 0.0;
    let scan_from;
    {
        let Some(started) = proc.as_ref() else {
            anyhow::bail!("the hidden PCSX2 was not started");
        };
        let mut exited = exited_of(started);
        // `started.exited.then(..)`: seen at the next point the step waits at, as a promise's callback would be.
        macro_rules! see_exit {
            () => {
                if !ended && matches!(futures::poll!(exited.as_mut()), Poll::Ready(_)) {
                    ended = true;
                    ended_at = now();
                }
            };
        }
        let mut others_checked_at = now();
        // The closing below gets up to 10 s of its own; the scan uses what is left of the budget (at least 2 s).
        scan_from = now();
        let scan_until = (deadline - 10_000.0).max(scan_from + 2_000.0);
        // Runs to the time limit unless every game got listed (or PCSX2 exited by itself). Whether PCSX2 went through
        // every file cannot be told from outside, so the attempt counter (record_attempts) decides what is not
        // scanned again.
        while !ended && now() < scan_until {
            if asked_to_stop(&deps.should_stop) {
                stop = Some(Stop::Asked);
                break;
            }
            let before = now();
            // Waits for the exit too, so `ended_at` is when PCSX2 quit, not when the poll's sleep was over.
            let rest_of_sleep = match futures::future::select(sleep(POLL_MS), exited.as_mut()).await
            {
                Either::Left(_) => None,
                Either::Right((_, rest)) => Some(rest),
            };
            if let Some(rest) = rest_of_sleep {
                ended = true;
                ended_at = now();
                rest.await;
            } else {
                see_exit!();
            }
            // A sleep far longer than asked: the PC was suspended (or everything stalled). The run counts nothing.
            if now() - before > SUSPEND_GAP_MS as f64 {
                stop = Some(Stop::Suspend);
                break;
            }
            let cache = read_file_or_none(&state.cache_file).await;
            see_exit!();
            if listed_of(&cached_records(cache.as_deref())).len() == to_scan.len() {
                break;
            }
            if let Some(others_running) = &deps.others_running {
                if now() - others_checked_at >= OTHERS_CHECK_MS as f64 {
                    others_checked_at = now();
                    let others = others_running(started.pid()).await;
                    see_exit!();
                    if others {
                        stop = Some(Stop::Other);
                        break;
                    }
                }
            }
        }
        drop(exited);
        // Whether PCSX2 quit by itself was read (`ended`) before the close, which ends it too.
        close_or_stop(started).await;
    }
    let quit_by_itself = ended;
    *proc = None;
    // Another PCSX2 (one the user started) writes its own PCSX2.ini when it exits: the settings go back once it is
    // closed (the marker stays; restore_after_scan runs at the next pass, launch or start while no PCSX2 runs, or at
    // the service's follow-up check). Nothing is counted.
    if (deps.is_running)().await {
        log.info(
            "PCSX2: another PCSX2 runs; the game list scan settings are put back once it is closed",
        );
        return Ok(GameListResult::Aborted);
    }
    put_back(ini, &record).await?;
    remove_file_forced(&marker).await?;
    let records = cached_records(read_file_or_none(&state.cache_file).await.as_deref());
    let listed = listed_of(&records);
    let missing: Vec<&Look> = to_scan
        .iter()
        .copied()
        .filter(|l| !listed_in(&records, l))
        .collect();
    // A stopped run proves nothing about the games it did not reach: nothing is counted.
    if let Some(stop) = stop {
        if !missing.is_empty() {
            log.info(format!(
                "PCSX2: game list scan stopped before it listed {}{}",
                names(&missing),
                stop.reason()
            ));
            return Ok(GameListResult::Aborted);
        }
    }
    // Still listing games of this batch when time ran out (or PCSX2 quit): the rest may simply not be reached yet (a
    // large or slow library). Only a run that listed none of the batch counts an attempt for its games. A PCSX2 that
    // quit by itself and listed nothing (it crashed on an image, or could not run: blocked by Windows security, a
    // missing runtime) counts too, so it is not started again after every session, but those games are tried again
    // after a day (UNLISTED_EXIT_TTL_MS), not 14: the cause may be fixed without PCSX2 changing.
    let counted: &[&Look] = if listed.is_empty() { &missing } else { &[] };
    if quit_by_itself && !missing.is_empty() && listed.is_empty() {
        log.warn(format!(
            "PCSX2: the hidden game list scan quit by itself after {} s without listing {}",
            ((ended_at - scan_from) / 1000.0 + 0.5).floor(),
            names(&missing)
        ));
    }
    let wall_now = wall_now_of(&deps.wall_now);
    let given_up = record_attempts(
        emu_dir,
        state.exe.as_ref(),
        counted,
        &listed,
        wall_now,
        log,
        quit_by_itself,
    )
    .await;
    if missing.is_empty() {
        log.info(format!(
            "PCSX2: scanned its game list for {}",
            names(&to_scan)
        ));
        return Ok(GameListResult::Scanned);
    }
    log.info(format!(
        "PCSX2: the game list scan did not list {}{}",
        names(&missing),
        if given_up.is_empty() {
            String::new()
        } else {
            format!(
                "; not scanned again until the file or PCSX2 changes: {}",
                names(&given_up)
            )
        }
    ));
    Ok(GameListResult::Timeout)
}
