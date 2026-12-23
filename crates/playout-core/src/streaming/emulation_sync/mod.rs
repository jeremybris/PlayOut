// <generated-mods> (keep this block; module list is generated)
#[cfg(test)]
mod channel_tests;
pub mod files;
#[cfg(test)]
mod files_tests;
pub mod plan;
#[cfg(test)]
mod plan_tests;
pub mod rules;
pub mod scan;
#[cfg(test)]
mod sync_tests;
pub mod types;
// </generated-mods>

// Keeps the Emulation folder the same on a host and its paired clients, both ways (Settings › Streaming). Only a
// client can reach the other PC (the host runs the server), so each client drives the sync with each of its hosts:
// it fetches the host's list of files, merges it with its own (plan.rs), then downloads, uploads and deletes. The
// host is the meeting point: a change one client sends reaches the others at their next pass.
//
// Nothing is replaced in place: a downloaded file is written beside its target and renamed over it, an uploaded one
// is staged in the host's Emulation folder (`uploads.playout-sync`, on the same drive) and renamed over its target
// once it is whole and checked. A copy that loses a conflict is copied to the backups first; a deleted one is moved
// there. No write goes through a junction or a short (8.3) name (files.rs real_inside).
//
// State, in `state_dir` (userData\streaming\emulation-sync, outside the Emulation folder):
// - hosts\<host>.json: per host, the files both PCs had after the last sync (the merge's base);
// - client-index.json / host-index.json: remembered hashes;
// - backups\: replaced and deleted files (30 days).

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;

use anyhow::anyhow;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use self::files::{
    date_of_ms, free_bytes_of, real_inside, system_clock, with_suffix, Backups, NowFn,
};
use self::plan::{held_keys, plan_sync, BaseEntry, HeldKeysOptions, PlanInput, SyncAction};
use self::rules::{absolute_path, clean_sync_path, sync_key, SyncScope, FOLDER_ID_FILE};
use self::scan::{
    exact_mtime_ms, scan_folder, sha1_file, write_json_atomic, HashIndex, ScanError, SyncFile,
};
use self::types::UPLOAD_CHUNK_BYTES;
use super::host_client::{CertificateMismatchError, HostRequestError};
use crate::emulation::emulation_move::utimes;
use crate::emulator_setup::download::AbortError;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::{
    error_code, read_text_if_exists, rename_retry, RenameRetryOptions, RM_RETRY,
};
use crate::util::hash::sha1_hex;
use crate::util::real_fs::promises as fs;

pub use self::rules::scope_for;
pub use self::types::{EmulationCommit, EmulationDelete, EmulationManifest, EmulationTransport};

/// Bytes free on the drive of a folder, or None when unknown.
pub type FreeBytesFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<u64>> + Send + Sync>;

#[derive(Clone)]
pub struct EmulationSyncDeps {
    pub state_dir: PathBuf,
    pub log: Logger,
    /// The clock (epoch milliseconds). Default: the system's.
    pub now: Option<NowFn>,
    /// A file written less than this long ago is still being saved: it waits for a later pass. Default 30 s.
    pub settle_ms: Option<i64>,
    pub free_bytes: Option<FreeBytesFn>,
}

/// The host refuses a sync request; `status` and `code` go back to the client as the answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SyncRefused {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl SyncRefused {
    /// `message` defaults to the code.
    pub fn new(status: u16, code: &str, message: Option<String>) -> Self {
        SyncRefused {
            status,
            code: code.to_string(),
            message: message.unwrap_or_else(|| code.to_string()),
        }
    }
}

fn refused(status: u16, code: &str) -> anyhow::Error {
    SyncRefused::new(status, code, None).into()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSummary {
    pub downloaded: i64,
    pub uploaded: i64,
    pub deleted: i64,
    /// Files both PCs changed: the newer won and the other copy went to the backups.
    pub conflicts: i64,
    /// Files left for a later pass (changed meanwhile, refused by the host).
    pub skipped: i64,
    pub failed: i64,
    /// The paths (inside the Emulation folder) this pass changed here: downloaded or deleted.
    pub changed_here: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncProgress {
    pub done: i64,
    pub total: i64,
}

pub struct SyncWithHostOptions {
    pub host_id: String,
    pub transport: Arc<dyn EmulationTransport>,
    pub root: PathBuf,
    pub scope: SyncScope,
    pub signal: Option<CancellationToken>,
    pub on_progress: Option<Arc<dyn Fn(SyncProgress) + Send + Sync>>,
}

const MAX_UPLOAD_BYTES: u64 = 256 * 1024 * 1024 * 1024;
/// Room left on the host's drive beyond the upload itself.
const SPARE_BYTES: u64 = 256 * 1024 * 1024;
/// Unfinished uploads one client may have staged on the host at a time. A client sends one file at a time, so more
/// than a few are uploads it gave up on (or a client misbehaving): starting another removes its oldest.
pub const MAX_CLIENT_UPLOADS: usize = 4;
/// Unfinished uploads older than this are removed.
const STALE_UPLOAD_MS: f64 = 24.0 * 3_600_000.0;
/// Old backups and stale uploads are looked for at most this often.
const PRUNE_MS: i64 = 3_600_000;
/// The base and hashes are written down at least this often during a pass (a stopped pass loses little).
const SAVE_MS: i64 = 15_000;
/// The host's staging folder for uploads, inside its Emulation folder (the name keeps it out of the sync).
pub const UPLOADS_FOLDER: &str = "uploads.playout-sync";
/// How long a finished host scan answers further requests (several clients at once).
const MANIFEST_REUSE_MS: i64 = 5_000;
/// Transfers failing one after another before a pass gives up (the host went away).
const MAX_TRANSFER_FAILURES: u32 = 3;

/// An upload's id, and a folder's.
static UPLOAD_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]{8,64}$").expect("static regex"));
static SHA1_HEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}$").expect("static regex"));

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BaseFile {
    version: u32,
    local_root: String,
    host_root: String,
    /// The two folders' ids (FOLDER_ID_FILE) the base belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_id: Option<String>,
    files: IndexMap<String, BaseEntry>,
}

