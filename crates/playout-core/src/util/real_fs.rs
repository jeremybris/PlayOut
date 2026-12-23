//! The file system for folders PlayOut does not own: game, recompilation, emulator and save folders (port of
//! `src/main/util/real-fs.ts`).
//!
//! In the TypeScript this module was Electron's unpatched copy of `fs` ('original-fs'): Electron patches Node's `fs`
//! so that a path through a file named *.asar is read as an Electron archive (it stats as an empty folder, stays
//! open for the rest of the session, cannot be written, and a folder holding one cannot be removed), and Electron
//! and NW.js games ship app.asar files. Rust reads the disk as it is, so there is nothing to work around: the
//! re-exports below are the plain file system, and what remains of this module is its own logic, removals that are
//! bounded in time ([`remove_tree`], [`wait_for_removal`], [`with_timeout`]) and Node's retrying `rm` ([`rm`]).
// NOT-PORTED: Electron's asar-patched `fs` (and so the difference between it and 'original-fs'): see
// notes/not-ported/core_util_1.md.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;

use super::fs::{error_code, is_missing};
use super::paths::resolve;

pub use super::fs::{Dirent, Stats, StatsExt};

/// `fs.promises`: the async file calls (tokio's), plus Node's `rm`.
pub mod promises {
    pub use super::{rm, RmOptions};
    pub use tokio::fs::*;
}

/// `fs.createReadStream(path)`: the file, opened for reading.
pub async fn create_read_stream(path: impl AsRef<Path>) -> io::Result<tokio::fs::File> {
    tokio::fs::File::open(path.as_ref()).await
}

/// `fs.createWriteStream(path)`: the file, created or emptied, opened for writing.
pub async fn create_write_stream(path: impl AsRef<Path>) -> io::Result<tokio::fs::File> {
    tokio::fs::File::create(path.as_ref()).await
}

/// `fs.existsSync` (what counts as there: see [`path_exists`](super::fs::path_exists)).
pub fn exists_sync(path: impl AsRef<Path>) -> bool {
    if cfg!(windows) {
        path.as_ref().symlink_metadata().is_ok()
    } else {
        path.as_ref().exists()
    }
}

/// `fs.mkdirSync(path, { recursive: true })`.
pub fn mkdir_sync(path: impl AsRef<Path>) -> io::Result<()> {
    std::fs::create_dir_all(path.as_ref())
}

/// `fs.readFileSync(path)`.
pub fn read_file_sync(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    std::fs::read(path.as_ref())
}

/// `fs.writeFileSync(path, data)`.
pub fn write_file_sync(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
    std::fs::write(path.as_ref(), data.as_ref())
}

// PORT-NOTE: `constants` (fs.constants: COPYFILE_EXCL, R_OK, ...) has no counterpart: the Rust file calls take typed
// options (`OpenOptions::create_new`, ...) where the TypeScript passed these flags.

/// `work`, failing with `on_timeout()` when it has not settled after `ms`.
///
/// PORT-NOTE: a JS promise goes on after the race is lost; a Rust future that is dropped stops. Work that must go
/// on (a removal) has to be a spawned task whose handle is what is passed here, as [`remove_tree`] does.
pub async fn with_timeout<T>(
    work: impl Future<Output = anyhow::Result<T>>,
    ms: u64,
    on_timeout: impl FnOnce() -> anyhow::Error,
) -> anyhow::Result<T> {
    match tokio::time::timeout(Duration::from_millis(ms), work).await {
        Ok(result) => result,
        Err(_) => Err(on_timeout()),
    }
}

/// Node's `fs.rm` options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RmOptions {
    /// Remove a folder and everything in it (without it, a folder is an error).
    pub recursive: bool,
    /// A missing path is no error.
    pub force: bool,
    /// How many more times a removal that fails with EBUSY, EMFILE, ENFILE, ENOTEMPTY or EPERM is tried.
    pub max_retries: u32,
    /// Milliseconds between tries (times the number of the try: a linear backoff, as Node's).
    pub retry_delay: u64,
}

