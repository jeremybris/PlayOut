//! Removal of the temp files earlier runs left behind (port of `src/main/store/tmp-sweep.ts`).

use std::collections::HashSet;
use std::fs::Metadata;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

/// Leftover temp files of PlayOut's atomic writes: `<file>.<pid>.tmp` (JsonStore and most other writers),
/// `<file>.<pid>.<n>.tmp` (a counter or random hex after the pid: achievements, emulation sync scan, recomp HTTP
/// cache) and `<file>.playout-<pid>.tmp` (PeerParty prefs). Anchored at both ends, so the live file, its `.bak`
/// copies and anything else never match.
static ORPHAN_TMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^.+?\.(?:playout-)?([0-9]+)(?:\.[0-9a-f]+)?\.tmp$").expect("valid regex")
});

/// Folders never walked: Chromium's own (they hold their own temp files) and the big media / tool trees.
static SKIPPED_DIRS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    [
        "Cache",
        "Code Cache",
        "GPUCache",
        "DawnCache",
        "DawnGraphiteCache",
        "DawnWebGPUCache",
        "GrShaderCache",
        "ShaderCache",
        "blob_storage",
        "IndexedDB",
        "Local Storage",
        "Session Storage",
        "Service Worker",
        "Shared Dictionary",
        "WebStorage",
        "Crashpad",
        "Network",
        "media",
        "Emulators",
        "tools",
        "logs",
    ]
    .iter()
    .map(|name| name.to_lowercase())
    .collect()
});

#[derive(Clone, Default)]
pub struct TmpSweepOptions {
    /// The running process's pid: its temp files may be a write in progress and are never touched.
    pub own_pid: Option<u32>,
    /// Only files last written longer ago than this (a second guard next to the pid). Default 5 minutes.
    pub min_age_ms: Option<i64>,
    /// How deep below `root` to look: 0 = `root` only. Default 2 (userData, its folders, and one more level).
    pub max_depth: Option<usize>,
    /// The clock (epoch milliseconds). Default: the system's.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

impl std::fmt::Debug for TmpSweepOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmpSweepOptions")
            .field("own_pid", &self.own_pid)
            .field("min_age_ms", &self.min_age_ms)
            .field("max_depth", &self.max_depth)
            .field("now", &self.now.as_ref().map(|_| "fn"))
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TmpSweepResult {
    pub removed: u64,
    pub bytes: u64,
}

/// The pid in an orphan temp file's name, or None when the name is not one of ours.
///
/// PORT-NOTE: a run of digits too long for a `u64` (no pid is) reads as `u64::MAX`, where JS's `Number()` gave a
/// float: either way it is no running process's pid.
pub fn orphan_tmp_pid(name: &str) -> Option<u64> {
    let captures = ORPHAN_TMP.captures(name)?;
    let digits = captures.get(1)?.as_str();
    Some(digits.parse::<u64>().unwrap_or(u64::MAX))
}

fn epoch_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => since.as_millis() as i64,
        Err(before) => -(before.duration().as_millis() as i64),
    }
}

/// The newest of a file's times (Node's mtimeMs, ctimeMs and birthtimeMs), epoch milliseconds.
fn newest_time_ms(meta: &Metadata) -> i64 {
    let mut newest = i64::MIN;
    if let Ok(modified) = meta.modified() {
        newest = newest.max(epoch_ms(modified));
    }
    // Not every file system records a creation time.
    if let Ok(created) = meta.created() {
        newest = newest.max(epoch_ms(created));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        newest = newest.max(meta.ctime() * 1000 + meta.ctime_nsec() / 1_000_000);
    }
    // Windows' change time is not in std's Metadata (stable): see change_time_ms.
    newest
}

