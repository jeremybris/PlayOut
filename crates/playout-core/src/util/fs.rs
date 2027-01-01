//! File helpers that never throw on a missing or unreadable path (port of `src/main/util/fs.ts`).
//!
//! PORT-NOTE: the TypeScript kept two file systems apart: Electron's patched `fs` (which reads `*.asar` files as
//! folders) here, and the unpatched one in `util/real-fs.ts` for game, recompilation and emulator folders. Rust has
//! one file system and no asar archives, so both modules read the disk as it is; `real_fs` keeps what was its own
//! (bounded removals).

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::Stream;
use serde::de::DeserializeOwned;

use super::real_fs::RmOptions;

/// Node's `fs.Stats`: what `stat` answers.
pub type Stats = std::fs::Metadata;

/// The `fs.Stats` methods `std::fs::Metadata` names differently (`is_file` is the same on both).
pub trait StatsExt {
    /// `stats.isDirectory()`.
    fn is_directory(&self) -> bool;
    /// `stats.isSymbolicLink()` (only ever true for an `lstat`).
    fn is_symbolic_link(&self) -> bool;
    /// `stats.mtimeMs`: the modification time in milliseconds since the epoch (negative before 1970, as Node's; 0 when
    /// the platform has none).
    fn mtime_ms(&self) -> f64;
}

impl StatsExt for std::fs::Metadata {
    fn is_directory(&self) -> bool {
        self.is_dir()
    }

    fn is_symbolic_link(&self) -> bool {
        self.file_type().is_symlink()
    }

    fn mtime_ms(&self) -> f64 {
        self.modified().map_or(0.0, system_time_ms)
    }
}

/// A file time as Node's `stats.*Ms` gives it: `sec * 1000 + nsec / 1e6`, with whole seconds rounded down (so also
/// before 1970, where it is negative) and the nanoseconds counted up from them. The order of the operations matters:
/// `as_secs_f64() * 1000.0` differs in the last digit for about a quarter of all times, and these values are cache keys
/// and are compared with those of a paired PC.
///
/// PORT-NOTE: on Windows Node reads the seconds as an unsigned 32-bit number, so a file from 1965 has a time in 2101
/// there. Such a time is negative here on every system: it must not count as the newest.
pub fn system_time_ms(time: std::time::SystemTime) -> f64 {
    let (secs, nanos) = match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => (after.as_secs() as f64, after.subsec_nanos()),
        Err(before) => {
            let before = before.duration();
            match before.subsec_nanos() {
                0 => (-(before.as_secs() as f64), 0),
                nanos => (-(before.as_secs() as f64) - 1.0, 1_000_000_000 - nanos),
            }
        }
    };
    secs * 1000.0 + f64::from(nanos) / 1e6
}

/// Node's `fs.Dirent`: one entry of a folder listing, with the type the listing gave (a link is not followed).
#[derive(Debug, Clone)]
pub struct Dirent {
    /// The entry's file name (lossy where it is not Unicode).
    pub name: String,
    /// The entry's full path (`join(dirent.parentPath, dirent.name)`).
    pub path: PathBuf,
    // PORT-NOTE: Node (libuv) calls every reparse point in a Windows listing a symbolic link, so also the files and
    // folders a cloud drive keeps as placeholders; Rust only real links (symbolic links and junctions). Kept as Rust
    // has it: a game or emulator folder on OneDrive is then listed like any other.
    file_type: Option<std::fs::FileType>,
}

impl Dirent {
    pub fn is_directory(&self) -> bool {
        self.file_type.is_some_and(|t| t.is_dir())
    }

    pub fn is_file(&self) -> bool {
        self.file_type.is_some_and(|t| t.is_file())
    }

    pub fn is_symbolic_link(&self) -> bool {
        self.file_type.is_some_and(|t| t.is_symlink())
    }
}