/// A file name for an id that came from elsewhere.
fn file_id(id: &str) -> String {
    let mut hex = sha1_hex(id);
    hex.truncate(24);
    hex
}

/// The first eight characters of an id, for the log.
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn default_free_bytes() -> FreeBytesFn {
    Arc::new(|dir: &Path| {
        let dir = dir.to_path_buf();
        async move {
            crate::main_process::spawn_blocking(move || free_bytes_of(&dir))
                .await
                .ok()
                .flatten()
        }
        .boxed()
    })
}

/// The Emulation folder's id, made when it has none. The folder must exist.
pub async fn folder_id(root: impl AsRef<Path>) -> anyhow::Result<String> {
    let file = root.as_ref().join(FOLDER_ID_FILE);
    let have = read_text_if_exists(&file).await.unwrap_or_default();
    let have = have.trim();
    if UPLOAD_ID.is_match(have) {
        return Ok(have.to_string());
    }
    let id = uuid::Uuid::new_v4().to_string();
    fs::write(&file, &id).await?;
    Ok(id)
}

/// One operation per file at a time, across the host and client roles of this PC.
#[derive(Default)]
struct KeyLock {
    tails: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// The right to work on one file, until dropped.
struct KeyGuard<'a> {
    lock: &'a KeyLock,
    key: String,
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl KeyLock {
    /// Waits for whoever has the file (first come, first served).
    async fn acquire(&self, key: &str) -> KeyGuard<'_> {
        let turn = self
            .tails
            .lock()
            .entry(key.to_string())
            .or_default()
            .clone();
        KeyGuard {
            lock: self,
            key: key.to_string(),
            held: Some(turn.lock_owned().await),
        }
    }
}

impl Drop for KeyGuard<'_> {
    fn drop(&mut self) {
        self.held = None;
        let mut tails = self.lock.tails.lock();
        // Nobody else holds or waits for it (they would have a copy of their own).
        if tails
            .get(&self.key)
            .is_some_and(|turn| Arc::strong_count(turn) == 1)
        {
            tails.remove(&self.key);
        }
    }
}

struct FileStat {
    size: u64,
    mtime_ms: f64,
}

/// Size and time of a file (a link is not one).
async fn stat_file(path: &Path) -> Option<FileStat> {
    let st = fs::symlink_metadata(path).await.ok()?;
    st.is_file().then(|| FileStat {
        size: st.len(),
        mtime_ms: exact_mtime_ms(&st),
    })
}

async fn present(path: &Path) -> bool {
    fs::symlink_metadata(path).await.is_ok()
}

/// The file is still what the scan saw (same size and modified time).
async fn unchanged(path: &Path, seen: &SyncFile) -> bool {
    stat_file(path)
        .await
        .is_some_and(|st| st.size == seen.size && st.mtime_ms == seen.mtime_ms)
}

/// Gives a file its modified time (whole milliseconds, as a `Date` holds); one that cannot take it keeps its own.
async fn set_mtime(path: &Path, mtime_ms: f64) {
    if let Some(mtime) = date_of_ms(mtime_ms) {
        let _ = utimes(path, SystemTime::now(), mtime).await;
    }
}

/// Whether an error is the host refusing one file (as opposed to the connection failing).
fn host_refusal(err: &anyhow::Error) -> Option<(u16, String)> {
    err.downcast_ref::<HostRequestError>()
        .map(|e| (e.status as u16, e.code.clone()))
}

/// A call on a file of this PC failed (making its folder, backing it up, renaming, opening), whatever the reason.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct LocalFileError(io::Error);

/// Whether an error is about a file of this PC (locked, no permission, in the way), not about the transfer.
// PORT-NOTE: Node's file errors carry the `path` they are about, and that is what the TS asked for. Here the sync's
// own path calls say so (LocalFileError); for what comes out of the transport (its temp file could not be made) it is
// the system's error code: one a path call gives, and neither a socket nor a write to an open file (a full disk).
fn is_local_file_error(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<LocalFileError>().is_some() {
        return true;
    }
    err.downcast_ref::<io::Error>().is_some_and(|e| {
        // Winsock's codes: a connection the firewall refuses reads as "permission denied" too.
        if cfg!(windows) && e.raw_os_error().is_some_and(|raw| raw >= 10_000) {
            return false;
        }
        matches!(
            error_code(e),
            "EPERM"
                | "ENOENT"
                | "EACCES"
                | "EBUSY"
                | "EEXIST"
                | "EXDEV"
                | "ENOTDIR"
                | "EISDIR"
                | "ENFILE"
                | "EMFILE"
                | "EROFS"
                | "ENOTEMPTY"
                | "ENAMETOOLONG"
                | "ELOOP"
                | "UNKNOWN"
        )
    })
}

