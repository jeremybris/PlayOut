//! Installing, updating and removing a recompilation (port of `src/main/recomp/install.ts`): the release's Windows
//! file is downloaded (checked against decomp-buddy's scanned checksum or GitHub's digest when either is published),
//! unpacked into a staging folder and moved into <root>/<name (id)>. An update lays the new release over the old
//! one: the release's own files are replaced, files the player made (saves, settings, their game files) are never
//! touched, and files the old release shipped but the new one does not are removed unless the player changed them.
//! Player files are zipped into <root>/.playout/backups/<id>/ before an update or an uninstall. Installer downloads
//! (setup.exe / .msi) are never run silently: they are saved into the install folder for the player to run.
//!
//! Recompilation folders hold whatever a release ships, Electron launchers with an app.asar among it: every file
//! call here goes through `util::real_fs` (in the TypeScript, Electron's unpatched fs; here the plain file system).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf, MAIN_SEPARATOR};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use anyhow::anyhow;
use chrono::{DateTime, Datelike, Local, SecondsFormat, Timelike, Utc};
use futures::future::BoxFuture;
use parking_lot::Mutex;
use playout_shared::recomp::{
    is_unscanned_recomp, InstalledRecomp, InstalledRecompVerified, RecompEntry, RecompExeChosen,
    RecompHost, RecompProgress, RecompProgressPhase,
};
use playout_shared::translate_vars;
use regex::Regex;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::assets::{is_side_piece, pick_windows_asset, AssetHint};
use super::releases::{date_parse, sha256_from_digest, GhRelease};
use super::saves::in_save_folder;
use super::state::{default_cloud_state, recomp_backups_dir};
use crate::convert::god::locale_compare;
use crate::emulator_setup::archive::{
    detect_archive, extract_archive, flatten_single_root, ArchiveKind, ExtractArchiveDeps,
    SevenZipFn,
};
use crate::emulator_setup::download::{download_file, safe_file_name, HttpDeps};
use crate::emulator_setup::types::{Logger, ResolvedDownload, Runner, RunnerOptions};
use crate::i18n::t_main;
use crate::util::fs::{error_code, list_dir, rename_retry, RenameRetryOptions, StatsExt};
use crate::util::hash::crc32_update;
use crate::util::paths::{is_inside, lexical_normalize, normalize_path, resolve};
use crate::util::real_fs::{self, promises as fs, RmOptions};
use crate::util::text::{is_js_whitespace, js_trim};

/// `(p: RecompProgress) => void`.
pub type OnRecompProgress = Arc<dyn Fn(RecompProgress) + Send + Sync>;
/// `() => Date`.
pub type NowFn = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;
/// `(dir) => Promise<number | null>`: free bytes on the volume holding `dir`; None = unknown.
pub type FreeSpaceFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<u64>> + Send + Sync>;

#[derive(Clone)]
pub struct InstallDeps {
    /// The Recompilations folder (installs live in <root>/<safe_recomp_folder>).
    pub root: PathBuf,
    /// Downloads go to <cache_dir>/downloads/<id>/ and are removed once installed.
    pub cache_dir: PathBuf,
    pub http: HttpDeps,
    /// The path of 7zr.exe (downloaded on first use: ensure_seven_zip).
    pub seven_zip: SevenZipFn,
    pub run: Runner,
    pub log: Logger,
    pub on_progress: OnRecompProgress,
    pub now: Option<NowFn>,
    /// Free bytes on the volume holding `dir` (tests); default [`default_free_space`]. None = unknown (not checked).
    pub free_space: Option<FreeSpaceFn>,
    /// How long removing a folder (a staging leftover, the install folder) may take before it fails; default 2 min.
    pub cleanup_timeout_ms: Option<u64>,
}

/// What [`uninstall_recomp`] needs (the TS `Pick<InstallDeps, 'root' | 'cacheDir' | 'log' | 'now' |
/// 'cleanupTimeoutMs'>`). An `&InstallDeps` converts into it.
#[derive(Clone)]
pub struct UninstallDeps {
    pub root: PathBuf,
    pub cache_dir: PathBuf,
    pub log: Logger,
    pub now: Option<NowFn>,
    pub cleanup_timeout_ms: Option<u64>,
}

impl From<&InstallDeps> for UninstallDeps {
    fn from(deps: &InstallDeps) -> Self {
        UninstallDeps {
            root: deps.root.clone(),
            cache_dir: deps.cache_dir.clone(),
            log: deps.log.clone(),
            now: deps.now.clone(),
            cleanup_timeout_ms: deps.cleanup_timeout_ms,
        }
    }
}

impl From<&UninstallDeps> for UninstallDeps {
    fn from(deps: &UninstallDeps) -> Self {
        deps.clone()
    }
}

pub fn unverified_warning() -> String {
    t_main("mainRecomp.install.unverified", None)
}

/// Added by someone in PlayOut (this PC, or PlayOut's list): no catalog virus-scanned it, only GitHub's checksum.
pub fn unscanned_warning() -> String {
    t_main("mainRecomp.install.unscannedAdd", None)
}

/// A player file larger than this is not backed up (game data, not a save).
const BACKUP_FILE_MAX: u64 = 16 * 1024 * 1024;
const BACKUP_TOTAL_MAX: u64 = 512 * 1024 * 1024;
const BACKUP_MAX_FILES: usize = 8000;
const BACKUP_KEEP: usize = 5;
/// Big game data the player put in the folder (disc images, ROMs, archives): never worth a backup.
const DATA_EXTENSIONS: &[&str] = &[
    ".iso", ".bin", ".cue", ".img", ".chd", ".cso", ".rvz", ".wbfs", ".gcm", ".gcz", ".xex",
    ".xiso", ".zar", ".z64", ".n64", ".v64", ".nds", ".3ds", ".cia", ".xci", ".nsp", ".pkg",
    ".gdi", ".cdi", ".zip", ".7z", ".rar", ".exe", ".dll",
];
/// Folders of caches, logs and copied game data, skipped by the backup.
const DATA_DIRS: &[&str] = &[
    "cache",
    "caches",
    "logs",
    "log",
    "shadercache",
    "shader_cache",
    "shaders_cache",
    "crashdumps",
    "ps3_game",
    "usrdir",
];

/// JS `.` (no `s` flag): anything but a line terminator.
macro_rules! js_dot {
    () => {
        r"[^\n\r\x{2028}\x{2029}]"
    };
}

fn re(pattern: &str) -> Regex {
    // Only ever called with the constant patterns of this file.
    Regex::new(pattern).expect("constant pattern")
}

/// Runtime installers shipped next to a game (Visual C++, DirectX, .NET, OpenAL, PhysX).
static RUNTIME_INSTALLER: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        "^(vc_?redist",
        js_dot!(),
        "*|vcredist",
        js_dot!(),
        "*|dxsetup|dxwebsetup|",
        js_dot!(),
        "*runtime",
        js_dot!(),
        "*|dotnet",
        js_dot!(),
        "*|ndp[0-9]",
        js_dot!(),
        "*|oalinst|physx",
        js_dot!(),
        r"*)\.exe$"
    ))
});
/// Asset extractors and other tools that come with a port (Ship of Harkinian's ZAPD, Doom 64 EX's wadgen).
static HELPER_TOOL: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        "^(zapd|wadgen|",
        js_dot!(),
        "*extract",
        js_dot!(),
        "*|",
        js_dot!(),
        "*tool",
        js_dot!(),
        r"*|notification_helper|elevate)\.exe$"
    ))
});
static UNINSTALLER: LazyLock<Regex> =
    LazyLock::new(|| re(concat!("^(unins[0-9]*|uninstall", js_dot!(), r"*)\.exe$")));
static ARCHIVE_TOOL: LazyLock<Regex> = LazyLock::new(|| re(r"^7z[ar]?\.exe$"));
/// Folders whose programs are tools or runtime installers, not the game.
const HELPER_FOLDERS: &[&str] = &[
    "tools",
    "tool",
    "extractor",
    "extractors",
    "utils",
    "utilities",
    "redist",
    "redists",
    "redistributables",
    "_commonredist",
    "prereqs",
    "prerequisites",
];
/// 7-Zip SFX stubs are well under this: the archive's signature is searched for in the first bytes.
const SFX_SCAN_BYTES: u64 = 4 * 1024 * 1024;
const SEVEN_ZIP_SIGNATURE: [u8; 6] = [0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c];
const EXTRACT_TIMEOUT_MS: u64 = 30 * 60_000;
const PROGRESS_INTERVAL_MS: u128 = 250;
const CLEANUP_TIMEOUT_MS: u64 = 2 * 60_000;
const FAILED_CLEANUP_WAIT_MS: u64 = 10_000;