/// Node's retrying recursive rm (the same options as `util::fs::RM_RETRY`).
pub(crate) const RM_TREE: RmOptions = RmOptions {
    recursive: true,
    force: true,
    max_retries: 5,
    retry_delay: 200,
};

const RM_RETRY_CODES: [&str; 5] = ["EBUSY", "EMFILE", "ENFILE", "ENOTEMPTY", "EPERM"];

/// Takes the read-only mark off a folder and everything in it (links are not followed); what cannot be changed is left
/// for the removal to fail on.
#[cfg(windows)]
fn clear_read_only(path: &Path, meta: &std::fs::Metadata) {
    if meta.file_type().is_symlink() {
        return;
    }
    let mut permissions = meta.permissions();
    if permissions.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(path, permissions);
    }
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            // `DirEntry::metadata` is the entry's own, a link's too.
            if let Ok(meta) = entry.metadata() {
                clear_read_only(&entry.path(), &meta);
            }
        }
    }
}

fn remove_blocking(path: &Path, options: RmOptions) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if is_missing(&err) && options.force => return Ok(()),
        Err(err) => return Err(err),
    };
    let result = if meta.is_dir() {
        if !options.recursive {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!(
                    "Path is a directory: rm returned EISDIR (is a directory) {}",
                    path.display()
                ),
            ));
        }
        match std::fs::remove_dir_all(path) {
            // As for a single file below: Node removes read-only files and folders on any drive.
            #[cfg(windows)]
            Err(err) if error_code(&err) == "EPERM" => {
                clear_read_only(path, &meta);
                std::fs::remove_dir_all(path)
            }
            other => other,
        }
    } else {
        match std::fs::remove_file(path) {
            // A link to a folder (a junction, a directory symlink) is removed as a folder on Windows.
            Err(_) if cfg!(windows) && meta.file_type().is_symlink() => std::fs::remove_dir(path),
            // Node's rm makes a read-only file writable and tries once more. Rust's own way past the read-only mark
            // needs a POSIX delete, which FAT and exFAT drives do not have.
            #[cfg(windows)]
            Err(err) if meta.permissions().readonly() && error_code(&err) == "EPERM" => {
                let mut permissions = meta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                permissions.set_readonly(false);
                match std::fs::set_permissions(path, permissions) {
                    Ok(()) => std::fs::remove_file(path),
                    Err(_) => Err(err),
                }
            }
            other => other,
        }
    };
    match result {
        // Gone meanwhile (another removal, or the retry of one that half succeeded).
        Err(err) if is_missing(&err) => Ok(()),
        other => other,
    }
}

