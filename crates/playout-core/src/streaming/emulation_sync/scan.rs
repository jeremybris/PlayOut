//! The Emulation folder as the sync sees it: every file not excluded, with its size, modified time and SHA-1. Hashing
//! is the slow part, so hashes are kept in an index file and reused while a file's size and modified time stay the
//! same. A folder that cannot be listed stops the scan (ScanError): read as empty, it would look like everything in it
//! was deleted. Links (junctions, symbolic links, and the reparse points Windows reports as links, such as cloud
//! placeholders) are never followed: they are reported, and the sync leaves everything at and under them alone.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::translate_vars;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};
use tokio_util::sync::CancellationToken;

use super::files::{system_clock, NowFn};
use super::rules::{absolute_path, is_excluded, sync_key, SyncScope};
use super::types::js_number;
use crate::emulator_setup::download::AbortError;
use crate::i18n::t_main;
use crate::services::held_files::is_held_dir_name;
use crate::util::fs::{read_json, rename_retry, RenameRetryOptions};
use crate::util::real_fs::promises as fs;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SyncFile {
    /// Relative path, forward slashes, as on disk.
    pub path: String,
    pub size: u64,
    /// Modified time, ms, at full precision.
    #[serde(serialize_with = "js_number")]
    pub mtime_ms: f64,
    /// SHA-1, hex.
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ScanError {
    pub message: String,
}

impl ScanError {
    pub fn new(message: impl Into<String>) -> Self {
        ScanError {
            message: message.into(),
        }
    }
}

/// Far more files than any Emulation folder outside roms holds (and its list still fits what a host may send); past it
/// the sync stops rather than run for hours.
pub const MAX_SYNC_FILES: usize = 100_000;
/// While hashing, the remembered hashes are written down this often (a stopped scan keeps its work).
const INDEX_SAVE_MS: i64 = 15_000;

/// A listed file, before its hash is known.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub path: String,
    pub size: u64,
    pub mtime_ms: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub files: IndexMap<String, Listed>,
    /// Keys of links (and so of everything under them).
    pub linked: Vec<String>,
}

/// `stats.mtimeMs` as Node computes it (seconds and nanoseconds apart), so a time of whole milliseconds reads back
/// exactly: the sync cuts times to whole milliseconds when it sets them, and a rounded one would move a file's time
/// back a little with every copy.
pub(crate) fn exact_mtime_ms(st: &std::fs::Metadata) -> f64 {
    let ms = |d: std::time::Duration| {
        d.as_secs() as f64 * 1000.0 + f64::from(d.subsec_nanos()) / 1_000_000.0
    };
    match st.modified().map(|t| t.duration_since(UNIX_EPOCH)) {
        Ok(Ok(after)) => ms(after),
        Ok(Err(before)) => -ms(before.duration()),
        Err(_) => 0.0,
    }
}

/// Every file under `root` (not excluded, no links), by sync key. Fails with ScanError when a folder cannot be read.
pub async fn list_tree(root: impl AsRef<Path>, scope: &SyncScope) -> Result<Tree, ScanError> {
    let (root, scope) = (root.as_ref().to_path_buf(), scope.clone());
    // One job for the whole walk: a hop to another thread per entry would take longer than the entry.
    crate::main_process::spawn_blocking(move || list_tree_blocking(&root, &scope))
        .await
        .unwrap_or_else(|join| Err(ScanError::new(join.to_string())))
}