/// Node's `rm(path, { force: true })`: a file, missing is fine.
const RM_FORCE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

fn message(err: &anyhow::Error) -> String {
    err.to_string()
}

/// A path as the text it is stored, shown and compared as.
fn shown(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// JS `text.length`: UTF-16 code units.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The order of JS's default `Array.prototype.sort` (by UTF-16 code units).
fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Node's `path.isAbsolute`: on Windows a path starting with a separator counts too ("\\Games\\x.exe"), a drive
/// alone does not ("C:x.exe").
pub(crate) fn is_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if cfg!(windows) {
        match bytes.first() {
            Some(b'/' | b'\\') => true,
            Some(first) => {
                first.is_ascii_alphabetic()
                    && bytes.get(1) == Some(&b':')
                    && matches!(bytes.get(2), Some(b'/' | b'\\'))
            }
            None => false,
        }
    } else {
        bytes.first() == Some(&b'/')
    }
}

/// A recompilation id as a file name: "github:Zelda64Recomp/Zelda64Recomp" -> "zelda64recomp-zelda64recomp".
pub fn safe_recomp_id(id: &str) -> String {
    let lower = id.to_lowercase();
    let lower = lower.strip_prefix("github:").unwrap_or(&lower);
    // /[^a-z0-9._-]+/g -> '-', then /-{2,}/g -> '-'.
    let mut clean = String::with_capacity(lower.len());
    for c in lower.chars() {
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') {
            c
        } else {
            '-'
        };
        if c == '-' && clean.ends_with('-') {
            continue;
        }
        clean.push(c);
    }
    let clean = clean.trim_matches(['-', '.']);
    if clean.len() <= 80 {
        return if clean.is_empty() {
            "recomp".to_string()
        } else {
            clean.to_string()
        };
    }
    let hash = hex::encode(Sha1::digest(id.as_bytes()));
    format!("{}-{}", &clean[..70], &hash[..8])
}

/// What [`safe_recomp_folder`] reads of an entry (the TS `Pick<RecompEntry, 'id' | 'name'>`). A `&RecompEntry`
/// converts into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecompFolderRef<'a> {
    pub id: &'a str,
    pub name: &'a str,
}

impl<'a> From<&'a RecompEntry> for RecompFolderRef<'a> {
    fn from(entry: &'a RecompEntry) -> Self {
        RecompFolderRef {
            id: &entry.id,
            name: &entry.name,
        }
    }
}

/// The install folder's name: "Zelda 64 Recompiled (zelda64recomp-zelda64recomp)", filesystem-safe and unique per
/// id.
pub fn safe_recomp_folder<'a>(entry: impl Into<RecompFolderRef<'a>>) -> String {
    let entry = entry.into();
    let mut spaced = String::with_capacity(entry.name.len());
    let mut in_space = false;
    for c in entry.name.chars() {
        let c = if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            ' '
        } else {
            c
        };
        if (c as u32) < 32 {
            continue;
        }
        // /\s+/g -> ' '
        if is_js_whitespace(c) {
            if !in_space {
                spaced.push(' ');
            }
            in_space = true;
        } else {
            spaced.push(c);
            in_space = false;
        }
    }
    // `.slice(0, 60)` counts UTF-16 code units.
    // PORT-NOTE: a character the cut would split in two (a surrogate pair) is left out whole; JS kept its first half.
    let mut name = String::new();
    let mut units = 0usize;
    for c in js_trim(&spaced).chars() {
        units += c.len_utf16();
        if units > 60 {
            break;
        }
        name.push(c);
    }
    let name = name.trim_end_matches(|c: char| c == '.' || is_js_whitespace(c));
    let id = safe_recomp_id(entry.id);
    if name.is_empty() {
        id
    } else {
        format!("{name} ({id})")
    }
}

/// A file under a folder: its path relative to the folder (native separators) and its comparison key.
#[derive(Debug, Clone, PartialEq)]
pub struct FileInfo {
    pub rel: String,
    /// Lowercase, '/' separators (InstalledRecomp.release_files).
    pub key: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ms: f64,
}

pub fn key_of(rel: &str) -> String {
    // rel.split(/[\\/]+/).join('/').toLowerCase()
    let mut out = String::with_capacity(rel.len());
    let mut in_separator = false;
    for c in rel.chars() {
        if c == '\\' || c == '/' {
            if !in_separator {
                out.push('/');
            }
            in_separator = true;
        } else {
            out.push(c);
            in_separator = false;
        }
    }
    out.to_lowercase()
}

/// `(name, depth) => boolean`: whether a folder (its name and depth below the listed folder) is entered.
pub type EnterFn = Arc<dyn Fn(&str, usize) -> bool + Send + Sync>;

/// The options of [`list_files`].
#[derive(Clone, Default)]
pub struct ListFilesOptions {
    /// Caps the depth (0 = the folder's own files). Default 64.
    pub max_depth: Option<usize>,
    /// May skip a folder.
    pub enter: Option<EnterFn>,
}

/// Every file under `dir` (links and junctions are neither listed nor entered). `enter` may skip a folder (its name
/// and depth below `dir`); `max_depth` caps the depth (0 = `dir`'s own files).
pub async fn list_files(dir: impl AsRef<Path>, opts: ListFilesOptions) -> Vec<FileInfo> {
    // (Node's `join` normalizes: every listed path is.)
    let dir = lexical_normalize(dir.as_ref());
    let max_depth = opts.max_depth.unwrap_or(64);
    let mut out: Vec<FileInfo> = Vec::new();
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::from([(dir.clone(), 0)]);
    while let Some((path, depth)) = queue.pop_front() {
        for e in list_dir(&path).await {
            let full = path.join(&e.name);
            if e.is_symbolic_link() {
                continue;
            }
            if e.is_directory() {
                if depth < max_depth
                    && opts
                        .enter
                        .as_ref()
                        .is_none_or(|enter| enter(&e.name, depth))
                {
                    queue.push_back((full, depth + 1));
                }
                continue;
            }
            if !e.is_file() {
                continue;
            }
            let Ok(st) = fs::symlink_metadata(&full).await else {
                continue;
            };
            let rel = shown(full.strip_prefix(&dir).unwrap_or(&full));
            out.push(FileInfo {
                key: key_of(&rel),
                rel,
                path: full,
                size: st.len(),
                mtime_ms: st.mtime_ms(),
            });
        }
    }
    out
}

/// Bytes of every file under `dir` (links are not followed); 0 for a missing folder.
pub async fn dir_size(dir: impl AsRef<Path>) -> u64 {
    list_files(dir, ListFilesOptions::default())
        .await
        .iter()
        .map(|f| f.size)
        .sum()
}

/// Removes links and junctions an archive placed (they could point anywhere on the disk).
pub async fn drop_links(dir: impl AsRef<Path>, log: &Logger) {
    let mut queue: VecDeque<PathBuf> = VecDeque::from([dir.as_ref().to_path_buf()]);
    while let Some(path) = queue.pop_front() {
        for e in list_dir(&path).await {
            let full = path.join(&e.name);
            if e.is_symbolic_link() {
                log.warn(format!(
                    "{}: the download contained a link; removed",
                    shown(&full)
                ));
                if fs::remove_file(&full).await.is_err() {
                    let _ = fs::remove_dir(&full).await;
                }
            } else if e.is_directory() {
                queue.push_back(full);
            }
        }
    }
}

/// The real path of `key` (lowercase, '/') under `dir`, matching names case-insensitively; None when missing or
/// behind a link.
async fn resolve_key(dir: &Path, key: &str) -> Option<PathBuf> {
    let mut current = dir.to_path_buf();
    let parts: Vec<&str> = key.split('/').filter(|p| !p.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        let mut entries = fs::read_dir(&current).await.ok()?;
        let mut name: Option<String> = None;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let n = entry.file_name().to_string_lossy().into_owned();
            if n.to_lowercase() == *part {
                name = Some(n);
                break;
            }
        }
        current = current.join(name?);
        let st = fs::symlink_metadata(&current).await.ok()?;
        if st.is_symbolic_link() {
            return None;
        }
        if i < parts.len() - 1 && !st.is_directory() {
            return None;
        }
    }
    Some(current)
}

fn remove_stuck(path: &Path) -> impl Fn() -> anyhow::Error + Send + Sync + 'static {
    let folder = shown(path);
    move || {
        anyhow!(t_main(
            "mainRecomp.install.removeStuck",
            Some(&translate_vars! { "folder" => folder.clone() }),
        ))
    }
}