/// A host-side file error (read-only, locked by an emulator or a scanner, a file where a folder should be) refuses
/// that one file: the client goes on with the others and tries it again next pass.
///
/// The work runs on its own, so a client that hangs up half way through does not leave it half done.
async fn as_refusal<T: Send + 'static>(
    work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    let result = match crate::main_process::spawn_awaited(work).await {
        Ok(result) => result,
        Err(join) => Err(anyhow!("the work did not finish: {join}")),
    };
    result.map_err(|err| match err.downcast_ref::<io::Error>() {
        Some(e) if !error_code(e).is_empty() => {
            SyncRefused::new(409, "host-file", Some(e.to_string())).into()
        }
        _ => err,
    })
}

/// The names in a folder; none when it cannot be listed.
async fn names_in(dir: &Path) -> Vec<String> {
    crate::util::fs::list_dir(dir)
        .await
        .into_iter()
        .map(|entry| entry.name)
        .collect()
}

/// Remove a file or folder, whatever happens.
async fn remove_quietly(path: &Path) {
    let _ = fs::rm(path, RM_RETRY).await;
}

/// A scan of the host's folder, shared between everyone waiting for it.
type ManifestScan = Shared<BoxFuture<'static, Result<Arc<EmulationManifest>, Arc<anyhow::Error>>>>;

struct ManifestRun {
    id: u64,
    root: PathBuf,
    done_at: Arc<Mutex<Option<i64>>>,
    scan: ManifestScan,
}

/// The error of a shared scan, as each waiter's own (callers tell a ScanError apart).
fn shared_error(err: &Arc<anyhow::Error>) -> anyhow::Error {
    if let Some(scan) = err.downcast_ref::<ScanError>() {
        return scan.clone().into();
    }
    if let Some(raw) = err
        .downcast_ref::<io::Error>()
        .and_then(io::Error::raw_os_error)
    {
        return io::Error::from_raw_os_error(raw).into();
    }
    anyhow!("{err:#}")
}

struct Inner {
    log: Logger,
    state_dir: PathBuf,
    now: NowFn,
    settle_ms: i64,
    free_bytes: FreeBytesFn,
    lock: KeyLock,
    backups: Backups,
    host_index: HashIndex,
    client_index: HashIndex,
    last_backup_prune: Mutex<Option<i64>>,
    last_staging_prune: Mutex<HashMap<String, i64>>,
    /// The scan in progress, or the last one while it is fresh (several clients asking together share it).
    manifest_run: Mutex<Option<ManifestRun>>,
    next_run: AtomicU64,
}

fn uploads_of(root: &Path, client_id: &str) -> PathBuf {
    root.join(UPLOADS_FOLDER).join(file_id(client_id))
}