fn list_tree_blocking(root: &Path, scope: &SyncScope) -> Result<Tree, ScanError> {
    if !std::fs::metadata(root).is_ok_and(|st| st.is_dir()) {
        return Err(ScanError::new(t_main(
            "mainStreaming.emuSync.folderMissing",
            Some(&translate_vars! { "folder" => root.to_string_lossy().into_owned() }),
        )));
    }
    let mut tree = Tree::default();
    let mut stack = vec![String::new()];
    while let Some(rel) = stack.pop() {
        let dir = absolute_path(root, &rel);
        let entries = std::fs::read_dir(&dir)
            .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
            .map_err(|err| {
                ScanError::new(t_main(
                    "mainStreaming.emuSync.folderUnreadable",
                    Some(&translate_vars! {
                        "folder" => dir.to_string_lossy().into_owned(),
                        "error" => err.to_string(),
                    }),
                ))
            })?;
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if is_excluded(&child_rel, scope) {
                continue;
            }
            let path = dir.join(&name);
            // The type the listing gave; where that is a link (or unknown), lstat tells the real links from what else
            // Windows marks as one (OneDrive's files).
            let listed = entry.file_type().ok().filter(|t| !t.is_symlink());
            let kind = match listed {
                Some(kind) => kind,
                None => match std::fs::symlink_metadata(&path) {
                    Ok(st) if !st.file_type().is_symlink() => st.file_type(),
                    _ => {
                        tree.linked.push(sync_key(&child_rel));
                        continue;
                    }
                },
            };
            if kind.is_dir() {
                // A disc image or folder moved aside while a recompilation is tested (services/held_files.rs): never
                // synced.
                if !is_held_dir_name(&name) {
                    stack.push(child_rel);
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            // Gone between the listing and now (an emulator replacing a file): the next pass sees it.
            let Some(st) = std::fs::symlink_metadata(&path)
                .ok()
                .filter(std::fs::Metadata::is_file)
            else {
                continue;
            };
            tree.files.insert(
                sync_key(&child_rel),
                Listed {
                    path: child_rel,
                    size: st.len(),
                    mtime_ms: exact_mtime_ms(&st),
                },
            );
            if tree.files.len() > MAX_SYNC_FILES {
                return Err(ScanError::new(t_main(
                    "mainStreaming.emuSync.tooManyFiles",
                    Some(&translate_vars! { "max" => MAX_SYNC_FILES }),
                )));
            }
        }
    }
    Ok(tree)
}

/// The file's SHA-1, hex. A file error is an `io::Error`, a stop asked for through `signal` an `AbortError`.
pub async fn sha1_file(
    path: impl AsRef<Path>,
    signal: Option<&CancellationToken>,
) -> anyhow::Result<String> {
    let path = path.as_ref().to_path_buf();
    let signal = signal.cloned();
    crate::main_process::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path)?;
        let mut hash = Sha1::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            if signal.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(AbortError.into());
            }
            match file.read(&mut buf) {
                Ok(0) => return Ok(hex::encode(hash.finalize())),
                Ok(n) => hash.update(&buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err.into()),
            }
        }
    })
    .await?
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct IndexEntry {
    size: u64,
    #[serde(serialize_with = "js_number")]
    mtime_ms: f64,
    hash: String,
}

#[derive(Serialize)]
struct IndexFile {
    version: u32,
    root: String,
    files: IndexMap<String, IndexEntry>,
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write JSON to `file` through a temp file of its own (writers never share one).
pub async fn write_json_atomic(
    file: impl AsRef<Path>,
    data: &(impl Serialize + ?Sized),
) -> anyhow::Result<()> {
    let file = file.as_ref();
    let text = serde_json::to_string(data)?;
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    let tmp = super::files::with_suffix(file, &format!(".{}.{counter}.tmp", std::process::id()));
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).await?;
    }
    fs::write(&tmp, text).await?;
    rename_retry(&tmp, file, RenameRetryOptions::default()).await?;
    Ok(())
}

#[derive(Default)]
struct IndexState {
    files: IndexMap<String, IndexEntry>,
    dirty: bool,
    root: Option<String>,
    last_save: i64,
}

/// Hashes remembered between scans (one index file per role and folder).
pub struct HashIndex {
    file: PathBuf,
    now: NowFn,
    state: Mutex<IndexState>,
}