/// The removal [`remove_tree`] performs, replaced by a test (the seam the TypeScript test had by spying on
/// `realFs.rm`). Per thread: every test runs on its own thread, with its own current-thread runtime.
#[cfg(test)]
pub(super) type RemoveForTests =
    Arc<dyn Fn(PathBuf) -> BoxFuture<'static, std::io::Result<()>> + Send + Sync>;

#[cfg(test)]
thread_local! {
    pub(super) static REMOVE_FOR_TESTS: std::cell::RefCell<Option<RemoveForTests>> =
        const { std::cell::RefCell::new(None) };
}

/// Removes a folder (missing is fine). One that is still not gone after `timeout_ms` (default 2 min; a file in it
/// held open: the removal then retries for as long as it stays open) fails, naming the folder, instead of holding
/// the install or uninstall up. That removal goes on, and a later one of the same folder waits for it
/// (`util::real_fs::remove_tree`).
pub async fn remove_tree(path: impl AsRef<Path>, timeout_ms: Option<u64>) -> anyhow::Result<()> {
    let path = path.as_ref();
    let timeout_ms = timeout_ms.unwrap_or(CLEANUP_TIMEOUT_MS);
    #[cfg(test)]
    {
        let fake = REMOVE_FOR_TESTS.with(|cell| cell.borrow().clone());
        if let Some(fake) = fake {
            return real_fs::remove_tree_with(path, timeout_ms, remove_stuck(path), move |p| {
                fake(p)
            })
            .await;
        }
    }
    real_fs::remove_tree(path, timeout_ms, remove_stuck(path)).await
}

/// Moves a file, copying when the two paths are on different volumes.
pub async fn move_file(from: impl AsRef<Path>, to: impl AsRef<Path>) -> anyhow::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    match rename_retry(from, to, RenameRetryOptions::default()).await {
        Ok(()) => Ok(()),
        Err(err) => {
            if error_code(&err) != "EXDEV" {
                return Err(err.into());
            }
            fs::copy(from, to).await?;
            fs::rm(from, RM_FORCE).await?;
            Ok(())
        }
    }
}

pub async fn sha256_of(file: impl AsRef<Path>) -> anyhow::Result<String> {
    let mut stream = real_fs::create_read_stream(file.as_ref()).await?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

/// `fs.statfs(dir)`'s `bavail * bsize`.
#[cfg(windows)]
fn available_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available_to_caller: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available: u64 = 0;
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call, `available` is a valid u64 to write
    // to, and the two other out-parameters may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

#[cfg(unix)]
fn available_bytes(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is a NUL-terminated string that outlives the call, and `st` is a zeroed statvfs the call fills.
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut st) != 0 {
            return None;
        }
        st
    };
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

#[cfg(not(any(windows, unix)))]
fn available_bytes(_dir: &Path) -> Option<u64> {
    None
}

/// Free bytes on the volume holding `dir`; None when it cannot be asked.
pub async fn default_free_space(dir: impl AsRef<Path>) -> Option<u64> {
    let dir = dir.as_ref().to_path_buf();
    crate::main_process::spawn_blocking(move || available_bytes(&dir))
        .await
        .ok()
        .flatten()
}

/// What [`check_asset_host`] reads of an entry (the TS `Pick<RecompEntry, 'host'>`). A `&RecompEntry` and a
/// `RecompHost` convert into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetHostRef {
    pub host: RecompHost,
}

impl From<&RecompEntry> for AssetHostRef {
    fn from(entry: &RecompEntry) -> Self {
        AssetHostRef { host: entry.host }
    }
}

impl From<RecompHost> for AssetHostRef {
    fn from(host: RecompHost) -> Self {
        AssetHostRef { host }
    }
}

/// The hosts a project's downloads may come from (its own host; the redirect to GitHub's file storage follows).
pub fn check_asset_host(entry: impl Into<AssetHostRef>, url: &str) -> anyhow::Result<()> {
    let allowed = match entry.into().host {
        RecompHost::Github => "github.com",
        RecompHost::Gitlab => "gitlab.com",
        RecompHost::Codeberg => "codeberg.org",
    };
    // Not a URL: ''.
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .unwrap_or_default();
    if host != allowed && !host.ends_with(&format!(".{allowed}")) {
        return Err(anyhow!(
            "refusing a download from {}: not on the project's own site ({allowed})",
            if host.is_empty() { url } else { &host }
        ));
    }
    Ok(())
}

/// Whether a file holds a 7z archive behind a program (a 7-Zip self-extractor).
async fn has_seven_zip_inside(file: &Path) -> std::io::Result<bool> {
    let handle = fs::File::open(file).await?;
    let mut buf: Vec<u8> = Vec::new();
    handle.take(SFX_SCAN_BYTES).read_to_end(&mut buf).await?;
    // `indexOf(signature, 2)`.
    Ok(buf.get(2..).is_some_and(|rest| {
        rest.windows(SEVEN_ZIP_SIGNATURE.len())
            .any(|w| w == SEVEN_ZIP_SIGNATURE)
    }))
}

/// Whether a folder has anything in it (`(await fs.readdir(dir)).length`), failing when it cannot be listed.
async fn has_entries(dir: &Path) -> std::io::Result<bool> {
    let mut entries = fs::read_dir(dir).await?;
    Ok(entries.next_entry().await?.is_some())
}

/// The names in a folder; empty when it cannot be listed (`fs.readdir(dir).catch(() => [])`).
async fn names_in(dir: &Path) -> Vec<String> {
    list_dir(dir).await.into_iter().map(|e| e.name).collect()
}

/// Unpack the download into `staging`: zip and 7z through the emulator setup's extractor (zip-slip guarded; a
/// single top folder removed). A program is opened with 7-Zip only when it is a 7-Zip self-extractor; any other
/// program is the game itself (a portable .exe) and is placed as it is. Nothing downloaded is ever run here.
async fn unpack(
    file: &Path,
    staging: &Path,
    asset_name: &str,
    deps: &InstallDeps,
) -> anyhow::Result<()> {
    // A failed attempt's leftover goes first.
    remove_tree(staging, deps.cleanup_timeout_ms).await?;
    let kind = detect_archive(file).await?;
    if kind == ArchiveKind::Zip || kind == ArchiveKind::SevenZ {
        extract_archive(
            file,
            staging,
            &ExtractArchiveDeps {
                seven_zip: deps.seven_zip.clone(),
                run: deps.run.clone(),
                log: deps.log.clone(),
                remove_timeout_ms: deps.cleanup_timeout_ms,
            },
            None,
        )
        .await?;
        return Ok(());
    }
    if kind != ArchiveKind::Sfx {
        return Err(anyhow!(t_main(
            "mainRecomp.install.notInstallable",
            Some(&translate_vars! { "file" => asset_name }),
        )));
    }
    fs::create_dir_all(staging).await?;
    if has_seven_zip_inside(file).await? {
        // Some(true): unpacked; Some(false): 7-Zip said no (already logged); Err: it could not be run.
        let attempt: anyhow::Result<bool> = async {
            let exe = (deps.seven_zip)().await?;
            let args = vec![
                "x".to_string(),
                "-y".to_string(),
                "-bd".to_string(),
                format!("-o{}", shown(staging)),
                shown(file),
            ];
            let result = (deps.run)(
                &shown(&exe),
                &args,
                Some(RunnerOptions {
                    cwd: None,
                    timeout_ms: Some(EXTRACT_TIMEOUT_MS),
                }),
            )
            .await?;
            if matches!(result.code, Some(0 | 1)) && has_entries(staging).await? {
                flatten_single_root(staging, None).await?;
                return Ok(true);
            }
            deps.log.warn(format!(
                "{asset_name}: 7-Zip exit {}; installing the program as it is",
                result
                    .code
                    .map_or_else(|| "null".to_string(), |c| (c as u32).to_string())
            ));
            Ok(false)
        }
        .await;
        match attempt {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(err) => deps.log.warn(format!(
                "{asset_name}: 7-Zip could not open it ({}); installing the program as it is",
                message(&err)
            )),
        }
        remove_tree(staging, deps.cleanup_timeout_ms).await?;
        fs::create_dir_all(staging).await?;
    }
    fs::copy(file, staging.join(safe_file_name(asset_name))).await?;
    Ok(())
}