fn part_name(upload_id: &str) -> String {
    format!("{}.part", file_id(upload_id))
}

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    /// Whether an hour has gone by since `last`, which is then now.
    fn prune_due(&self, last: &mut Option<i64>) -> bool {
        let now = self.now();
        let due = last.is_none_or(|at| now - at >= PRUNE_MS);
        if due {
            *last = Some(now);
        }
        due
    }

    /// Old backups, and uploads a client never finished (in the host's folder, `root`).
    async fn prune_sometimes(&self, root: Option<&Path>) {
        let backups_due = self.prune_due(&mut self.last_backup_prune.lock());
        if backups_due {
            self.backups.prune().await;
        }
        let Some(root) = root else {
            return;
        };
        {
            let key = root.to_string_lossy().to_lowercase();
            let mut pruned = self.last_staging_prune.lock();
            let mut last = pruned.get(&key).copied();
            if !self.prune_due(&mut last) {
                return;
            }
            pruned.extend(last.map(|at| (key, at)));
        }
        let staging = root.join(UPLOADS_FOLDER);
        for client in names_in(&staging).await {
            let folder = staging.join(client);
            for name in names_in(&folder).await {
                let file = folder.join(name);
                let Ok(st) = fs::metadata(&file).await else {
                    continue;
                };
                if self.now() as f64 - exact_mtime_ms(&st) > STALE_UPLOAD_MS {
                    remove_quietly(&file).await;
                }
            }
        }
    }

    // ---- host side ----

    /// Keeps a client's unfinished uploads under MAX_CLIENT_UPLOADS, counting the one about to start: the oldest go.
    /// Answers the ones that stay, newest first.
    async fn drop_old_uploads(&self, dir: &Path, starting: &str) -> Vec<PathBuf> {
        let mut others: Vec<(PathBuf, f64)> = Vec::new();
        for name in names_in(dir).await {
            if name == starting {
                continue;
            }
            let file = dir.join(name);
            if let Ok(st) = fs::metadata(&file).await {
                others.push((file, exact_mtime_ms(&st)));
            }
        }
        others.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut kept: Vec<PathBuf> = others.into_iter().map(|(file, _)| file).collect();
        for old in kept.split_off(kept.len().min(MAX_CLIENT_UPLOADS - 1)) {
            remove_quietly(&old).await;
        }
        kept
    }

    async fn scan_for_manifest(
        &self,
        root: &Path,
        scope: &SyncScope,
    ) -> anyhow::Result<EmulationManifest> {
        let scanned = scan_folder(root, scope, &self.host_index, None).await?;
        Ok(EmulationManifest {
            root: root.to_string_lossy().into_owned(),
            folder_id: folder_id(root).await?,
            // Stamped as each answer leaves.
            now: f64::NAN,
            files: scanned.files.into_values().collect(),
            unsettled: scanned.unsettled.into_iter().collect(),
            linked: scanned.linked,
            excluded: scope.extra_excluded.clone(),
        })
    }

    /// The scan a manifest is answered from: the running or fresh one, else a new one (which goes on when whoever
    /// asked for it is gone).
    fn manifest_scan(self: &Arc<Self>, root: &Path, scope: &SyncScope) -> ManifestScan {
        let mut slot = self.manifest_run.lock();
        if let Some(run) = slot.as_ref().filter(|run| run.root == root) {
            let done_at = *run.done_at.lock();
            if done_at.is_none_or(|at| self.now() - at < MANIFEST_REUSE_MS) {
                return run.scan.clone();
            }
        }
        let id = self.next_run.fetch_add(1, Ordering::Relaxed);
        let done_at = Arc::new(Mutex::new(None));
        let task = {
            let (inner, root, scope) = (self.clone(), root.to_path_buf(), scope.clone());
            let done_at = done_at.clone();
            crate::main_process::spawn_awaited(async move {
                let pruner = (inner.clone(), root.clone());
                // TS `void pruneSometimes(root).catch(() => {})`: its failure means nothing, a panic neither.
                crate::main_process::spawn_awaited(async move {
                    pruner.0.prune_sometimes(Some(&pruner.1)).await
                });
                let result =
                    crate::main_process::caught(inner.scan_for_manifest(&root, &scope)).await;
                if result.is_ok() {
                    *done_at.lock() = Some(inner.now());
                } else {
                    let mut slot = inner.manifest_run.lock();
                    if slot.as_ref().is_some_and(|run| run.id == id) {
                        *slot = None;
                    }
                }
                result.map(Arc::new).map_err(Arc::new)
            })
        };
        let scan: ManifestScan = async move {
            task.await
                .unwrap_or_else(|join| Err(Arc::new(anyhow!("the scan did not finish: {join}"))))
        }
        .boxed()
        .shared();
        *slot = Some(ManifestRun {
            id,
            root: root.to_path_buf(),
            done_at,
            scan: scan.clone(),
        });
        scan
    }

    /// Room for the rest of the file, asked again with every piece (one cheap call per 512 KiB): the drive fills from
    /// elsewhere during a long upload, and several uploads each fitted when they began.
    async fn need_room(&self, root: &Path, left: u64) -> Result<(), SyncRefused> {
        // The staging folder is on the Emulation folder's drive: the one that must hold the file.
        match (self.free_bytes)(root).await {
            Some(free) if free < left + SPARE_BYTES => Err(SyncRefused::new(
                507,
                "no-space",
                Some(t_main("mainStreaming.emuSync.hostDriveFull", None)),
            )),
            _ => Ok(()),
        }
    }

    async fn host_upload_chunk(
        &self,
        client_id: &str,
        root: &Path,
        id: &str,
        offset: u64,
        total: u64,
        data: &[u8],
    ) -> anyhow::Result<()> {
        if !UPLOAD_ID.is_match(id) {
            return Err(refused(400, "bad-request"));
        }
        if total > MAX_UPLOAD_BYTES {
            return Err(refused(413, "too-large"));
        }
        if offset.saturating_add(data.len() as u64) > total {
            return Err(refused(400, "bad-offset"));
        }
        let left = total - offset;
        let dir = uploads_of(root, client_id);
        let name = part_name(id);
        let part = dir.join(&name);
        fs::create_dir_all(&dir).await?;
        if offset == 0 {
            // Before room is asked for: what this client left unfinished may be the very thing filling the drive. An
            // earlier try under this id goes first, then the uploads over the limit, and when that is still not
            // enough the client's other unfinished uploads, oldest first (it sends one file at a time, so at the
            // start of a new one the others were given up).
            remove_quietly(&part).await;
            let mut kept = self.drop_old_uploads(&dir, &name).await;
            while let Err(full) = self.need_room(root, left).await {
                let Some(oldest) = kept.pop() else {
                    return Err(full.into());
                };
                remove_quietly(&oldest).await;
            }
            fs::write(&part, data).await?;
            return Ok(());
        }
        if stat_file(&part).await.is_none_or(|st| st.size != offset) {
            return Err(refused(409, "bad-offset"));
        }
        if let Err(full) = self.need_room(root, left).await {
            // What was staged gives its room back: the client starts this file again at a later pass.
            remove_quietly(&part).await;
            return Err(full.into());
        }
        let mut file = fs::OpenOptions::new().append(true).open(&part).await?;
        file.write_all(data).await?;
        // tokio reports a write that failed in the background only here.
        file.flush().await?;
        Ok(())
    }

    async fn host_commit(
        &self,
        client_id: &str,
        root: &Path,
        scope: &SyncScope,
        c: &EmulationCommit,
    ) -> anyhow::Result<()> {
        let clean = clean_sync_path(&c.path, scope)
            .filter(|_| UPLOAD_ID.is_match(&c.id) && SHA1_HEX.is_match(&c.hash))
            .ok_or_else(|| refused(400, "bad-request"))?;
        let part = uploads_of(root, client_id).join(part_name(&c.id));
        let result = self.take_upload(root, &clean, &part, c).await;
        if result.is_ok() {
            *self.manifest_run.lock() = None;
        }
        remove_quietly(&part).await;
        result
    }

    /// A staged upload, whole and checked, put in its place.
    async fn take_upload(
        &self,
        root: &Path,
        clean: &str,
        part: &Path,
        c: &EmulationCommit,
    ) -> anyhow::Result<()> {
        let whole = stat_file(part).await.is_some_and(|st| st.size == c.size)
            && sha1_file(part, None).await? == c.hash;
        if !whole {
            return Err(refused(409, "incomplete"));
        }
        let target = absolute_path(root, clean);
        let key = sync_key(clean);
        let _turn = self.lock.acquire(&key).await;
        if !real_inside(root, clean).await {
            return Err(refused(409, "linked"));
        }
        let current = match fs::symlink_metadata(&target).await {
            Ok(there) if !there.is_file() => return Err(refused(409, "changed")),
            Ok(_) => Some(sha1_file(&target, None).await?),
            Err(_) => None,
        };
        if current != c.expect {
            return Err(refused(409, "changed"));
        }
        if let Some(current) = current.filter(|_| c.backup == Some(true)) {
            self.backups.copy(&target, clean, &current).await?;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).await?;
        }
        // One step: the old copy stays whole until the new one takes its place.
        rename_retry(part, &target, RenameRetryOptions::default()).await?;
        set_mtime(&target, c.mtime_ms.min(self.now() as f64)).await;
        if let Some(after) = stat_file(&target).await {
            self.host_index.use_(root).await;
            self.host_index
                .set(&key, after.size, after.mtime_ms, &c.hash);
            self.host_index.save_if_due(None).await;
        }
        Ok(())
    }

    async fn host_remove(
        &self,
        client_id: &str,
        root: &Path,
        scope: &SyncScope,
        d: &EmulationDelete,
    ) -> anyhow::Result<()> {
        let clean = clean_sync_path(&d.path, scope)
            .filter(|_| SHA1_HEX.is_match(&d.expect))
            .ok_or_else(|| refused(400, "bad-request"))?;
        let target = absolute_path(root, &clean);
        {
            let _turn = self.lock.acquire(&sync_key(&clean)).await;
            if stat_file(&target).await.is_some() {
                if !real_inside(root, &clean).await {
                    return Err(refused(409, "linked"));
                }
                if sha1_file(&target, None).await? != d.expect {
                    return Err(refused(409, "changed"));
                }
                self.backups.keep(&target, &clean).await?;
                self.log.info(format!(
                    "Emulation sync: {clean} deleted (as on {})",
                    short_id(client_id)
                ));
            }
        }
        *self.manifest_run.lock() = None;
        Ok(())
    }

    // ---- client side ----

    fn base_file(&self, host_id: &str) -> PathBuf {
        self.state_dir
            .join("hosts")
            .join(format!("{}.json", file_id(host_id)))
    }

    async fn load_base(&self, host_id: &str) -> Option<BaseFile> {
        let text = read_text_if_exists(self.base_file(host_id)).await?;
        serde_json::from_str::<BaseFile>(&text)
            .ok()
            .filter(|data| data.version == 1)
    }

    async fn sync_with_host(
        self: &Arc<Self>,
        o: SyncWithHostOptions,
    ) -> anyhow::Result<SyncSummary> {
        let signal = o.signal.as_ref();
        let (root, scope) = (o.root.as_path(), &o.scope);
        {
            let inner = self.clone();
            crate::main_process::spawn_awaited(async move { inner.prune_sometimes(None).await });
        }
        let manifest = o.transport.manifest(signal).await?;
        // The host stamps its clock as the answer leaves; the answer is small next to a scan, so arrival is the moment.
        let skew_ms = if manifest.now.is_finite() {
            manifest.now - self.now() as f64
        } else {
            0.0
        };
        let mut remote: IndexMap<String, SyncFile> = IndexMap::new();
        for f in &manifest.files {
            let Some(clean) = clean_sync_path(&f.path, scope) else {
                continue;
            };
            if f.mtime_ms.is_finite() && SHA1_HEX.is_match(&f.hash) {
                remote.insert(
                    sync_key(&clean),
                    SyncFile {
                        path: clean,
                        ..f.clone()
                    },
                );
            }
        }
        let scanned = scan_folder(root, scope, &self.client_index, signal).await?;
        let local = scanned.files;

        let local_id = folder_id(root).await?;
        let local_root = root.to_string_lossy().into_owned();
        // Another folder on either side than the base was made with (moved, new, emptied, another drive): merge again
        // from scratch instead of reading the difference as deletions.
        let base_files = match self.load_base(&o.host_id).await {
            Some(stored)
                if !manifest.folder_id.is_empty()
                    && stored.local_root.to_lowercase() == local_root.to_lowercase()
                    && stored.host_root.to_lowercase() == manifest.root.to_lowercase()
                    && stored.local_id.as_ref() == Some(&local_id)
                    && stored.host_id.as_ref() == Some(&manifest.folder_id) =>
            {
                stored.files
            }
            Some(stored) if !stored.files.is_empty() => {
                self.log.info(format!(
                    "Emulation sync with {}: a folder changed; merging both again",
                    short_id(&o.host_id)
                ));
                IndexMap::new()
            }
            _ => IndexMap::new(),
        };
        let keys = |list: &[String]| -> Vec<String> { list.iter().map(|p| sync_key(p)).collect() };
        let mut unsettled: Vec<String> = scanned.unsettled.into_iter().collect();
        unsettled.extend(keys(&manifest.unsettled));
        let hold = held_keys(HeldKeysOptions {
            local: &local,
            remote: &remote,
            local_now: self.now() as f64,
            remote_now: manifest.now,
            settle_ms: self.settle_ms as f64,
            unsettled,
        });
        let mut hold_under = scanned.linked;
        hold_under.extend(keys(&manifest.linked));
        hold_under.extend(keys(&manifest.excluded));
        let actions = plan_sync(&PlanInput {
            local: &local,
            remote: &remote,
            base: &base_files,
            hold: &hold,
            hold_under: &hold_under,
            skew_ms,
        });
        let mut pass = Pass {
            inner: self,
            transport: &*o.transport,
            root,
            signal,
            host_id: &o.host_id,
            skew_ms,
            base: BaseFile {
                version: 1,
                local_root,
                host_root: manifest.root,
                local_id: Some(local_id),
                host_id: Some(manifest.folder_id),
                files: base_files,
            },
            summary: SyncSummary::default(),
            last_save: self.now(),
        };
        let result = pass.run_all(&actions, o.on_progress.as_deref()).await;
        if let Err(err) = pass.save().await {
            self.log
                .warn_with("Emulation sync: base not saved", format!("{err:#}"));
        }
        result.map(|()| pass.summary)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Done,
    Skipped,
}

