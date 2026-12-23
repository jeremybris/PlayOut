//! The file work of the Emulation folder sync: moves, the check that a path really is inside the folder, the backups.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDateTime, Utc};
use parking_lot::Mutex;
use regex::Regex;

use super::rules::absolute_path;
use crate::util::fs::{error_code, rename_retry, RenameRetryOptions, RM_RETRY};
use crate::util::real_fs::promises as fs;

/// The clock (`Date.now`): epoch milliseconds.
pub type NowFn = Arc<dyn Fn() -> i64 + Send + Sync>;

pub(crate) fn system_clock() -> NowFn {
    Arc::new(|| Utc::now().timestamp_millis())
}

/// The path with text added to its last part.
pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out: OsString = path.as_os_str().to_os_string();
    out.push(suffix);
    PathBuf::from(out)
}

/// Move a file, across drives too (rename where it can, else copy then delete).
pub async fn move_file(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).await?;
    }
    match rename_retry(from, to, RenameRetryOptions::default()).await {
        Err(err) if error_code(&err) == "EXDEV" => {
            fs::copy(from, to).await?;
            fs::rm(from, RM_RETRY).await
        }
        other => other,
    }
}

async fn exists(path: &Path) -> bool {
    fs::metadata(path).await.is_ok()
}

/// Whether `relative` under `root` really is there: no junction, link or short (8.3) name anywhere on the way. The
/// deepest part that exists must resolve to the same place by its real path; the parts after it are made fresh.
pub async fn real_inside(root: impl AsRef<Path>, relative: &str) -> bool {
    let root = root.as_ref();
    let parts: Vec<&str> = relative.split('/').collect();
    // Some drives (RAM disks, virtual or cloud drives) cannot tell real paths: there, every part on the way that
    // exists must simply not be a link.
    let Ok(real_root) = fs::canonicalize(root).await else {
        return no_link_on_the_way(root, &parts).await;
    };
    for k in (1..=parts.len()).rev() {
        let below = parts[..k].join("/");
        let Ok(real) = fs::canonicalize(absolute_path(root, &below)).await else {
            continue;
        };
        let expected = absolute_path(&real_root, &below);
        return real.to_string_lossy().to_lowercase() == expected.to_string_lossy().to_lowercase();
    }
    true
}

async fn no_link_on_the_way(root: &Path, parts: &[&str]) -> bool {
    if !fs::metadata(root).await.is_ok_and(|st| st.is_dir()) {
        return false;
    }
    for k in 1..=parts.len() {
        let path = absolute_path(root, &parts[..k].join("/"));
        match fs::symlink_metadata(path).await {
            Err(_) => return true,
            Ok(st) if st.file_type().is_symlink() => return false,
            Ok(_) => {}
        }
    }
    true
}

/// `new Date(ms)` as a file time: whole milliseconds, None for a time no `Date` holds.
pub(crate) fn date_of_ms(ms: f64) -> Option<SystemTime> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    let ms = ms.trunc();
    let distance = Duration::from_millis(ms.abs() as u64);
    if ms < 0.0 {
        UNIX_EPOCH.checked_sub(distance)
    } else {
        UNIX_EPOCH.checked_add(distance)
    }
}

/// `fs.statfs(dir)`'s `bavail * bsize`: the bytes free to this user on the folder's drive, None when unknown.
#[cfg(windows)]
pub(crate) fn free_bytes_of(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free = 0u64;
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call, `free` is a valid u64 to write to, and
    // the two other outputs are optional (null).
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

#[cfg(unix)]
pub(crate) fn free_bytes_of(dir: &Path) -> Option<u64> {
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
pub(crate) fn free_bytes_of(_dir: &Path) -> Option<u64> {
    None
}

/// Backups of replaced and deleted files are kept this long.
pub const BACKUP_DAYS: i64 = 30;

/// `toISOString()` to the second, with what a folder name cannot hold (`:`) as `-`.
fn stamp(now: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(now)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H-%M-%S")
        .to_string()
}

static STAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}-[0-9]{2}-[0-9]{2}$").expect("static regex")
});

/// The sync's backups: `<stateDir>\backups\<date and time>\<path in the Emulation folder>`, outside the Emulation
/// folder so they are never synced themselves. A file replaced by the other PC's copy in a conflict, or deleted
/// because the other PC deleted it, goes here first.
pub struct Backups {
    dir: PathBuf,
    now: NowFn,
    /// The content last backed up for each path (by hash), so a replace that keeps failing copies it once.
    copied: Mutex<HashMap<String, String>>,
}

impl Backups {
    /// `now` defaults to the system's clock.
    pub fn new(dir: impl Into<PathBuf>, now: Option<NowFn>) -> Self {
        Backups {
            dir: dir.into(),
            now: now.unwrap_or_else(system_clock),
            copied: Mutex::new(HashMap::new()),
        }
    }

    /// Where a file goes in today's backup: a name nothing has there yet.
    async fn free_place(&self, relative: &str) -> PathBuf {
        let target = absolute_path(self.dir.join(stamp((self.now)())), relative);
        let mut dest = target.clone();
        let mut i = 2;
        while exists(&dest).await {
            dest = with_suffix(&target, &format!(".{i}"));
            i += 1;
        }
        dest
    }

    /// Move `file` (at `relative` in the Emulation folder) into today's backup; the path it went to.
    pub async fn keep(&self, file: impl AsRef<Path>, relative: &str) -> io::Result<PathBuf> {
        let dest = self.free_place(relative).await;
        move_file(file, &dest).await?;
        Ok(dest)
    }

    /// Copy `file` into today's backup, leaving it where it is (it is replaced in one step afterwards). `hash` is its
    /// content: a copy of the same content made before (the replace failed then) is not made again (None).
    pub async fn copy(
        &self,
        file: impl AsRef<Path>,
        relative: &str,
        hash: &str,
    ) -> io::Result<Option<PathBuf>> {
        let key = relative.to_lowercase();
        if self.copied.lock().get(&key).is_some_and(|h| h == hash) {
            return Ok(None);
        }
        let dest = self.free_place(relative).await;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::copy(file.as_ref(), &dest).await?;
        self.copied.lock().insert(key, hash.to_string());
        Ok(Some(dest))
    }

    /// Delete backup folders older than BACKUP_DAYS.
    // PORT-NOTE: only folders named as the backups name them; the TS also tried `Date.parse` on any other name, so a
    // folder someone put here and called "2020" would have been deleted.
    pub async fn prune(&self) {
        let cutoff = (self.now)() - BACKUP_DAYS * 86_400_000;
        let Ok(mut entries) = fs::read_dir(&self.dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !STAMP.is_match(&name) {
                continue;
            }
            let Ok(when) = NaiveDateTime::parse_from_str(&name, "%Y-%m-%dT%H-%M-%S") else {
                continue;
            };
            if when.and_utc().timestamp_millis() < cutoff {
                let _ = fs::rm(entry.path(), RM_RETRY).await;
            }
        }
    }
}