/// The folder part of a relative path (`dirname(rel)`), as its segments.
fn parent_parts(rel: &str) -> Vec<String> {
    Path::new(rel)
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter_map(|c| match c {
                    Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Whether each existing folder on the way to `rel`'s folder under `dir` is a real folder (not a link the player
/// made).
async fn real_parents(dir: &Path, rel: &str, cache: &mut HashMap<String, bool>) -> bool {
    let mut current = dir.to_path_buf();
    for part in parent_parts(rel) {
        current.push(part);
        let key = shown(&current).to_lowercase();
        let ok = match cache.get(&key) {
            Some(ok) => *ok,
            None => {
                let ok = match fs::symlink_metadata(&current).await {
                    Err(_) => true,
                    Ok(st) => st.is_directory() && !st.is_symbolic_link(),
                };
                cache.insert(key, ok);
                ok
            }
        };
        if !ok {
            return false;
        }
    }
    true
}

/// `(key, mtime_ms) => boolean`: whether the file already at a release file's place is kept aside.
pub type SetAsideFn<'a> = &'a (dyn Fn(&str, f64) -> bool + Send + Sync);

/// Moves the staged release over `dir`: same-named files are replaced, everything else in `dir` stays. A file
/// `set_aside` says to keep (the player's own, not in the backup zip) is renamed to "<name>.playout-old" instead of
/// being deleted.
pub async fn overlay(
    staging: impl AsRef<Path>,
    dir: impl AsRef<Path>,
    files: &[FileInfo],
    log: &Logger,
    set_aside: Option<SetAsideFn<'_>>,
) -> anyhow::Result<()> {
    let (staging, dir) = (staging.as_ref(), dir.as_ref());
    let mut parents: HashMap<String, bool> = HashMap::new();
    for f in files {
        let dest = dir.join(&f.rel);
        if !real_parents(dir, &f.rel, &mut parents).await {
            log.warn(format!(
                "{}: a link or a file is in the way of the release's folder; left as it is",
                shown(&dest)
            ));
            continue;
        }
        let st = fs::symlink_metadata(&dest).await.ok();
        if st
            .as_ref()
            .is_some_and(|st| st.is_directory() && !st.is_symbolic_link())
        {
            log.warn(format!(
                "{}: a folder has the release file's name; left as it is",
                shown(&dest)
            ));
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).await?;
        }
        if let Some(st) = &st {
            if !st.is_symbolic_link() && set_aside.is_some_and(|keep| keep(&f.key, st.mtime_ms())) {
                let aside = PathBuf::from(format!("{}.playout-old", shown(&dest)));
                rename_retry(&dest, &aside, RenameRetryOptions::default()).await?;
                log.warn(format!(
                    "{}: the new release ships a file of this name; yours was kept as {}",
                    shown(&dest),
                    shown(&aside)
                ));
            } else if fs::remove_file(&dest).await.is_err() {
                fs::rm(&dest, RM_FORCE).await?;
            }
        }
        rename_retry(staging.join(&f.rel), &dest, RenameRetryOptions::default()).await?;
    }
    Ok(())
}

/// Removes the files the previous release shipped and the new one does not, unless the player changed them after
/// the previous install (`since_ms`; NaN = not known) or they are `keep` (the program in use). Folders left empty go
/// too.
pub async fn remove_dropped(
    dir: impl AsRef<Path>,
    previous_files: &[String],
    new_keys: &HashSet<String>,
    keep: &HashSet<String>,
    since_ms: f64,
    log: &Logger,
) -> anyhow::Result<()> {
    let dir = dir.as_ref();
    for key in previous_files {
        if new_keys.contains(key) || keep.contains(key) {
            continue;
        }
        let Some(path) = resolve_key(dir, key).await else {
            continue;
        };
        let Ok(st) = fs::symlink_metadata(&path).await else {
            continue;
        };
        if !st.is_file() {
            continue;
        }
        if since_ms.is_finite() && st.mtime_ms() > since_ms {
            log.info(format!(
                "{}: changed since the last install; kept although the new release dropped it",
                shown(&path)
            ));
            continue;
        }
        fs::rm(&path, RM_FORCE).await?;
        // Empty folders up to the install folder go with it.
        let mut parent = path.parent();
        while let Some(folder) = parent {
            if !is_inside(dir, folder) || normalize_path(folder) == normalize_path(dir) {
                break;
            }
            if fs::remove_dir(folder).await.is_err() {
                break;
            }
            parent = folder.parent();
        }
    }
    Ok(())
}

const DOS_EPOCH_YEAR: i64 = 1980;

/// A time as a zip stores it (local time, two-second steps): `(time, date)`.
fn dos_date_time(ms: f64) -> (i64, i64) {
    // (An invalid date gave NaN everywhere in JS, and NaN's bits are 0.)
    let Some(d) = (ms.is_finite())
        .then(|| DateTime::<Utc>::from_timestamp_millis(ms.floor() as i64))
        .flatten()
        .map(|utc| utc.with_timezone(&Local))
    else {
        return (0, 0);
    };
    let year = i64::from(d.year()).max(DOS_EPOCH_YEAR);
    (
        (i64::from(d.hour()) << 11) | (i64::from(d.minute()) << 5) | i64::from(d.second() / 2),
        ((year - DOS_EPOCH_YEAR) << 9) | (i64::from(d.month()) << 5) | i64::from(d.day()),
    )
}

/// `buf.writeUInt16LE(value)`: fails when the value does not fit.
fn put_u16(buf: &mut Vec<u8>, value: i64) -> anyhow::Result<()> {
    let value = u16::try_from(value)
        .map_err(|_| anyhow!("The value of \"value\" is out of range. Received {value}"))?;
    buf.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

/// `buf.writeUInt32LE(value)`: fails when the value does not fit.
fn put_u32(buf: &mut Vec<u8>, value: u64) -> anyhow::Result<()> {
    let value = u32::try_from(value)
        .map_err(|_| anyhow!("The value of \"value\" is out of range. Received {value}"))?;
    buf.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

/// `zlib.deflateRawSync(data)`.
fn deflate_raw(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

/// One file of [`write_zip`]: its name inside the zip ('/' separators) and the file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteZipEntry {
    pub name: String,
    pub path: PathBuf,
}

async fn write_zip_body(handle: &mut fs::File, entries: &[WriteZipEntry]) -> anyhow::Result<()> {
    let mut central: Vec<u8> = Vec::new();
    let mut offset: u64 = 0;
    for entry in entries {
        let data = fs::read(&entry.path).await?;
        let st = fs::metadata(&entry.path).await?;
        // (Off the async threads: a 16 MB save takes a moment to compress.)
        let (data, deflated) = crate::main_process::spawn_blocking(move || {
            let deflated = deflate_raw(&data);
            (data, deflated)
        })
        .await?;
        let deflated = deflated?;
        let stored = deflated.len() >= data.len();
        let body: &[u8] = if stored { &data } else { &deflated };
        let name = entry.name.replace('\\', "/").into_bytes();
        let crc = crc32_update(0, &data);
        let (time, date) = dos_date_time(st.mtime_ms());
        let method = if stored { 0 } else { 8 };

        let mut local: Vec<u8> = Vec::with_capacity(30 + name.len() + body.len());
        put_u32(&mut local, 0x0403_4b50)?;
        put_u16(&mut local, 20)?;
        put_u16(&mut local, 0x0800)?;
        put_u16(&mut local, method)?;
        put_u16(&mut local, time)?;
        put_u16(&mut local, date)?;
        put_u32(&mut local, u64::from(crc))?;
        put_u32(&mut local, body.len() as u64)?;
        put_u32(&mut local, data.len() as u64)?;
        put_u16(&mut local, name.len() as i64)?;
        put_u16(&mut local, 0)?;
        local.extend_from_slice(&name);
        local.extend_from_slice(body);
        handle.write_all(&local).await?;

        let mut head: Vec<u8> = Vec::with_capacity(46 + name.len());
        put_u32(&mut head, 0x0201_4b50)?;
        put_u16(&mut head, 20)?;
        put_u16(&mut head, 20)?;
        put_u16(&mut head, 0x0800)?;
        put_u16(&mut head, method)?;
        put_u16(&mut head, time)?;
        put_u16(&mut head, date)?;
        put_u32(&mut head, u64::from(crc))?;
        put_u32(&mut head, body.len() as u64)?;
        put_u32(&mut head, data.len() as u64)?;
        put_u16(&mut head, name.len() as i64)?;
        // Extra length, comment length, disk number, internal attributes (2 each), external attributes (4).
        head.extend_from_slice(&[0u8; 12]);
        put_u32(&mut head, offset)?;
        central.extend_from_slice(&head);
        central.extend_from_slice(&name);
        offset += local.len() as u64;
        if offset > 0xffff_ffff {
            return Err(anyhow!("the backup is too large for a zip"));
        }
    }
    let mut end: Vec<u8> = Vec::with_capacity(22);
    put_u32(&mut end, 0x0605_4b50)?;
    put_u16(&mut end, 0)?;
    put_u16(&mut end, 0)?;
    put_u16(&mut end, entries.len() as i64)?;
    put_u16(&mut end, entries.len() as i64)?;
    put_u32(&mut end, central.len() as u64)?;
    put_u32(&mut end, offset)?;
    put_u16(&mut end, 0)?;
    central.extend_from_slice(&end);
    handle.write_all(&central).await?;
    handle.flush().await?;
    Ok(())
}

/// Write a zip of `entries` (name inside the zip with '/' separators, the file on disk) to `file`: deflated when
/// that is smaller, else stored; UTF-8 names; no zip64 (backups stay far below 4 GB). Written to a temp file first.
pub async fn write_zip(file: impl AsRef<Path>, entries: &[WriteZipEntry]) -> anyhow::Result<()> {
    let file = file.as_ref();
    if entries.len() > 0xffff {
        return Err(anyhow!("too many files for a zip"));
    }
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).await?;
    }
    let tmp = PathBuf::from(format!("{}.{}.tmp", shown(file), std::process::id()));
    let mut handle = fs::File::create(&tmp).await?;
    let written = write_zip_body(&mut handle, entries).await;
    // Closed either way, before the temp file is removed or renamed.
    if written.is_err() {
        let _ = handle.flush().await;
    }
    drop(handle);
    if let Err(err) = written {
        let _ = fs::rm(&tmp, RM_FORCE).await;
        return Err(err);
    }
    rename_retry(&tmp, file, RenameRetryOptions::default()).await?;
    Ok(())
}

/// The player's files in an install folder: everything not in `release_files`, without links, cache/log folders,
/// game data (disc images, ROMs, archives, programs), files over 16 MB, and stopping at 512 MB / 8,000 files.
/// Release files the player changed after `changed_since_ms` (the last install: an edited config the release ships)
/// count too (None, as NaN in the TypeScript: none do). Files in save folders are taken first.
pub async fn player_files(
    dir: impl AsRef<Path>,
    release_files: &[String],
    changed_since_ms: Option<f64>,
) -> Vec<FileInfo> {
    let changed_since_ms = changed_since_ms.unwrap_or(f64::NAN);
    let release: HashSet<&str> = release_files.iter().map(String::as_str).collect();
    let mut all = list_files(
        dir,
        ListFilesOptions {
            max_depth: Some(12),
            enter: Some(Arc::new(|name: &str, _depth: usize| {
                !DATA_DIRS.contains(&name.to_lowercase().as_str())
            })),
        },
    )
    .await;
    all.sort_by(|a, b| locale_compare(&a.key, &b.key));
    // Save folders first: game files the player added (or a release whose files are not known) must not fill the backup
    // before the saves are in it.
    all.sort_by_cached_key(|f| !in_save_folder(&f.key));
    let mut out: Vec<FileInfo> = Vec::new();
    let mut total: u64 = 0;
    for f in all {
        if release.contains(f.key.as_str())
            && !(changed_since_ms.is_finite() && f.mtime_ms > changed_since_ms)
        {
            continue;
        }
        let dot = f.key.rfind('.');
        let slash = f.key.rfind('/');
        if let Some(dot) = dot {
            if slash.is_none_or(|slash| dot > slash) && DATA_EXTENSIONS.contains(&&f.key[dot..]) {
                continue;
            }
        }
        if f.size > BACKUP_FILE_MAX || total + f.size > BACKUP_TOTAL_MAX {
            continue;
        }
        total += f.size;
        out.push(f);
        if out.len() >= BACKUP_MAX_FILES {
            break;
        }
    }
    out.sort_by(|a, b| locale_compare(&a.key, &b.key));
    out
}

/// Zips the player's files of `dir` into `backups_dir/<ISO time>.zip` and keeps the newest five. Returns the zip, or
/// None when there was nothing to keep. `changed_since_ms`: see [`player_files`].
pub async fn backup_player_files(
    dir: impl AsRef<Path>,
    release_files: &[String],
    backups_dir: impl AsRef<Path>,
    at: DateTime<Utc>,
    changed_since_ms: Option<f64>,
) -> anyhow::Result<Option<PathBuf>> {
    Ok(
        backup_player_files_listed(dir, release_files, backups_dir, at, changed_since_ms)
            .await?
            .zip,
    )
}

/// What [`backup_player_files_listed`] gives: the zip (None: nothing to keep) and the files (keys) it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerBackup {
    pub zip: Option<PathBuf>,
    pub keys: HashSet<String>,
}

/// `date.toISOString()`.
fn to_iso_string(at: &DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// [`backup_player_files`], also saying which files (keys) the zip holds.
pub async fn backup_player_files_listed(
    dir: impl AsRef<Path>,
    release_files: &[String],
    backups_dir: impl AsRef<Path>,
    at: DateTime<Utc>,
    changed_since_ms: Option<f64>,
) -> anyhow::Result<PlayerBackup> {
    let backups_dir = backups_dir.as_ref();
    let files = player_files(dir, release_files, changed_since_ms).await;
    let keys: HashSet<String> = files.iter().map(|f| f.key.clone()).collect();
    if files.is_empty() {
        return Ok(PlayerBackup { zip: None, keys });
    }
    let zip = backups_dir.join(format!("{}.zip", to_iso_string(&at).replace(':', "-")));
    let entries: Vec<WriteZipEntry> = files
        .iter()
        .map(|f| WriteZipEntry {
            name: f.rel.replace(MAIN_SEPARATOR, "/"),
            path: f.path.clone(),
        })
        .collect();
    write_zip(&zip, &entries).await?;
    let mut zips: Vec<String> = names_in(backups_dir)
        .await
        .into_iter()
        .filter(|n| n.to_lowercase().ends_with(".zip"))
        .collect();
    // `.sort().reverse()`
    zips.sort_by(|a, b| utf16_cmp(b, a));
    for old in zips.iter().skip(BACKUP_KEEP) {
        fs::rm(backups_dir.join(old), RM_FORCE).await?;
    }
    Ok(PlayerBackup {
        zip: Some(zip),
        keys,
    })
}

/// What telling the game's program from the others reads of an entry (the TS `Pick<RecompEntry, 'name' | 'game' |
/// 'repo'>`). A `&RecompEntry` converts into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecompNames<'a> {
    pub name: &'a str,
    pub game: &'a str,
    pub repo: &'a str,
}

impl<'a> From<&'a RecompEntry> for RecompNames<'a> {
    fn from(entry: &'a RecompEntry) -> Self {
        RecompNames {
            name: &entry.name,
            game: &entry.game,
            repo: &entry.repo,
        }
    }
}