/// One pass with one host: what its steps share.
struct Pass<'a> {
    inner: &'a Inner,
    transport: &'a dyn EmulationTransport,
    root: &'a Path,
    signal: Option<&'a CancellationToken>,
    host_id: &'a str,
    skew_ms: f64,
    base: BaseFile,
    summary: SyncSummary,
    last_save: i64,
}

impl Pass<'_> {
    fn aborted(&self) -> bool {
        self.signal.is_some_and(CancellationToken::is_cancelled)
    }

    async fn save(&mut self) -> anyhow::Result<()> {
        self.last_save = self.inner.now();
        write_json_atomic(self.inner.base_file(self.host_id), &self.base).await?;
        let _ = self.inner.client_index.save().await;
        Ok(())
    }

    async fn run_all(
        &mut self,
        actions: &[SyncAction],
        on_progress: Option<&(dyn Fn(SyncProgress) + Send + Sync)>,
    ) -> anyhow::Result<()> {
        let is_work = |a: &SyncAction| !matches!(a, SyncAction::Record { .. });
        let mut progress = SyncProgress {
            done: 0,
            total: actions.iter().filter(|a| is_work(a)).count() as i64,
        };
        let report = |p: SyncProgress| {
            if let Some(on_progress) = on_progress {
                on_progress(p);
            }
        };
        report(progress);
        let mut transfer_failures = 0;
        for a in actions {
            if self.aborted() {
                return Err(AbortError.into());
            }
            match self.run(a).await {
                Ok(outcome) => {
                    if outcome == Outcome::Skipped {
                        self.summary.skipped += 1;
                    }
                    transfer_failures = 0;
                }
                Err(err) => self.failed(a.key(), err, &mut transfer_failures)?,
            }
            if is_work(a) {
                progress.done += 1;
                report(progress);
            }
            if self.inner.now() - self.last_save >= SAVE_MS {
                self.save().await?;
            }
        }
        Ok(())
    }

    /// What one file's error means for the pass: counted (the others go on), or the end of it (`Err`).
    fn failed(
        &mut self,
        key: &str,
        err: anyhow::Error,
        transfer_failures: &mut u32,
    ) -> anyhow::Result<()> {
        if self.aborted() {
            return Err(err);
        }
        let log = &self.inner.log;
        let refusal = host_refusal(&err);
        match refusal {
            // The host refused this one file (it changed there meanwhile, no room): the next pass decides again.
            Some((400 | 404 | 409 | 413 | 507, code)) => {
                self.summary.skipped += 1;
                log.debug(format!("Emulation sync: {key} not synced ({code})"));
            }
            // A file of this PC (locked, no permission): count it and go on.
            None if is_local_file_error(&err) => {
                self.summary.failed += 1;
                log.warn(format!("Emulation sync: {key} failed: {err}"));
            }
            // The host's sign-in, the sync turned off there, its folder unreadable: the pass ends.
            Some((status, _)) if status != 429 && (status < 500 || status == 503) => {
                return Err(err)
            }
            // This file's transfer failed (a dropped connection, a stream cut short, the host busy reading it): the
            // others go on, this one is tried again next pass. Several in a row: the host is gone, the pass ends.
            _ => {
                *transfer_failures += 1;
                if *transfer_failures >= MAX_TRANSFER_FAILURES
                    || err.downcast_ref::<CertificateMismatchError>().is_some()
                {
                    return Err(err);
                }
                self.summary.failed += 1;
                log.warn(format!("Emulation sync: {key} not transferred: {err}"));
            }
        }
        Ok(())
    }

    async fn run(&mut self, a: &SyncAction) -> anyhow::Result<Outcome> {
        match a {
            SyncAction::Record { key, entry } => {
                match entry {
                    Some(entry) => {
                        self.base.files.insert(key.clone(), entry.clone());
                    }
                    None => {
                        self.base.files.shift_remove(key);
                    }
                }
                Ok(Outcome::Done)
            }
            SyncAction::Download {
                key,
                remote,
                backup_local,
                local,
            } => {
                let rel = local.as_ref().map_or(&remote.path, |l| &l.path);
                if !real_inside(self.root, rel).await {
                    return Ok(Outcome::Skipped); // a junction or link on the way here
                }
                let dest = absolute_path(self.root, rel);
                let tmp = with_suffix(&dest, ".playout-sync");
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).await.map_err(LocalFileError)?;
                }
                let result = self
                    .download(key, remote, *backup_local, local.as_ref(), rel, &dest, &tmp)
                    .await;
                remove_quietly(&tmp).await;
                result
            }
            SyncAction::Upload {
                key,
                local,
                expect,
                backup_remote,
            } => self.upload(key, local, expect, *backup_remote).await,
            SyncAction::DeleteLocal { key, local } => {
                let file = absolute_path(self.root, &local.path);
                let _turn = self.inner.lock.acquire(key).await;
                if !unchanged(&file, local).await || !real_inside(self.root, &local.path).await {
                    return Ok(Outcome::Skipped);
                }
                self.inner
                    .backups
                    .keep(&file, &local.path)
                    .await
                    .map_err(LocalFileError)?;
                self.base.files.shift_remove(key);
                self.summary.deleted += 1;
                self.summary.changed_here.push(local.path.clone());
                Ok(Outcome::Done)
            }
            SyncAction::DeleteRemote { key, remote } => {
                // Under the file's lock, like every other change: nothing on this PC (a download from another host, an
                // upload another client commits here) puts the file back between the check and the host's delete.
                let _turn = self.inner.lock.acquire(key).await;
                // Still gone here? (It may have come back since the scan.)
                if present(&absolute_path(self.root, &remote.path)).await {
                    return Ok(Outcome::Skipped);
                }
                let request = EmulationDelete {
                    path: remote.path.clone(),
                    expect: remote.hash.clone(),
                };
                self.transport.remove(&request, self.signal).await?;
                self.base.files.shift_remove(key);
                self.summary.deleted += 1;
                Ok(Outcome::Done)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download(
        &mut self,
        key: &str,
        remote: &SyncFile,
        backup_local: bool,
        local: Option<&SyncFile>,
        rel: &str,
        dest: &Path,
        tmp: &Path,
    ) -> anyhow::Result<Outcome> {
        self.transport
            .download(&remote.path, tmp, self.signal)
            .await?;
        if sha1_file(tmp, None).await? != remote.hash {
            return Ok(Outcome::Skipped); // the host's copy changed meanwhile
        }
        let _turn = self.inner.lock.acquire(key).await;
        let as_seen = match local {
            Some(local) => unchanged(dest, local).await,
            None => !present(dest).await,
        };
        if !as_seen {
            return Ok(Outcome::Skipped); // changed here meanwhile: the next pass decides again
        }
        if let Some(local) = local.filter(|_| backup_local) {
            self.inner
                .backups
                .copy(dest, rel, &local.hash)
                .await
                .map_err(LocalFileError)?;
        }
        // One step: this PC's copy stays whole until the new one takes its place.
        rename_retry(tmp, dest, RenameRetryOptions::default())
            .await
            .map_err(LocalFileError)?;
        let mtime = (remote.mtime_ms - self.skew_ms).min(self.inner.now() as f64);
        set_mtime(dest, mtime).await;
        if let Some(st) = stat_file(dest).await {
            self.inner
                .client_index
                .set(key, st.size, st.mtime_ms, &remote.hash);
        }
        self.base.files.insert(
            key.to_string(),
            BaseEntry {
                path: rel.to_string(),
                hash: remote.hash.clone(),
            },
        );
        self.summary.downloaded += 1;
        self.summary.changed_here.push(rel.to_string());
        if backup_local {
            self.summary.conflicts += 1;
        }
        Ok(Outcome::Done)
    }

    async fn upload(
        &mut self,
        key: &str,
        local: &SyncFile,
        expect: &Option<String>,
        backup_remote: bool,
    ) -> anyhow::Result<Outcome> {
        let src = absolute_path(self.root, &local.path);
        let id = uuid::Uuid::new_v4().to_string();
        let mut hash = Sha1::new();
        {
            let mut file = fs::File::open(&src).await.map_err(LocalFileError)?;
            let mut buf = vec![0u8; local.size.clamp(1, UPLOAD_CHUNK_BYTES as u64) as usize];
            let mut offset = 0u64;
            loop {
                let want = (local.size - offset).min(buf.len() as u64) as usize;
                // A read that fails counts as a failed transfer, not as a locked file (Node's read errors name no
                // path): hence the text only.
                let read = file
                    .read(&mut buf[..want])
                    .await
                    .map_err(|err| anyhow!("{err}"))?;
                if read == 0 && offset < local.size {
                    return Ok(Outcome::Skipped); // shrank meanwhile
                }
                let chunk = &buf[..read];
                hash.update(chunk);
                self.transport
                    .upload_chunk(&id, offset, local.size, chunk, self.signal)
                    .await?;
                offset += read as u64;
                if offset >= local.size {
                    break;
                }
            }
        }
        let digest = hex::encode(hash.finalize());
        if digest != local.hash || !unchanged(&src, local).await {
            return Ok(Outcome::Skipped);
        }
        let commit = EmulationCommit {
            id,
            path: local.path.clone(),
            size: local.size,
            hash: digest.clone(),
            mtime_ms: local.mtime_ms + self.skew_ms,
            expect: expect.clone(),
            backup: backup_remote.then_some(true),
        };
        self.transport.commit(&commit, self.signal).await?;
        self.base.files.insert(
            key.to_string(),
            BaseEntry {
                path: local.path.clone(),
                hash: digest,
            },
        );
        self.summary.uploaded += 1;
        if backup_remote {
            self.summary.conflicts += 1;
        }
        Ok(Outcome::Done)
    }
}