/// `fs.access(path)`. On Windows Node asks only for the path's attributes: a link counts whatever it points to, and so
/// does an app execution alias (`%LOCALAPPDATA%\Microsoft\WindowsApps\*.exe`), which cannot be opened. Elsewhere a link
/// is followed.
pub async fn path_exists(path: impl AsRef<Path>) -> bool {
    if cfg!(windows) {
        tokio::fs::symlink_metadata(path.as_ref()).await.is_ok()
    } else {
        tokio::fs::metadata(path.as_ref()).await.is_ok()
    }
}

pub async fn stat_safe(path: impl AsRef<Path>) -> Option<Stats> {
    tokio::fs::metadata(path.as_ref()).await.ok()
}

pub async fn is_directory(path: impl AsRef<Path>) -> bool {
    stat_safe(path).await.is_some_and(|s| s.is_dir())
}

pub async fn is_file(path: impl AsRef<Path>) -> bool {
    stat_safe(path).await.is_some_and(|s| s.is_file())
}

/// The file as text (`readFile(path, 'utf8')`: bytes that are not UTF-8 become U+FFFD), `None` when it cannot be
/// read.
pub async fn read_text_if_exists(path: impl AsRef<Path>) -> Option<String> {
    let bytes = tokio::fs::read(path.as_ref()).await.ok()?;
    Some(match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    })
}

/// The file as JSON (a leading BOM skipped), `None` when it is missing or does not parse as `T`.
pub async fn read_json<T: DeserializeOwned>(path: impl AsRef<Path>) -> Option<T> {
    let text = read_text_if_exists(path).await?;
    serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text)).ok()
}

/// The folder's entries (`readdir(path, { withFileTypes: true })`), empty when it cannot be listed.
pub async fn list_dir(path: impl AsRef<Path>) -> Vec<Dirent> {
    let mut out = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(path.as_ref()).await else {
        return out;
    };
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            // A listing that fails part-way is no listing, as Node's readdir fails as a whole.
            Err(_) => return Vec::new(),
        };
        out.push(Dirent {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry.path(),
            file_type: entry.file_type().await.ok(),
        });
    }
    // Node (libuv's scandir) sorts a listing by name where the file system does not; on Windows it is as listed.
    if !cfg!(windows) {
        out.sort_by(|a, b| a.name.cmp(&b.name));
    }
    out
}

/// Return false to skip a directory (and its subtree): `(path, name, depth)`.
pub type EnterDir = Arc<dyn Fn(&Path, &str, usize) -> bool + Send + Sync>;

#[derive(Clone, Default)]
pub struct WalkOptions {
    /// Maximum depth below `root` (0 = root entries only). Default 8.
    pub max_depth: Option<usize>,
    /// Return false to skip a directory (and its subtree).
    pub enter_dir: Option<EnterDir>,
    /// Skip entries whose name starts with '.' (default true).
    pub skip_hidden: Option<bool>,
}

impl fmt::Debug for WalkOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalkOptions")
            .field("max_depth", &self.max_depth)
            .field("enter_dir", &self.enter_dir.as_ref().map(|_| "<fn>"))
            .field("skip_hidden", &self.skip_hidden)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkEntry {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_directory: bool,
}

/// The walk [`walk`] starts (the TypeScript async generator): `while let Some(entry) = walk.next().await`.
/// Stopping early costs nothing: folders are listed only as the walk reaches them.
pub struct Walk {
    max_depth: usize,
    skip_hidden: bool,
    enter_dir: Option<EnterDir>,
    queue: VecDeque<(PathBuf, usize)>,
    /// The entries of the folder being read, and its depth.
    current: VecDeque<Dirent>,
    depth: usize,
    /// The directory entry given out last: whether to go into it is asked when the caller comes back for more, as
    /// the generator did.
    last: Option<(PathBuf, String, usize)>,
}