impl<'a> From<&RecompNames<'a>> for RecompNames<'a> {
    fn from(names: &RecompNames<'a>) -> Self {
        *names
    }
}

static CAMEL_BOUNDARY: LazyLock<Regex> = LazyLock::new(|| re("([a-z])([A-Z])"));

/// Name tokens of the project and game for telling the game's program from the others: `(compact, words)`.
fn name_tokens(entry: &RecompNames<'_>) -> (Vec<String>, Vec<String>) {
    let repo_name = entry.repo.rsplit('/').next().unwrap_or("");
    let sources = [entry.name, entry.game, repo_name];
    let compact: Vec<String> = sources
        .iter()
        .map(|s| {
            s.to_lowercase()
                .chars()
                .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                .collect::<String>()
        })
        .filter(|s| s.len() >= 4)
        .collect();
    const STOP: &[&str] = &["the", "and", "for", "game", "port", "native", "edition"];
    let mut words: Vec<String> = Vec::new();
    for s in sources {
        let spaced = CAMEL_BOUNDARY.replace_all(s, "$1 $2").to_lowercase();
        for w in spaced.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit())) {
            if w.len() >= 3 && !STOP.contains(&w) && !words.iter().any(|known| known == w) {
                words.push(w.to_string());
            }
        }
    }
    (compact, words)
}