/// The host's side of the sync: what the host service answers its clients with.
#[derive(Clone)]
pub struct EmulationSyncHost {
    inner: Arc<Inner>,
}

impl EmulationSyncHost {
    pub async fn manifest(
        &self,
        root: impl AsRef<Path>,
        scope: &SyncScope,
    ) -> anyhow::Result<EmulationManifest> {
        let scan = self.inner.manifest_scan(root.as_ref(), scope);
        let scanned = scan.await.map_err(|err| shared_error(&err))?;
        // The clock is read as the answer leaves (not when a shared scan started): the client compares it with its own.
        Ok(EmulationManifest {
            now: self.inner.now() as f64,
            ..(*scanned).clone()
        })
    }

    /// The absolute path of a file the client may download, or None.
    pub async fn file(
        &self,
        root: impl AsRef<Path>,
        scope: &SyncScope,
        path: &str,
    ) -> Option<PathBuf> {
        let clean = clean_sync_path(path, scope)?;
        let abs = absolute_path(&root, &clean);
        (stat_file(&abs).await.is_some() && real_inside(&root, &clean).await).then_some(abs)
    }

    /// One piece of an upload. (The host service refuses an offset or total that is no whole number.)
    pub async fn upload_chunk(
        &self,
        client_id: &str,
        root: impl AsRef<Path>,
        id: &str,
        offset: u64,
        total: u64,
        data: &[u8],
    ) -> anyhow::Result<()> {
        let inner = self.inner.clone();
        let (client_id, root) = (client_id.to_string(), root.as_ref().to_path_buf());
        let (id, data) = (id.to_string(), data.to_vec());
        as_refusal(async move {
            inner
                .host_upload_chunk(&client_id, &root, &id, offset, total, &data)
                .await
        })
        .await
    }