/// Node's `fs.promises.rm(path, options)`: removes a file or (with `recursive`) a folder, riding out short locks
/// with `max_retries` tries `retry_delay` apart.
pub async fn rm(path: impl AsRef<Path>, options: RmOptions) -> io::Result<()> {
    let path = path.as_ref().to_path_buf();
    let mut retries: u32 = 0;
    loop {
        let target = path.clone();
        let result = crate::main_process::spawn_blocking(move || remove_blocking(&target, options))
            .await
            .unwrap_or_else(|join| Err(io::Error::other(join.to_string())));
        match result {
            Ok(()) => return Ok(()),
            Err(err) => {
                if retries >= options.max_retries || !RM_RETRY_CODES.contains(&error_code(&err)) {
                    return Err(err);
                }
                retries += 1;
                let delay = options.retry_delay.saturating_mul(u64::from(retries));
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        }
    }
}

/// A removal's outcome, shareable between everyone waiting for it.
type Removal = Shared<BoxFuture<'static, Result<(), Arc<io::Error>>>>;

/// Removals still running, by folder: one that timed out goes on, and nothing may be put in its folder meanwhile.
static PENDING_REMOVALS: LazyLock<Mutex<HashMap<String, (u64, Removal)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_REMOVAL: AtomicU64 = AtomicU64::new(1);

fn removal_key(path: &Path) -> String {
    let resolved = resolve(path).to_string_lossy().into_owned();
    if cfg!(windows) {
        resolved.to_lowercase()
    } else {
        resolved
    }
}

/// The error of a shared removal, as each waiter's own.
fn removal_error(err: &io::Error) -> anyhow::Error {
    match err.raw_os_error() {
        Some(raw) => io::Error::from_raw_os_error(raw).into(),
        None => io::Error::new(err.kind(), err.to_string()).into(),
    }
}

/// Removes a folder or file (missing is fine). One that is not gone after `timeout_ms` (a file in it held open: the
/// removal then retries for as long as the file stays open) fails with `on_timeout()` instead of holding its caller
/// up. The removal itself is not cancelled and goes on: a later `remove_tree` or [`wait_for_removal`] of the same
/// path waits for that one (bounded the same way) rather than starting a second removal beside files being put back
/// in its place.
pub async fn remove_tree(
    path: impl AsRef<Path>,
    timeout_ms: u64,
    on_timeout: impl FnOnce() -> anyhow::Error,
) -> anyhow::Result<()> {
    remove_tree_with(path, timeout_ms, on_timeout, |path| {
        rm(path, RM_TREE).boxed()
    })
    .await
}

/// [`remove_tree`] with the removal itself given (the seam the TypeScript tests had by spying on `fs.rm`).
pub(crate) async fn remove_tree_with(
    path: impl AsRef<Path>,
    timeout_ms: u64,
    on_timeout: impl FnOnce() -> anyhow::Error,
    remove: impl FnOnce(PathBuf) -> BoxFuture<'static, io::Result<()>>,
) -> anyhow::Result<()> {
    let path = path.as_ref();
    let key = removal_key(path);
    let removal = {
        let mut pending = PENDING_REMOVALS.lock();
        match pending.get(&key) {
            Some((_, running)) => running.clone(),
            None => {
                let id = NEXT_REMOVAL.fetch_add(1, Ordering::Relaxed);
                let work = remove(path.to_path_buf());
                let task_key = key.clone();
                // Spawned: it goes on when its first caller has timed out and gone.
                let task = crate::main_process::spawn_awaited(async move {
                    let forget = || {
                        let mut pending = PENDING_REMOVALS.lock();
                        if pending
                            .get(&task_key)
                            .is_some_and(|(running, _)| *running == id)
                        {
                            pending.remove(&task_key);
                        }
                    };
                    crate::main_process::finally(work, forget).await
                });
                let started: Removal = async move {
                    match task.await {
                        Ok(result) => result.map_err(Arc::new),
                        Err(join) => Err(Arc::new(io::Error::other(join.to_string()))),
                    }
                }
                .boxed()
                .shared();
                pending.insert(key, (id, started.clone()));
                started
            }
        }
    };
    with_timeout(
        async move { removal.await.map_err(|err| removal_error(&err)) },
        timeout_ms,
        on_timeout,
    )
    .await
}

/// Waits for a removal of `path` (or of a folder holding it) that is still running; at once when there is none.
pub async fn wait_for_removal(
    path: impl AsRef<Path>,
    timeout_ms: u64,
    on_timeout: impl Fn() -> anyhow::Error,
) -> anyhow::Result<()> {
    let key = removal_key(path.as_ref());
    let running: Vec<Removal> = PENDING_REMOVALS
        .lock()
        .iter()
        .filter(|(k, _)| {
            **k == key
                || key.starts_with(&if k.ends_with(MAIN_SEPARATOR) {
                    (*k).clone()
                } else {
                    format!("{k}{MAIN_SEPARATOR}")
                })
        })
        .map(|(_, (_, removal))| removal.clone())
        .collect();
    for removal in running {
        with_timeout(
            async move {
                // How the removal ended does not matter here, only that it has.
                let _ = removal.await;
                Ok(())
            },
            timeout_ms,
            &on_timeout,
        )
        .await?;
    }
    Ok(())
}