/// Why a program (`name`: a file name, or a path relative to the install folder) is probably not the game, in
/// words; None = it could be the game. Programs in a tools/extractor/redist-style folder are helpers.
pub fn not_game_reason(name: &str) -> Option<String> {
    let lower = name.replace('\\', "/").to_lowercase();
    let mut parts: Vec<&str> = lower.split('/').filter(|p| !p.is_empty()).collect();
    let n = parts.pop().unwrap_or("");
    if !n.ends_with(".exe") {
        return Some(t_main("mainRecomp.programs.notProgram", None));
    }
    if UNINSTALLER.is_match(n) {
        return Some(t_main("mainRecomp.programs.uninstaller", None));
    }
    if n.contains("crash") {
        return Some(t_main("mainRecomp.programs.crashReporter", None));
    }
    if RUNTIME_INSTALLER.is_match(n) {
        return Some(t_main("mainRecomp.programs.runtimeInstaller", None));
    }
    if n.contains("updater") {
        return Some(t_main("mainRecomp.programs.updater", None));
    }
    if n.contains("setup") || n.contains("installer") {
        return Some(t_main("mainRecomp.programs.setup", None));
    }
    if ARCHIVE_TOOL.is_match(n) {
        return Some(t_main("mainRecomp.programs.archiveTool", None));
    }
    if HELPER_TOOL.is_match(n) || parts.iter().any(|p| HELPER_FOLDERS.contains(p)) {
        return Some(t_main("mainRecomp.programs.helper", None));
    }
    None
}

fn depth_of(f: &FileInfo) -> usize {
    f.key.split('/').count() - 1
}

fn by_depth(a: &FileInfo, b: &FileInfo) -> Ordering {
    depth_of(a)
        .cmp(&depth_of(b))
        .then_with(|| utf16_len(&a.key).cmp(&utf16_len(&b.key)))
        .then_with(|| locale_compare(&a.key, &b.key))
}

/// The last segment of a key (`basename(key)`).
fn key_base(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or("")
}

/// One program of [`rank_exes`]: the file, and why it is probably not the game (None: it could be).
#[derive(Debug, Clone, PartialEq)]
pub struct RankedExe {
    pub file: FileInfo,
    pub note: Option<String>,
}

/// Every .exe of `files`, the most likely game first: the ones that are not an uninstaller, crash handler, runtime
/// or setup program, by how much their name is like the project's or the game's (shallowest first), then the others
/// (shallowest first) with why they are probably not the game. Nothing is left out.
pub fn rank_exes<'a>(files: &[FileInfo], entry: impl Into<RecompNames<'a>>) -> Vec<RankedExe> {
    let entry = entry.into();
    let mut games: Vec<&FileInfo> = Vec::new();
    let mut others: Vec<(&FileInfo, String)> = Vec::new();
    for f in files.iter().filter(|f| f.key.ends_with(".exe")) {
        match not_game_reason(&f.key) {
            None => games.push(f),
            Some(note) => others.push((f, note)),
        }
    }
    let (compact, words) = name_tokens(&entry);
    let score = |f: &FileInfo| -> i64 {
        let base = key_base(&f.key);
        let stem: String = base
            .strip_suffix(".exe")
            .unwrap_or(base)
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            .collect();
        let mut s: i64 = 0;
        if compact.iter().any(|c| stem == *c) {
            s += 20;
        } else if compact
            .iter()
            .any(|c| stem.contains(c.as_str()) || (stem.len() >= 4 && c.contains(stem.as_str())))
        {
            s += 10;
        }
        s += words.iter().filter(|w| stem.contains(w.as_str())).count() as i64 * 2;
        s - depth_of(f) as i64
    };
    let mut scored: Vec<(i64, &FileInfo)> = games.into_iter().map(|f| (score(f), f)).collect();
    // (Stable, as Array.prototype.sort.)
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| by_depth(a.1, b.1)));
    others.sort_by(|a, b| by_depth(a.0, b.0));
    scored
        .into_iter()
        .map(|(_, file)| RankedExe {
            file: file.clone(),
            note: None,
        })
        .chain(others.into_iter().map(|(file, note)| RankedExe {
            file: file.clone(),
            note: Some(note),
        }))
        .collect()
}

/// The program to start, relative to `dir`: the hint (a relative path, or a bare name searched up to three folders
/// deep), else the one .exe that is not an uninstaller, crash handler, runtime or setup program; of several, the one
/// whose name is most like the project's or the game's (shallowest first).
pub async fn find_exe<'a>(
    dir: impl AsRef<Path>,
    hint: Option<&str>,
    entry: impl Into<RecompNames<'a>>,
) -> Option<String> {
    let entry = entry.into();
    let files = list_files(
        dir,
        ListFilesOptions {
            max_depth: Some(3),
            enter: None,
        },
    )
    .await;
    let clean = hint
        .map(|h| js_trim(h).trim_start_matches(['\\', '/']))
        .filter(|h| !h.is_empty());
    if let Some(clean) = clean {
        let key = key_of(clean);
        if let Some(exact) = files.iter().find(|f| f.key == key) {
            return Some(exact.rel.clone());
        }
        let base = key_base(&key);
        let mut named: Vec<&FileInfo> = files.iter().filter(|f| key_base(&f.key) == base).collect();
        named.sort_by(|a, b| by_depth(a, b));
        if let Some(first) = named.first() {
            return Some(first.rel.clone());
        }
    }
    let best = rank_exes(&files, entry).into_iter().next()?;
    best.note.is_none().then_some(best.file.rel)
}

fn same_tag(a: &str, b: &str) -> bool {
    fn clean(tag: &str) -> String {
        let tag = js_trim(tag).to_lowercase();
        // /^v(?=\d)/
        let mut chars = tag.chars();
        if chars.next() == Some('v') && chars.next().is_some_and(|c| c.is_ascii_digit()) {
            tag[1..].to_string()
        } else {
            tag
        }
    }
    clean(a) == clean(b)
}

/// What a progress report adds to its phase.
#[derive(Default)]
struct ProgressExtra {
    progress: Option<f64>,
    bytes: Option<u64>,
    total: Option<u64>,
    message: Option<String>,
}

impl ProgressExtra {
    fn message(message: String) -> Self {
        ProgressExtra {
            message: Some(message),
            ..Default::default()
        }
    }
}

/// Reports one install's progress, with the warning found on the way.
struct Emitter<'a> {
    id: &'a str,
    on_progress: &'a OnRecompProgress,
    warning: Mutex<Option<String>>,
}

impl Emitter<'_> {
    fn emit(&self, phase: RecompProgressPhase, extra: ProgressExtra) {
        let warning = self.warning.lock().clone();
        (self.on_progress)(RecompProgress {
            id: self.id.to_string(),
            phase,
            progress: extra.progress,
            bytes: extra.bytes,
            total: extra.total,
            message: extra.message,
            warning,
        });
    }
}

fn now_of(now: &Option<NowFn>) -> DateTime<Utc> {
    match now {
        Some(now) => now(),
        None => Utc::now(),
    }
}

/// `Date.parse(text)`: NaN when it is no date.
fn parse_ms(text: &str) -> f64 {
    date_parse(text).map_or(f64::NAN, |ms| ms as f64)
}

/// The folders one install works in.
struct InstallPaths {
    dir: PathBuf,
    staging: PathBuf,
    download_dir: PathBuf,
}