    pub async fn commit(
        &self,
        client_id: &str,
        root: impl AsRef<Path>,
        scope: &SyncScope,
        commit: &EmulationCommit,
    ) -> anyhow::Result<()> {
        let inner = self.inner.clone();
        let (client_id, root) = (client_id.to_string(), root.as_ref().to_path_buf());
        let (scope, commit) = (scope.clone(), commit.clone());
        as_refusal(async move { inner.host_commit(&client_id, &root, &scope, &commit).await }).await
    }

    pub async fn remove(
        &self,
        client_id: &str,
        root: impl AsRef<Path>,
        scope: &SyncScope,
        request: &EmulationDelete,
    ) -> anyhow::Result<()> {
        let inner = self.inner.clone();
        let (client_id, root) = (client_id.to_string(), root.as_ref().to_path_buf());
        let (scope, request) = (scope.clone(), request.clone());
        as_refusal(async move { inner.host_remove(&client_id, &root, &scope, &request).await })
            .await
    }

    /// A client was unpaired: its unfinished uploads go.
    pub async fn forget_client(&self, client_id: &str, root: impl AsRef<Path>) {
        remove_quietly(&uploads_of(root.as_ref(), client_id)).await;
    }
}

#[derive(Clone)]
pub struct EmulationSync {
    pub host: EmulationSyncHost,
    inner: Arc<Inner>,
}