fn same_root(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl HashIndex {
    /// `now` defaults to the system's clock.
    pub fn new(file: impl Into<PathBuf>, now: Option<NowFn>) -> Self {
        HashIndex {
            file: file.into(),
            now: now.unwrap_or_else(system_clock),
            state: Mutex::new(IndexState::default()),
        }
    }

    /// Loaded for `root` (from disk the first time, or when the folder changed). (`use` is a Rust keyword.)
    pub async fn use_(&self, root: impl AsRef<Path>) {
        let root = root.as_ref().to_string_lossy().into_owned();
        {
            let mut state = self.state.lock();
            if state.root.as_deref().is_some_and(|r| same_root(r, &root)) {
                return;
            }
            state.root = Some(root.clone());
            state.files.clear();
            state.dirty = false;
        }
        // None yet, or unreadable: hashes are computed again.
        let Some(data) = read_json::<Value>(&self.file).await else {
            return;
        };
        if data.get("version").and_then(Value::as_f64) != Some(1.0)
            || !data
                .get("root")
                .and_then(Value::as_str)
                .is_some_and(|r| same_root(r, &root))
        {
            return;
        }
        let mut state = self.state.lock();
        // Another folder meanwhile: these are not its hashes.
        if !state.root.as_deref().is_some_and(|r| same_root(r, &root)) {
            return;
        }
        for (key, value) in data
            .get("files")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let Ok(entry) = IndexEntry::deserialize(value) {
                // A hash set while the file was being read is newer than the file's.
                state.files.entry(key.clone()).or_insert(entry);
            }
        }
    }

    pub fn get(&self, key: &str, size: u64, mtime_ms: f64) -> Option<String> {
        self.state
            .lock()
            .files
            .get(key)
            .filter(|f| f.size == size && f.mtime_ms == mtime_ms)
            .map(|f| f.hash.clone())
    }

    pub fn set(&self, key: &str, size: u64, mtime_ms: f64, hash: &str) {
        let mut state = self.state.lock();
        state.files.insert(
            key.to_string(),
            IndexEntry {
                size,
                mtime_ms,
                hash: hash.to_string(),
            },
        );
        state.dirty = true;
    }

    /// Forget files no longer there.
    pub fn keep_only(&self, keys: &HashSet<String>) {
        let mut state = self.state.lock();
        let before = state.files.len();
        state.files.retain(|key, _| keys.contains(key));
        if state.files.len() != before {
            state.dirty = true;
        }
    }

    pub async fn save(&self) -> anyhow::Result<()> {
        let data = {
            let mut state = self.state.lock();
            let Some(root) = state.root.clone().filter(|_| state.dirty) else {
                return Ok(());
            };
            state.dirty = false;
            state.last_save = (self.now)();
            IndexFile {
                version: 1,
                root,
                files: state.files.clone(),
            }
        };
        let result = write_json_atomic(&self.file, &data).await;
        if result.is_err() {
            self.state.lock().dirty = true;
        }
        result
    }

    /// Save when the last save is older than `ms` (default 15 s).
    pub async fn save_if_due(&self, ms: Option<i64>) {
        let due = {
            let state = self.state.lock();
            state.dirty && (self.now)() - state.last_save >= ms.unwrap_or(INDEX_SAVE_MS)
        };
        if due {
            let _ = self.save().await;
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub files: IndexMap<String, SyncFile>,
    /// Keys of files that are there but could not be read whole (locked by an emulator, changing while read): this
    /// pass leaves them alone, so they never count as deleted.
    pub unsettled: IndexSet<String>,
    /// Keys of links: everything at or under them is left alone.
    pub linked: Vec<String>,
}

/// The folder's files with their hashes.
pub async fn scan_folder(
    root: impl AsRef<Path>,
    scope: &SyncScope,
    index: &HashIndex,
    signal: Option<&CancellationToken>,
) -> anyhow::Result<ScanResult> {
    let root = root.as_ref();
    let aborted = || signal.is_some_and(CancellationToken::is_cancelled);
    index.use_(root).await;
    let tree = list_tree(root, scope).await?;
    let mut out = IndexMap::with_capacity(tree.files.len());
    let mut unsettled = IndexSet::new();
    for (key, f) in &tree.files {
        if aborted() {
            let _ = index.save().await;
            return Err(AbortError.into());
        }
        let hash = match index.get(key, f.size, f.mtime_ms) {
            Some(hash) => hash,
            None => {
                let path = absolute_path(root, &f.path);
                let read = async {
                    let hash = sha1_file(&path, signal).await?;
                    anyhow::Ok((hash, fs::symlink_metadata(&path).await?))
                };
                let hash = match read.await {
                    Ok((hash, after))
                        if after.len() == f.size && exact_mtime_ms(&after) == f.mtime_ms =>
                    {
                        hash
                    }
                    Err(err) if aborted() => {
                        let _ = index.save().await;
                        return Err(err);
                    }
                    _ => {
                        unsettled.insert(key.clone());
                        continue;
                    }
                };
                index.set(key, f.size, f.mtime_ms, &hash);
                index.save_if_due(None).await;
                hash
            }
        };
        out.insert(
            key.clone(),
            SyncFile {
                path: f.path.clone(),
                size: f.size,
                mtime_ms: f.mtime_ms,
                hash,
            },
        );
    }
    index.keep_only(&tree.files.keys().cloned().collect());
    let _ = index.save().await;
    Ok(ScanResult {
        files: out,
        unsettled,
        linked: tree.linked,
    })
}