async fn install_steps(
    entry: &RecompEntry,
    release: &GhRelease,
    previous: Option<&InstalledRecomp>,
    deps: &InstallDeps,
    paths: &InstallPaths,
    emitter: &Emitter<'_>,
) -> anyhow::Result<InstalledRecomp> {
    let InstallPaths {
        dir,
        staging,
        download_dir,
    } = paths;
    emitter.emit(
        RecompProgressPhase::Checking,
        ProgressExtra::message(t_main(
            "mainRecomp.install.gettingReady",
            Some(&translate_vars! { "name" => &entry.name, "version" => &release.tag_name }),
        )),
    );
    // A removal of these folders still running from an earlier attempt (one that timed out) would delete what this
    // install downloads or unpacks into them: it has to end first.
    for path in [dir, staging, download_dir] {
        real_fs::wait_for_removal(
            path,
            deps.cleanup_timeout_ms.unwrap_or(CLEANUP_TIMEOUT_MS),
            remove_stuck(path),
        )
        .await?;
    }
    let picked = pick_windows_asset(
        &release.assets,
        &AssetHint {
            pattern: entry.asset_pattern.clone(),
            previous_name: previous.map(|p| p.asset.clone()),
            previous_tag: previous.map(|p| p.tag.clone()),
            tag: Some(release.tag_name.clone()),
        },
    )
    .ok_or_else(|| {
        anyhow!(t_main(
            "mainRecomp.install.noWindowsDownload",
            Some(&translate_vars! { "name" => &entry.name, "tag" => &release.tag_name }),
        ))
    })?;
    let (asset, installer) = (picked.asset, picked.installer);
    check_asset_host(entry, &asset.browser_download_url)?;

    fs::create_dir_all(&deps.root).await?;
    if asset.size > 0 {
        let free = match &deps.free_space {
            Some(free_space) => free_space(&deps.root).await,
            None => default_free_space(&deps.root).await,
        };
        let needed = asset.size.saturating_mul(3);
        if let Some(free) = free.filter(|free| *free < needed) {
            return Err(anyhow!(t_main(
                "mainRecomp.install.noSpace",
                Some(&translate_vars! {
                    "name" => &entry.name,
                    "needed" => format_bytes(needed),
                    "free" => format_bytes(free),
                }),
            )));
        }
    }

    // decomp-buddy's checksum is of the virus-scanned file: only for exactly that release's file — the one the
    // catalog names (asset_pattern is often a wildcard pattern), else an exact asset_pattern.
    let scanned_for: Option<&str> = match entry.scanned_asset.as_deref() {
        Some(named) => Some(named),
        None => entry
            .asset_pattern
            .as_deref()
            .filter(|pattern| !pattern.is_empty() && !pattern.contains(['*', '?'])),
    };
    let scanned: Option<String> = match (
        entry.scanned_sha256.as_deref().filter(|s| !s.is_empty()),
        entry.latest_tag.as_deref().filter(|t| !t.is_empty()),
        scanned_for.filter(|f| !f.is_empty()),
    ) {
        (Some(sha), Some(latest), Some(file))
            if same_tag(latest, &release.tag_name)
                && file.to_lowercase() == asset.name.to_lowercase() =>
        {
            Some(sha.to_lowercase())
        }
        _ => None,
    };
    let digest = sha256_from_digest(asset.digest.as_deref());
    let expected: Option<String> = scanned.clone().or_else(|| digest.clone());
    if expected.is_none() {
        *emitter.warning.lock() = Some(unverified_warning());
    } else if is_unscanned_recomp(&entry.sources) {
        // Listed only because someone added it: whatever checksum it has, nobody scanned the file.
        *emitter.warning.lock() = Some(unscanned_warning());
    }

    let last: Mutex<Option<Instant>> = Mutex::new(None);
    emitter.emit(
        RecompProgressPhase::Downloading,
        ProgressExtra {
            progress: Some(0.0),
            bytes: Some(0),
            total: (asset.size != 0).then_some(asset.size),
            message: None,
        },
    );
    let on_bytes = |done: u64, total: u64| {
        let t = Instant::now();
        {
            let mut last = last.lock();
            if last.is_some_and(|at| t.duration_since(at).as_millis() < PROGRESS_INTERVAL_MS)
                && done < total
            {
                return;
            }
            *last = Some(t);
        }
        emitter.emit(
            RecompProgressPhase::Downloading,
            ProgressExtra {
                progress: (total != 0).then(|| (done as f64 / total as f64).min(1.0)),
                bytes: Some(done),
                total: (total != 0).then_some(total),
                message: None,
            },
        );
    };
    let file = download_file(
        &ResolvedDownload {
            version: release.tag_name.clone(),
            url: asset.browser_download_url.clone(),
            file_name: asset.name.clone(),
            sha256: expected.clone(),
            size: (asset.size > 0).then_some(asset.size),
        },
        download_dir,
        &deps.http,
        Some(&on_bytes),
    )
    .await?;

    let download_bytes = fs::metadata(&file).await?.len();
    emitter.emit(RecompProgressPhase::Verifying, ProgressExtra::default());
    // download_file has checked `expected`; GitHub's digest must agree too when both are published.
    if let (Some(scanned), Some(digest)) = (&scanned, &digest) {
        if scanned != digest {
            return Err(anyhow!(t_main(
                "mainRecomp.install.checksumMismatch",
                Some(&translate_vars! { "file" => &asset.name }),
            )));
        }
    }
    let sha256 = match &expected {
        Some(expected) => expected.clone(),
        None => sha256_of(&file).await?,
    };
    let verified = if scanned.is_some() {
        InstalledRecompVerified::Scanned
    } else if digest.is_some() {
        InstalledRecompVerified::Github
    } else {
        InstalledRecompVerified::Unverified
    };
    if expected.is_none() {
        deps.log.warn(format!(
            "{} {}: {} has no published checksum",
            entry.id, release.tag_name, asset.name
        ));
    }

    let since_ms = previous.map_or(f64::NAN, |p| parse_ms(&p.updated_at));
    // PlayOut's own pick before (a program the user chose instead is kept by the service when it is still there).
    // None when the game replaces a side piece installed before (its server, an editor: a catalog's mistake), whose
    // program is not the game's.
    let replaces_side = previous.is_some_and(|p| !p.asset.is_empty() && is_side_piece(&p.asset))
        && !is_side_piece(&asset.name);
    let previous_exe: Option<String> = if replaces_side {
        None
    } else {
        previous.and_then(|p| {
            if p.exe_chosen == Some(RecompExeChosen::User) {
                p.auto_exe.clone().flatten()
            } else {
                p.exe.clone()
            }
        })
    };
    let keep: HashSet<String> = previous_exe
        .as_deref()
        .filter(|exe| !exe.is_empty() && !is_absolute_path(exe))
        .map(key_of)
        .into_iter()
        .collect();
    let release_files: Vec<String>;
    let exe: Option<String>;
    if installer {
        // Never run silently: saved into the install folder for the player to run (the page says so).
        emitter.emit(
            RecompProgressPhase::Installing,
            ProgressExtra::message(t_main("mainRecomp.install.savingSetup", None)),
        );
        fs::create_dir_all(dir).await?;
        let name = safe_file_name(&asset.name);
        let target = dir.join(&name);
        fs::rm(&target, RM_FORCE).await?;
        move_file(&file, &target).await?;
        release_files = vec![key_of(&name)];
        if let Some(previous) = previous {
            remove_dropped(
                dir,
                &previous.release_files,
                &release_files.iter().cloned().collect(),
                &HashSet::new(),
                since_ms,
                &deps.log,
            )
            .await?;
        }
        exe = Some(name);
    } else {
        emitter.emit(
            RecompProgressPhase::Extracting,
            ProgressExtra::message(t_main(
                "mainRecomp.install.unpacking",
                Some(&translate_vars! { "file" => &asset.name }),
            )),
        );
        unpack(&file, staging, &asset.name, deps).await?;
        drop_links(staging, &deps.log).await;
        let staged = list_files(staging, ListFilesOptions::default()).await;
        if staged.is_empty() {
            return Err(anyhow!(t_main(
                "mainRecomp.install.empty",
                Some(&translate_vars! { "file" => &asset.name }),
            )));
        }
        let mut keys: Vec<String> = staged
            .iter()
            .map(|f| f.key.clone())
            .collect::<HashSet<String>>()
            .into_iter()
            .collect();
        keys.sort_by(|a, b| utf16_cmp(a, b));
        release_files = keys;
        emitter.emit(
            RecompProgressPhase::Installing,
            ProgressExtra::message(if previous.is_some() {
                t_main(
                    "mainRecomp.install.updatingTo",
                    Some(&translate_vars! { "tag" => &release.tag_name }),
                )
            } else {
                t_main("mainRecomp.install.installing", None)
            }),
        );
        let existing = names_in(dir).await;
        if existing.is_empty() {
            remove_tree(dir, deps.cleanup_timeout_ms).await?;
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent).await?;
            }
            rename_retry(staging, dir, RenameRetryOptions::default()).await?;
        } else {
            // The update replaces files: without the backup, nothing is touched.
            let previous_files: &[String] =
                previous.map(|p| p.release_files.as_slice()).unwrap_or(&[]);
            let done = backup_player_files_listed(
                dir,
                previous_files,
                recomp_backups_dir(&deps.root, &safe_recomp_id(&entry.id)),
                now_of(&deps.now),
                Some(since_ms),
            )
            .await
            .map_err(|err| {
                let text = t_main(
                    "mainRecomp.install.backupFailed",
                    Some(&translate_vars! { "name" => &entry.name, "error" => message(&err) }),
                );
                // (`{ cause: err }`.)
                err.context(text)
            })?;
            let backed_up = done.keys;
            if let Some(zip) = &done.zip {
                deps.log.info(format!(
                    "{}: player files backed up to {}",
                    entry.id,
                    shown(zip)
                ));
            }
            let shipped: HashSet<&str> = previous_files.iter().map(String::as_str).collect();
            // The player's own file (not shipped before, or changed since the last install) that the backup left
            // out (game data, too big, a cache folder): kept beside the new one rather than lost.
            let set_aside = |key: &str, mtime_ms: f64| -> bool {
                !backed_up.contains(key)
                    && (!shipped.contains(key) || (since_ms.is_finite() && mtime_ms > since_ms))
            };
            overlay(staging, dir, &staged, &deps.log, Some(&set_aside)).await?;
            if let Some(previous) = previous {
                remove_dropped(
                    dir,
                    &previous.release_files,
                    &release_files.iter().cloned().collect(),
                    &keep,
                    since_ms,
                    &deps.log,
                )
                .await?;
            }
            remove_tree(staging, deps.cleanup_timeout_ms).await?;
        }
        exe = find_exe(dir, entry.exe.as_deref().or(previous_exe.as_deref()), entry).await;
    }
    if let Err(err) = remove_tree(download_dir, deps.cleanup_timeout_ms).await {
        deps.log.warn(format!(
            "{}: not removed ({})",
            shown(download_dir),
            message(&err)
        ));
    }

    let at = to_iso_string(&now_of(&deps.now));
    let record = InstalledRecomp {
        id: entry.id.clone(),
        dir: shown(dir),
        tag: release.tag_name.clone(),
        published_at: release.published_at.clone(),
        asset: asset.name.clone(),
        download_bytes,
        disk_bytes: Some(dir_size(dir).await),
        sha256,
        verified,
        exe,
        exe_chosen: None,
        auto_exe: None,
        exe_identified: None,
        image_ask_after: None,
        installed_at: previous.map_or_else(|| at.clone(), |p| p.installed_at.clone()),
        updated_at: at,
        release_files,
        auto_update: previous.is_some_and(|p| p.auto_update),
        game_files: previous.map(|p| p.game_files.clone()).unwrap_or_default(),
        save_paths: previous.map(|p| p.save_paths.clone()).unwrap_or_default(),
        save_source: previous.and_then(|p| p.save_source),
        save_suggestions: None,
        save_copy_folder: None,
        old_copy_adopted: None,
        cloud: previous.map_or_else(default_cloud_state, |p| p.cloud.clone()),
        prev_tag: previous.and_then(|p| {
            if same_tag(&p.tag, &release.tag_name) {
                p.prev_tag.clone()
            } else {
                Some(p.tag.clone())
            }
        }),
        // The service sets the pin from the release chosen; install() keeps what was there.
        pinned_tag: previous.and_then(|p| p.pinned_tag.clone()),
        imported: None,
    };
    if record.exe.is_none() {
        deps.log.warn(format!(
            "{}: no program to start was found in {}",
            entry.id,
            shown(dir)
        ));
    }
    deps.log.info(format!(
        "{}: {} {} ({}, {})",
        entry.id,
        if previous.is_some() {
            "updated"
        } else {
            "installed"
        },
        release.tag_name,
        asset.name,
        verified.as_str()
    ));
    emitter.emit(
        RecompProgressPhase::Done,
        ProgressExtra {
            progress: Some(1.0),
            message: Some(t_main(
                "mainRecomp.install.installed",
                Some(&translate_vars! { "name" => &entry.name, "tag" => &release.tag_name }),
            )),
            ..Default::default()
        },
    );
    Ok(record)
}