impl Walk {
    pub async fn next(&mut self) -> Option<WalkEntry> {
        if let Some((path, name, depth)) = self.last.take() {
            let enter = depth < self.max_depth
                && self
                    .enter_dir
                    .as_ref()
                    .is_none_or(|enter| enter(&path, &name, depth));
            if enter {
                self.queue.push_back((path, depth + 1));
            }
        }
        loop {
            while let Some(entry) = self.current.pop_front() {
                if self.skip_hidden && entry.name.starts_with('.') {
                    continue;
                }
                let is_directory = entry.is_directory();
                if is_directory {
                    self.last = Some((entry.path.clone(), entry.name.clone(), self.depth));
                }
                return Some(WalkEntry {
                    path: entry.path,
                    name: entry.name,
                    depth: self.depth,
                    is_directory,
                });
            }
            let (dir, depth) = self.queue.pop_front()?;
            self.depth = depth;
            self.current = list_dir(&dir).await.into();
        }
    }

    /// Every remaining entry.
    pub async fn collect(mut self) -> Vec<WalkEntry> {
        let mut out = Vec::new();
        while let Some(entry) = self.next().await {
            out.push(entry);
        }
        out
    }

    /// The walk as a `Stream`, for `StreamExt` combinators.
    pub fn into_stream(self) -> impl Stream<Item = WalkEntry> + Send {
        futures::stream::unfold(self, |mut walk| async move {
            walk.next().await.map(|entry| (entry, walk))
        })
    }
}

/// Breadth-first directory walk that never throws on unreadable folders.
pub fn walk(root: impl AsRef<Path>, options: WalkOptions) -> Walk {
    Walk {
        max_depth: options.max_depth.unwrap_or(8),
        skip_hidden: options.skip_hidden.unwrap_or(true),
        enter_dir: options.enter_dir,
        // Rebuilt from its parts: the entries' paths have the platform's separators only, as Node's `join` gave.
        queue: VecDeque::from([(root.as_ref().components().collect(), 0)]),
        current: VecDeque::new(),
        depth: 0,
        last: None,
    }
}

pub async fn ensure_dir(path: impl AsRef<Path>) -> io::Result<()> {
    tokio::fs::create_dir_all(path.as_ref()).await
}

/// Node's name for a file error (`err.code`): 'ENOENT', 'EPERM', 'EBUSY', ... as libuv names the system's error
/// code; 'UNKNOWN' for a Windows server or share that cannot be reached; '' for another error it has no name for.
pub fn error_code(err: &io::Error) -> &'static str {
    if let Some(raw) = err.raw_os_error() {
        let code = raw_error_code(raw);
        if !code.is_empty() {
            return code;
        }
    }
    match err.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::PermissionDenied => {
            if cfg!(windows) {
                "EPERM"
            } else {
                "EACCES"
            }
        }
        io::ErrorKind::AlreadyExists => "EEXIST",
        io::ErrorKind::NotADirectory => "ENOTDIR",
        io::ErrorKind::IsADirectory => "EISDIR",
        io::ErrorKind::DirectoryNotEmpty => "ENOTEMPTY",
        io::ErrorKind::InvalidInput => "EINVAL",
        io::ErrorKind::TimedOut => "ETIMEDOUT",
        io::ErrorKind::Interrupted => "EINTR",
        io::ErrorKind::OutOfMemory => "ENOMEM",
        _ => "",
    }
}

/// Whether a file error says that the file or folder is not there (`err.code === 'ENOENT'`). Ask this, not
/// `err.kind() == ErrorKind::NotFound`: Rust gives that kind to a Windows server or share that cannot be reached too,
/// whose files are not gone.
pub fn is_missing(err: &io::Error) -> bool {
    error_code(err) == "ENOENT"
}

/// [`is_missing`] for the error of listing a folder. Windows says ERROR_DIRECTORY when a file stands where the folder
/// should be; Node's readdir makes ENOTDIR of it (its other calls ENOENT), so that folder is not a missing one.
pub fn is_missing_folder(err: &io::Error) -> bool {
    const ERROR_DIRECTORY: i32 = 267;
    is_missing(err) && !(cfg!(windows) && err.raw_os_error() == Some(ERROR_DIRECTORY))
}