/// Windows' change time of a file (Node's ctimeMs there), epoch milliseconds; None when it cannot be asked.
#[cfg(windows)]
fn change_time_ms(path: &Path) -> Option<i64> {
    use std::ffi::c_void;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    /// FILE_BASIC_INFO: times in 100 ns since 1601.
    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct FileBasicInfo {
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_attributes: u32,
    }
    const FILE_BASIC_INFO_CLASS: i32 = 0;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    /// 1601 to 1970.
    const EPOCH_OFFSET_MS: i64 = 11_644_473_600_000;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            information: *mut c_void,
            size: u32,
        ) -> i32;
    }

    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)
        .ok()?;
    let mut info = FileBasicInfo::default();
    // SAFETY: `file` is open for the length of the call, and `info` is a FILE_BASIC_INFO of the size given.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle().cast(),
            FILE_BASIC_INFO_CLASS,
            (&mut info as *mut FileBasicInfo).cast(),
            std::mem::size_of::<FileBasicInfo>() as u32,
        )
    };
    (ok != 0).then(|| info.change_time / 10_000 - EPOCH_OFFSET_MS)
}

struct Sweep {
    own_pid: u64,
    min_age_ms: i64,
    max_depth: usize,
    now: i64,
    result: TmpSweepResult,
}

impl Sweep {
    fn walk<'a>(
        &'a mut self,
        dir: PathBuf,
        depth: usize,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
                return;
            };
            // Listed first, as readdir does: the walk never iterates a folder it is deleting from.
            let mut listed = Vec::new();
            while let Ok(Some(entry)) = entries.next_entry().await {
                listed.push(entry);
            }
            for entry in listed {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                // Like a Dirent: the entry's own type, a link is neither a folder nor a file.
                let Ok(file_type) = entry.file_type().await else {
                    continue;
                };
                if file_type.is_dir() {
                    if depth < self.max_depth && !SKIPPED_DIRS.contains(&name.to_lowercase()) {
                        self.walk(path, depth + 1).await;
                    }
                    continue;
                }
                if !file_type.is_file() {
                    continue;
                }
                let Some(pid) = orphan_tmp_pid(&name) else {
                    continue;
                };
                if pid == self.own_pid {
                    continue;
                }
                // Locked or gone: the next start tries again.
                let Ok(meta) = tokio::fs::metadata(&path).await else {
                    continue;
                };
                // The newest of its times: a copy that keeps its source's old modified time (recomp's
                // copy_file_atomic) is still new by its creation / change time, and a copy in progress is never
                // taken for a leftover.
                #[allow(unused_mut)]
                let mut newest = newest_time_ms(&meta);
                #[cfg(windows)]
                if let Some(changed) = change_time_ms(&path) {
                    newest = newest.max(changed);
                }
                if self.now.saturating_sub(newest) < self.min_age_ms {
                    continue;
                }
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => {}
                    // `rm({ force: true })`: a file already gone counts as removed.
                    Err(err) if crate::util::fs::is_missing(&err) => {}
                    Err(_) => continue,
                }
                self.result.removed += 1;
                self.result.bytes += meta.len();
            }
        })
    }
}

/// Delete the temp files earlier runs left behind under `root`. They pile up when PlayOut is ended mid-write (one
/// per store per run, the library's up to 55 MB each); nothing ever reads them, since the rename that would have
/// made one the live file never ran. Files of the running pid and recent files are kept. Never fails.
pub async fn sweep_orphan_tmp_files(root: &Path, options: TmpSweepOptions) -> TmpSweepResult {
    let now = match &options.now {
        Some(now) => now(),
        None => epoch_ms(SystemTime::now()),
    };
    let mut sweep = Sweep {
        own_pid: u64::from(options.own_pid.unwrap_or_else(std::process::id)),
        min_age_ms: options.min_age_ms.unwrap_or(5 * 60_000),
        max_depth: options.max_depth.unwrap_or(2),
        now,
        result: TmpSweepResult::default(),
    };
    sweep.walk(root.to_path_buf(), 0).await;
    sweep.result
}