/// Download and install `release` of `entry` (an update when `previous` is given; its folder is reused). Reports
/// progress through `deps.on_progress` (ending with 'done', or 'failed' before the error is returned). Returns the
/// new installed record, carrying the player's choices over from `previous`.
// PORT-NOTE: the record holds what the TypeScript's did; the fields it left out (exe_chosen, auto_exe,
// exe_identified, image_ask_after, save_suggestions, save_copy_folder, old_copy_adopted, imported) are None here
// too: the service carries them over.
pub async fn install_recomp(
    entry: &RecompEntry,
    release: &GhRelease,
    previous: Option<&InstalledRecomp>,
    deps: &InstallDeps,
) -> anyhow::Result<InstalledRecomp> {
    let emitter = Emitter {
        id: &entry.id,
        on_progress: &deps.on_progress,
        warning: Mutex::new(None),
    };
    let dir = match previous {
        Some(previous) => resolve(&previous.dir),
        None => resolve(deps.root.join(safe_recomp_folder(entry))),
    };
    let paths = InstallPaths {
        staging: PathBuf::from(format!("{}.staging", shown(&dir))),
        download_dir: deps
            .cache_dir
            .join("downloads")
            .join(safe_recomp_id(&entry.id)),
        dir,
    };
    match install_steps(entry, release, previous, deps, &paths, &emitter).await {
        Ok(record) => Ok(record),
        Err(err) => {
            // Reported before the clean-up, which is bounded too: a clean-up that cannot finish never hides the
            // failure. It holds the install queue for FAILED_CLEANUP_WAIT_MS at most; a removal still running then
            // goes on, and the next install of this recompilation waits for it (wait_for_removal above).
            deps.log.warn(format!(
                "{}: install of {} failed: {}",
                entry.id,
                release.tag_name,
                message(&err)
            ));
            emitter.emit(
                RecompProgressPhase::Failed,
                ProgressExtra::message(message(&err)),
            );
            let wait = deps
                .cleanup_timeout_ms
                .unwrap_or(CLEANUP_TIMEOUT_MS)
                .min(FAILED_CLEANUP_WAIT_MS);
            let clean = |leftover: &Path| {
                let leftover = leftover.to_path_buf();
                let log = deps.log.clone();
                async move {
                    if let Err(e) = remove_tree(&leftover, Some(wait)).await {
                        log.warn(format!(
                            "{}: not removed after the failed install ({})",
                            shown(&leftover),
                            message(&e)
                        ));
                    }
                }
            };
            futures::join!(clean(&paths.staging), clean(&paths.download_dir));
            Err(err)
        }
    }
}

/// Remove an installed recompilation: its player files are backed up first (as before an update), then the folder
/// and any leftover download go. Only a folder inside the Recompilations folder is ever deleted.
pub async fn uninstall_recomp(
    installed: &InstalledRecomp,
    deps: impl Into<UninstallDeps>,
) -> anyhow::Result<()> {
    let deps: UninstallDeps = deps.into();
    let dir = resolve(&installed.dir);
    if !is_inside(&deps.root, &dir) || normalize_path(&dir) == normalize_path(resolve(&deps.root)) {
        return Err(anyhow!(t_main(
            "mainRecomp.install.outsideFolder",
            Some(&translate_vars! { "folder" => shown(&dir) }),
        )));
    }
    match backup_player_files(
        &dir,
        &installed.release_files,
        recomp_backups_dir(&deps.root, &safe_recomp_id(&installed.id)),
        now_of(&deps.now),
        Some(parse_ms(&installed.updated_at)),
    )
    .await
    {
        Ok(Some(zip)) => deps.log.info(format!(
            "{}: player files backed up to {} before uninstalling",
            installed.id,
            shown(&zip)
        )),
        Ok(None) => {}
        Err(err) => deps.log.warn(format!(
            "{}: player files could not be backed up ({})",
            installed.id,
            message(&err)
        )),
    }
    remove_tree(&dir, deps.cleanup_timeout_ms).await?;
    for leftover in [
        PathBuf::from(format!("{}.staging", shown(&dir))),
        deps.cache_dir
            .join("downloads")
            .join(safe_recomp_id(&installed.id)),
    ] {
        if let Err(err) = remove_tree(&leftover, deps.cleanup_timeout_ms).await {
            deps.log.warn(format!(
                "{}: not removed ({})",
                shown(&leftover),
                message(&err)
            ));
        }
    }
    deps.log.info(format!(
        "{}: uninstalled from {}",
        installed.id,
        shown(&dir)
    ));
    Ok(())
}

pub fn format_bytes(n: u64) -> String {
    const GB: u64 = 1024 * 1024 * 1024;
    const MB: f64 = 1024.0 * 1024.0;
    if n >= GB {
        // (toFixed(1): a tie goes up, where {:.1} rounds it to the even digit: 1.25 GB reads "1.3 GB".)
        let tenths = (u128::from(n) * 10 + u128::from(GB / 2)) / u128::from(GB);
        return format!("{}.{} GB", tenths / 10, tenths % 10);
    }
    let n = n as f64;
    // (Math.round: halves go up.)
    let round = |x: f64| (x + 0.5).floor();
    if n >= MB {
        return format!("{} MB", round(n / MB));
    }
    format!("{} KB", round(n / 1024.0).max(1.0))
}