/// (name, Windows system error codes, Linux errno): libuv's translation of the errors file calls give.
const ERROR_CODES: &[(&str, &[i32], i32)] = &[
    // ERROR_ACCESS_DENIED, ERROR_PRIVILEGE_NOT_HELD
    ("EPERM", &[5, 1314], 1),
    // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_INVALID_DRIVE, ERROR_INVALID_NAME, ERROR_MOD_NOT_FOUND,
    // ERROR_BAD_PATHNAME, ERROR_DIRECTORY, ERROR_INVALID_REPARSE_DATA
    ("ENOENT", &[2, 3, 15, 123, 126, 161, 267, 4392], 2),
    // ERROR_NOACCESS, ERROR_ELEVATION_REQUIRED, ERROR_CANT_ACCESS_FILE
    ("EACCES", &[998, 740, 1920], 13),
    // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_PIPE_BUSY
    ("EBUSY", &[32, 33, 231], 16),
    // ERROR_FILE_EXISTS, ERROR_ALREADY_EXISTS
    ("EEXIST", &[80, 183], 17),
    // ERROR_NOT_SAME_DEVICE
    ("EXDEV", &[17], 18),
    ("ENOTDIR", &[], 20),
    ("EISDIR", &[], 21),
    // ERROR_INVALID_DATA, ERROR_INVALID_PARAMETER
    ("EINVAL", &[13, 87], 22),
    ("ENFILE", &[], 23),
    // ERROR_TOO_MANY_OPEN_FILES
    ("EMFILE", &[4], 24),
    // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL
    ("ENOSPC", &[39, 112], 28),
    // ERROR_WRITE_PROTECT
    ("EROFS", &[19], 30),
    // ERROR_DIR_NOT_EMPTY
    ("ENOTEMPTY", &[145], 39),
    // ERROR_FILENAME_EXCED_RANGE
    ("ENAMETOOLONG", &[206], 36),
    // ERROR_CANT_RESOLVE_FILENAME
    ("ELOOP", &[1921], 40),
    // ERROR_OUTOFMEMORY, ERROR_NOT_ENOUGH_MEMORY
    ("ENOMEM", &[14, 8], 12),
];

/// The errno values macOS numbers differently from Linux.
const MACOS_ERRNO: &[(&str, i32)] = &[("ENOTEMPTY", 66), ("ENAMETOOLONG", 63), ("ELOOP", 62)];

/// ERROR_BAD_NETPATH, ERROR_BAD_NET_NAME: a server or share that cannot be reached. libuv has no name for them, so Node
/// says 'UNKNOWN', while Rust's error kind is `NotFound`: a file on it must not be taken for a missing one.
const UNREACHABLE_SHARE: [i32; 2] = [53, 67];

fn raw_error_code(raw: i32) -> &'static str {
    if cfg!(windows) && UNREACHABLE_SHARE.contains(&raw) {
        return "UNKNOWN";
    }
    if cfg!(target_os = "macos") {
        if let Some((name, _)) = MACOS_ERRNO.iter().find(|(_, errno)| *errno == raw) {
            return name;
        }
        // The Linux numbers of those three mean something else there.
        if matches!(raw, 36 | 39 | 40) {
            return "";
        }
    }
    ERROR_CODES
        .iter()
        .find(|(_, windows, unix)| {
            if cfg!(windows) {
                windows.contains(&raw)
            } else {
                *unix == raw
            }
        })
        .map_or("", |(name, _, _)| name)
}