impl EmulationSync {
    /// One pass with one host. Fails when the pass cannot run (host unreachable, folder unreadable).
    pub async fn sync_with_host(
        &self,
        options: SyncWithHostOptions,
    ) -> anyhow::Result<SyncSummary> {
        self.inner.sync_with_host(options).await
    }

    /// A host was unpaired: what this PC remembered of it goes.
    pub async fn forget_host(&self, host_id: &str) {
        remove_quietly(&self.inner.base_file(host_id)).await;
    }
}

pub fn create_emulation_sync(deps: EmulationSyncDeps) -> EmulationSync {
    let now = deps.now.unwrap_or_else(system_clock);
    let state_dir = deps.state_dir;
    let inner = Arc::new(Inner {
        log: deps.log,
        settle_ms: deps.settle_ms.unwrap_or(30_000),
        free_bytes: deps.free_bytes.unwrap_or_else(default_free_bytes),
        lock: KeyLock::default(),
        backups: Backups::new(state_dir.join("backups"), Some(now.clone())),
        host_index: HashIndex::new(state_dir.join("host-index.json"), Some(now.clone())),
        client_index: HashIndex::new(state_dir.join("client-index.json"), Some(now.clone())),
        last_backup_prune: Mutex::new(None),
        last_staging_prune: Mutex::new(HashMap::new()),
        manifest_run: Mutex::new(None),
        next_run: AtomicU64::new(1),
        state_dir,
        now,
    });
    EmulationSync {
        host: EmulationSyncHost {
            inner: inner.clone(),
        },
        inner,
    }
}