/// An `io::Error` that [`error_code`] names `code` on this platform (for seams and tests that stand in for a file
/// call). An unknown name gives an error with no code.
pub fn io_error_from_code(code: &str) -> io::Error {
    if cfg!(windows) && code == "UNKNOWN" {
        return io::Error::from_raw_os_error(UNREACHABLE_SHARE[0]);
    }
    let raw = ERROR_CODES
        .iter()
        .find(|(name, _, _)| *name == code)
        .and_then(|(_, windows, unix)| {
            if cfg!(windows) {
                windows.first().copied()
            } else if cfg!(target_os = "macos") {
                Some(
                    MACOS_ERRNO
                        .iter()
                        .find(|(name, _)| *name == code)
                        .map_or(*unix, |(_, errno)| *errno),
                )
            } else {
                Some(*unix)
            }
        });
    match raw {
        Some(raw) => io::Error::from_raw_os_error(raw),
        None => match code {
            "ENOTDIR" => io::Error::new(io::ErrorKind::NotADirectory, code.to_string()),
            "EISDIR" => io::Error::new(io::ErrorKind::IsADirectory, code.to_string()),
            _ => io::Error::other(code.to_string()),
        },
    }
}

const BUSY_CODES: [&str; 3] = ["EPERM", "EACCES", "EBUSY"];

/// `(ms) => Promise<void>`: how [`rename_retry`] waits between attempts.
pub type SleepFn = Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>;
/// The rename [`rename_retry`] performs (the seam the TypeScript tests had by spying on `fs.rename`).
pub type RenameFn = Arc<dyn Fn(&Path, &Path) -> BoxFuture<'static, io::Result<()>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct RenameRetryOptions {
    /// How many times the rename is tried. Default 20.
    pub attempts: Option<u32>,
    /// Default: `tokio::time::sleep`.
    pub sleep: Option<SleepFn>,
    /// `process.platform` ('win32', 'linux', ...). Default: the platform this runs on.
    pub platform: Option<String>,
    /// Default: `tokio::fs::rename`.
    pub rename: Option<RenameFn>,
}

impl fmt::Debug for RenameRetryOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenameRetryOptions")
            .field("attempts", &self.attempts)
            .field("platform", &self.platform)
            .finish_non_exhaustive()
    }
}

/// `process.platform` for the platform this runs on.
pub fn node_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "linux"
    }
}

/// `rename` with retries on Windows: an antivirus scanner (Defender) opens freshly written files without
/// FILE_SHARE_DELETE, so renaming them, or a folder holding them, fails with EPERM / EACCES / EBUSY for a moment.
/// Other errors, and every error elsewhere, are returned at once.
pub async fn rename_retry(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    options: RenameRetryOptions,
) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    let attempts = options.attempts.unwrap_or(20);
    let platform = options.platform.as_deref().unwrap_or(node_platform());
    let mut i: u32 = 0;
    loop {
        let result = match &options.rename {
            Some(rename) => rename(from, to).await,
            None => tokio::fs::rename(from, to).await,
        };
        let err = match result {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        if platform != "win32"
            || !BUSY_CODES.contains(&error_code(&err))
            || i.saturating_add(1) >= attempts
        {
            return Err(err);
        }
        let ms = u64::from((100 * (i + 1)).min(1000));
        match &options.sleep {
            Some(sleep) => sleep(ms).await,
            None => tokio::time::sleep(Duration::from_millis(ms)).await,
        }
        i += 1;
    }
}

/// Removal options that ride out the same short antivirus locks (`real_fs::rm` retries EBUSY / EPERM / ENOTEMPTY
/// itself).
pub const RM_RETRY: RmOptions = RmOptions {
    recursive: true,
    force: true,
    max_retries: 5,
    retry_delay: 200,
};

/// Whether `path` itself, or a folder on the way to it, is a link (a junction, a symbolic link) whose target is not there
/// right now: a drive not connected yet after a restart. What lies behind it is then not missing, only out of reach.
pub async fn behind_lost_link(path: &Path) -> bool {
    for part in path.ancestors() {
        // The deepest part that is there: a link that leads nowhere, or simply all there is of the path.
        if tokio::fs::symlink_metadata(part).await.is_ok() {
            return tokio::fs::metadata(part).await.is_err();
        }
    }
    false
}
