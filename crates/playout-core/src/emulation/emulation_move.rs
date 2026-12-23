//! Moving the Emulation folder to another place (Settings › Library). On one drive the folder is renamed (instant);
//! on another it is copied to `<new place>.playout-new` (file times kept, so the two-way Emulation sync, newer wins,
//! does not take every file for a change), checked file by file, renamed into place, and only then is the setting
//! switched and the old folder deleted. Into a folder that already holds files ('merge') every file is copied: one
//! missing there is added, an older one there is replaced (kept beside it as *.playout-old), a newer one (or one as
//! new) is kept and the old copy stays in the old folder. A failure or Cancel before the switch puts everything back:
//! the old folder and the setting are as they were.
//!
//! Junctions and links are never followed: each is made again at the new place, a link into the folder itself pointing
//! at the same place in the new folder (RPCS3's savedata and trophy links), any other at its old target.
//!
//! Nothing written to the old folder during a copy is lost: every file's size and time are noted when it is copied;
//! before the switch, files that changed since (or appeared) are copied again; after it, an old file is deleted only
//! while it is still exactly as it was copied (a file up to 64 MB, or one written right before or during the move,
//! whose time a write may not change, only when its bytes are those of the copy; it is renamed aside for that last
//! check, so a write by its name lands in a new file), and one that changed stays in the old folder (leftInOld).
//! A folder of the old place that is (through a junction) the new place itself, or inside it, is never copied.
//!
//! Port of `src/main/emulation/emulation-move.ts`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::emulation_location::{comparable, is_same_or_inside, real_path_of};
use crate::util::fs::{error_code, rename_retry, RenameFn, RenameRetryOptions, Stats, StatsExt};
use crate::util::paths::{lexical_normalize, resolve};
use crate::util::real_fs::{rm, RmOptions};

/// What the move is doing (`MoveProgressTick.phase`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MovePhase {
    #[serde(rename = "moving")]
    Moving,
    #[serde(rename = "copying")]
    Copying,
    #[serde(rename = "verifying")]
    Verifying,
    #[serde(rename = "switching")]
    Switching,
    #[serde(rename = "cleaning")]
    Cleaning,
}

impl MovePhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            MovePhase::Moving => "moving",
            MovePhase::Copying => "copying",
            MovePhase::Verifying => "verifying",
            MovePhase::Switching => "switching",
            MovePhase::Cleaning => "cleaning",
        }
    }
}

impl FromStr for MovePhase {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "moving" => Ok(MovePhase::Moving),
            "copying" => Ok(MovePhase::Copying),
            "verifying" => Ok(MovePhase::Verifying),
            "switching" => Ok(MovePhase::Switching),
            "cleaning" => Ok(MovePhase::Cleaning),
            other => Err(anyhow!("unknown move phase: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MoveProgressTick {
    pub phase: MovePhase,
    pub bytes_done: i64,
    pub files_done: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

#[async_trait]
pub trait MoveJournal: Send + Sync {
    /// Records how far the move got (startup recovery: recoverEmulationMove).
    async fn write(&self, phase: JournalPhase, copy: Option<CopyTotals>) -> anyhow::Result<()>;

    /// A merge is about to rename the new place's file `path` to `backup` (then put the old folder's copy at `path`):
    /// recorded first, so a PlayOut closed before the switch gets the file back under its name.
    ///
    /// PORT-NOTE: optional in the TypeScript (`replacing?`); a journal without it keeps this default, which records
    /// nothing.
    async fn replacing(&self, _path: &Path, _backup: &Path) -> anyhow::Result<()> {
        Ok(())
    }
}

/// renamed: a move on one drive, recorded right before the rename (the whole folder may stand at the new place while
/// the setting still names the old one); copying: the copy is under way in the staging folder; copied: it stands
/// complete at the new place, setting not switched yet; rolling-back: the switch failed, the copy at the new place is
/// being removed (the old folder is whole); cleaning: the setting is switched, the old folder is being removed;
/// merging: a merge before its switch.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JournalPhase {
    #[serde(rename = "renamed")]
    Renamed,
    #[serde(rename = "copying")]
    Copying,
    #[serde(rename = "copied")]
    Copied,
    #[serde(rename = "rolling-back")]
    RollingBack,
    #[serde(rename = "cleaning")]
    Cleaning,
    #[serde(rename = "merging")]
    Merging,
}

impl JournalPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            JournalPhase::Renamed => "renamed",
            JournalPhase::Copying => "copying",
            JournalPhase::Copied => "copied",
            JournalPhase::RollingBack => "rolling-back",
            JournalPhase::Cleaning => "cleaning",
            JournalPhase::Merging => "merging",
        }
    }
}

impl FromStr for JournalPhase {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "renamed" => Ok(JournalPhase::Renamed),
            "copying" => Ok(JournalPhase::Copying),
            "copied" => Ok(JournalPhase::Copied),
            "rolling-back" => Ok(JournalPhase::RollingBack),
            "cleaning" => Ok(JournalPhase::Cleaning),
            "merging" => Ok(JournalPhase::Merging),
            other => Err(anyhow!("unknown journal phase: {other}")),
        }
    }
}

/// What the complete copy at the new place holds (journal 'copied': recovery checks it is still whole).
///
/// Also what [`measure_tree`] answers (the TypeScript's `{ bytes, files }`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CopyTotals {
    pub files: i64,
    pub bytes: i64,
}

/// `MoveFolderOptions.mode`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum MoveFolderMode {
    #[default]
    #[serde(rename = "move")]
    Move,
    #[serde(rename = "merge")]
    Merge,
}

impl MoveFolderMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            MoveFolderMode::Move => "move",
            MoveFolderMode::Merge => "merge",
        }
    }
}

impl FromStr for MoveFolderMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "move" => Ok(MoveFolderMode::Move),
            "merge" => Ok(MoveFolderMode::Merge),
            other => Err(anyhow!("unknown move mode: {other}")),
        }
    }
}

/// `(tick) => void`: the move's progress.
pub type ProgressFn = Arc<dyn Fn(MoveProgressTick) + Send + Sync>;
/// `() => Promise<void>`: the switch of the setting.
pub type CommitFn = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// `(message) => void`: something worth a line in the log that does not stop the move.
pub type WarnFn = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub struct MoveFolderOptions {
    pub mode: MoveFolderMode,
    pub signal: Option<CancellationToken>,
    pub on_progress: Option<ProgressFn>,
    /// Switches the setting once the files stand complete at the new place (checking first that nothing is busy). A
    /// failure puts everything back; it must leave the setting as it was.
    pub commit: CommitFn,
    pub journal: Option<Arc<dyn MoveJournal>>,
    /// fs.rename with retries (tests inject an EXDEV to act out another drive).
    pub rename: Option<RenameFn>,
    pub warn: Option<WarnFn>,
    /// When the move began (Date.now()). A file last written later than FRESH_MS before it may be written again
    /// within the same file-time step (NTFS times come from a coarse clock, FAT has a 2 s step): its size and time
    /// cannot tell whether it changed after it was copied, so its bytes are compared before the old copy is deleted.
    pub since: Option<i64>,
    /// A move on one drive: a link inside the folder that cannot be pointed at the new place (a file link needs
    /// Developer Mode or administrator rights) is only warned about and left as it is, instead of putting the folder
    /// back. The default (false) puts it back. Pointing the links back after a failed switch is always strict.
    pub lenient_relink: Option<bool>,
}

impl Default for MoveFolderOptions {
    /// A plain move whose commit does nothing (`commit` is required in the TypeScript: always give one).
    fn default() -> Self {
        MoveFolderOptions {
            mode: MoveFolderMode::Move,
            signal: None,
            on_progress: None,
            commit: Arc::new(|| -> BoxFuture<'static, anyhow::Result<()>> {
                async { Ok(()) }.boxed()
            }),
            journal: None,
            rename: None,
            warn: None,
            since: None,
            lenient_relink: None,
        }
    }
}

impl std::fmt::Debug for MoveFolderOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoveFolderOptions")
            .field("mode", &self.mode)
            .field("since", &self.since)
            .field("lenient_relink", &self.lenient_relink)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MoveOutcome {
    /// One rename moved the whole folder.
    pub renamed: bool,
    /// Files left in the old folder (a merge kept a newer copy at the new place, or they could not be removed).
    pub left_in_old: i64,
    /// Older files of the new place replaced by a merge, kept beside them as *.playout-old.
    pub kept_older: i64,
    /// The setting switched, but removing the old folder did not finish (an error): the journal stays 'cleaning'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_unfinished: Option<bool>,
}

/// A failure before the switch whose undo did not finish (a file of the new place could not be put back under its
/// name, a link not pointed back): the setting is as it was, but the journal must stay so the next start finishes
/// the undo.
#[derive(Debug, thiserror::Error)]
#[error("{original}")]
pub struct RollbackUnfinished {
    pub original: anyhow::Error,
}

impl RollbackUnfinished {
    pub fn new(original: anyhow::Error) -> Self {
        RollbackUnfinished { original }
    }
}

/// A move on one drive whose switch failed and whose folder could not be renamed back: every file stands at `dir`
/// (the new place) while the setting still names the old one. The service switches the setting to `dir`.
#[derive(Debug, thiserror::Error)]
#[error("{original}")]
pub struct StrandedMove {
    pub dir: PathBuf,
    pub original: anyhow::Error,
    pub put_back: anyhow::Error,
}

impl StrandedMove {
    pub fn new(dir: impl Into<PathBuf>, original: anyhow::Error, put_back: anyhow::Error) -> Self {
        StrandedMove {
            dir: dir.into(),
            original,
            put_back,
        }
    }
}

/// The staging folder of a copy to another drive.
pub fn staging_dir(to: impl AsRef<Path>) -> PathBuf {
    append_to_path(to.as_ref(), ".playout-new")
}

/// `${path}${suffix}`.
fn append_to_path(path: &Path, suffix: &str) -> PathBuf {
    let mut out: OsString = path.as_os_str().to_os_string();
    out.push(suffix);
    PathBuf::from(out)
}

/// Files above this size are copied as a stream, reporting their bytes as they go.
const STREAM_ABOVE: u64 = 32 * 1024 * 1024;
/// File times on FAT and exFAT drives have a 2 s step: closer than this counts as the same time.
const SAME_TIME_MS: f64 = 2000.0;
/// A file written closer than this before the move began is "fresh" (see MoveFolderOptions.since).
pub const FRESH_MS: i64 = 10_000;

/// Files up to this size (saves, memory cards, BIOS files, small ROMs) are always byte-compared with their copy
/// before the old one is deleted: an app may also write one and set its time back (a sync or cloud client keeping
/// the file times). Larger ones (disc images) only when fresh: reading every one again would cost as long as the
/// copy.
const COMPARE_UP_TO: u64 = 64 * 1024 * 1024;

/// True when a file's size and time cannot prove it unchanged since a copy made after `since` (written later than
/// FRESH_MS before it, or `since` unknown), or it is small enough to be compared anyway: its bytes then decide.
fn must_compare_bytes(st: &Stats, since: Option<i64>) -> bool {
    match since {
        None => true,
        Some(since) => st.len() <= COMPARE_UP_TO || st.mtime_ms() >= (since - FRESH_MS) as f64,
    }
}

/// Longest file name NTFS allows.
const MAX_NAME: usize = 255;

/// `<path><suffix>`, a temporary or backup name beside `path`; a name that would grow past 255 characters is cut and
/// marked with a short hash of the full name (~xxxxxxxx), so a long name never makes a move impossible.
pub fn beside_name(path: impl AsRef<Path>, suffix: &str) -> PathBuf {
    let path = path.as_ref();
    let name = file_name_of(path);
    // Lengths as JavaScript counts them (UTF-16 units), which is also how NTFS counts a name.
    let units: Vec<u16> = name.encode_utf16().collect();
    let suffix_len = suffix.encode_utf16().count();
    if units.len() + suffix_len <= MAX_NAME {
        return append_to_path(path, suffix);
    }
    let digest = hex::encode(Sha1::digest(name.as_bytes()));
    let hash = &digest[..8];
    let keep = MAX_NAME.saturating_sub(suffix_len + 9).min(units.len());
    let cut = String::from_utf16_lossy(&units[..keep]);
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    parent.join(format!("{cut}~{hash}{suffix}"))
}

/// A base name beside_name cut (it ends in ~ and 8 hex digits): it cannot be mapped back to the full name.
pub static CUT_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)~[0-9a-f]{8}$").expect("CUT_NAME"));

/// `fs.rename` with retries (the default of every `rename` seam here).
fn default_rename() -> RenameFn {
    Arc::new(
        |from: &Path, to: &Path| -> BoxFuture<'static, io::Result<()>> {
            let (from, to) = (from.to_path_buf(), to.to_path_buf());
            async move {
                let rename: RenameFn =
                    Arc::new(|a: &Path, b: &Path| -> BoxFuture<'static, io::Result<()>> {
                        let (a, b) = (a.to_path_buf(), b.to_path_buf());
                        async move { fs_hooks::rename(&a, &b).await }.boxed()
                    });
                rename_retry(
                    from,
                    to,
                    RenameRetryOptions {
                        rename: Some(rename),
                        ..Default::default()
                    },
                )
                .await
            }
            .boxed()
        },
    )
}

/// `fs.chmod(path, 0o666)`: on Windows, the read-only mark taken off.
async fn make_writable(path: &Path) -> io::Result<()> {
    let meta = tokio::fs::metadata(path).await?;
    let mut permissions = meta.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o666);
    }
    #[cfg(not(unix))]
    {
        permissions.set_readonly(false);
    }
    tokio::fs::set_permissions(path, permissions).await
}

/// Puts `from` at `path` over what stands there. Windows refuses to rename over a read-only file (a copy keeps the
/// read-only mark of a read-only save), so `path`, which is about to be replaced, is made writable first.
pub async fn rename_over(
    from: impl AsRef<Path>,
    path: impl AsRef<Path>,
    rename: Option<RenameFn>,
) -> anyhow::Result<()> {
    let rename = rename.unwrap_or_else(default_rename);
    let _ = make_writable(path.as_ref()).await;
    rename(from.as_ref(), path.as_ref()).await?;
    Ok(())
}

/// A move stopped by Cancel (the TypeScript's error named 'AbortError').
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, thiserror::Error)]
#[error("cancelled")]
pub struct MoveCancelled;

impl MoveCancelled {
    pub fn new() -> Self {
        MoveCancelled
    }

    /// `err.name`.
    pub fn name(&self) -> &'static str {
        "AbortError"
    }
}

fn check_abort(signal: Option<&CancellationToken>) -> anyhow::Result<()> {
    if signal.is_some_and(|s| s.is_cancelled()) {
        return Err(MoveCancelled.into());
    }
    Ok(())
}

async fn lstat_or_null(path: &Path) -> io::Result<Option<Stats>> {
    match fs_hooks::lstat(path).await {
        Ok(st) => Ok(Some(st)),
        Err(err) if error_code(&err) == "ENOENT" => Ok(None),
        Err(err) => Err(err),
    }
}

/// `lstatOrNull(path).catch(() => true)`: something stands at `path`, or that cannot be told.
async fn exists_or_unknown(path: &Path) -> bool {
    !matches!(lstat_or_null(path).await, Ok(None))
}

/// Removes a junction or symlink itself, never what it points at.
pub async fn remove_link(path: impl AsRef<Path>) -> anyhow::Result<()> {
    let path = path.as_ref();
    if tokio::fs::remove_file(path).await.is_err() {
        tokio::fs::remove_dir(path).await?;
    }
    Ok(())
}

/// `fs.readdir(path).catch(() => [])`.
async fn readdir_or_empty(path: &Path) -> Vec<OsString> {
    fs_hooks::readdir(path).await.unwrap_or_default()
}

/// Bytes and files under `dir` (links not followed, not counted).
pub async fn measure_tree(
    dir: impl AsRef<Path>,
    signal: Option<&CancellationToken>,
) -> anyhow::Result<CopyTotals> {
    fn visit<'a>(
        path: PathBuf,
        signal: Option<&'a CancellationToken>,
        totals: &'a mut CopyTotals,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        async move {
            check_abort(signal)?;
            let Some(st) = lstat_or_null(&path).await? else {
                return Ok(());
            };
            if st.is_symbolic_link() {
                return Ok(());
            }
            if st.is_directory() {
                for name in readdir_or_empty(&path).await {
                    visit(path.join(name), signal, &mut *totals).await?;
                }
            } else if st.is_file() {
                totals.bytes += st.len() as i64;
                totals.files += 1;
            }
            Ok(())
        }
        .boxed()
    }
    let mut totals = CopyTotals::default();
    visit(dir.as_ref().to_path_buf(), signal, &mut totals).await?;
    Ok(totals)
}

/// What the tree removals use: Node's `{ force: true, maxRetries: 5, retryDelay: 200 }`.
const RM_FILE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 5,
    retry_delay: 200,
};

/// Deletes a tree: links first, as links (nothing is ever deleted through one), then files and folders. Returns the
/// number of files that could not be removed (in use); their folders stay.
pub async fn remove_tree(path: impl AsRef<Path>) -> anyhow::Result<i64> {
    fn visit(path: PathBuf) -> BoxFuture<'static, anyhow::Result<i64>> {
        async move {
            let Some(st) = lstat_or_null(&path).await? else {
                return Ok(0);
            };
            if st.is_symbolic_link() {
                let _ = remove_link(&path).await;
                return Ok(0);
            }
            if !st.is_directory() {
                return Ok(match rm(&path, RM_FILE).await {
                    Ok(()) => 0,
                    Err(_) => 1,
                });
            }
            let mut left = 0;
            for name in readdir_or_empty(&path).await {
                left += visit(path.join(name)).await?;
            }
            let _ = tokio::fs::remove_dir(&path).await;
            Ok(left)
        }
        .boxed()
    }
    visit(path.as_ref().to_path_buf()).await
}

/// Removes the empty folders under `dir` (and `dir` when it ends up empty). Links are left alone.
fn remove_empty_folders(dir: PathBuf) -> BoxFuture<'static, anyhow::Result<()>> {
    async move {
        let Some(st) = lstat_or_null(&dir).await? else {
            return Ok(());
        };
        if st.is_symbolic_link() || !st.is_directory() {
            return Ok(());
        }
        for name in readdir_or_empty(&dir).await {
            remove_empty_folders(dir.join(name)).await?;
        }
        let _ = tokio::fs::remove_dir(&dir).await;
        Ok(())
    }
    .boxed()
}

/// Node's `path.relative(from, to)` (both resolved first; names compared without case on Windows).
fn relative(from: &Path, to: &Path) -> PathBuf {
    let from = resolve(from);
    let to = resolve(to);
    let a: Vec<Component> = from.components().collect();
    let b: Vec<Component> = to.components().collect();
    let same = |x: &Component, y: &Component| {
        if cfg!(windows) {
            x.as_os_str().to_string_lossy().to_lowercase()
                == y.as_os_str().to_string_lossy().to_lowercase()
        } else {
            x == y
        }
    };
    let mut shared = 0;
    while shared < a.len() && shared < b.len() && same(&a[shared], &b[shared]) {
        shared += 1;
    }
    // Nothing in common (another drive): Node answers `to` itself.
    if shared == 0 {
        return to.clone();
    }
    let mut out = PathBuf::new();
    for part in &a[shared..] {
        if matches!(part, Component::Normal(_)) {
            out.push("..");
        }
    }
    for part in &b[shared..] {
        out.push(part.as_os_str());
    }
    out
}

/// `path` moved from under `from` to under `to`.
fn rebase(path: &Path, from: &Path, to: &Path) -> PathBuf {
    let rel = relative(from, path);
    if rel.as_os_str().is_empty() {
        resolve(to)
    } else {
        lexical_normalize(resolve(to).join(rel))
    }
}

/// `\\?\` and `\??\` taken off the front of a path (and `\\?\UNC\server` back to `\\server`).
fn without_namespace_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text
        .strip_prefix(r"\\?\")
        .or_else(|| text.strip_prefix(r"\??\"))
    {
        Some(rest) => PathBuf::from(rest),
        None => path.to_path_buf(),
    }
}

/// Where a link points (absolute, without the \\?\ prefix).
async fn link_target(link: &Path) -> io::Result<PathBuf> {
    // Node's readlink already answers \\server\share for a link to a network folder; Rust's may keep the \\?\UNC\ form
    // (a long target), which must not be taken for a relative path.
    let raw = without_namespace_prefix(&tokio::fs::read_link(link).await?);
    if raw.is_absolute() {
        Ok(raw)
    } else {
        let parent = link.parent().unwrap_or_else(|| Path::new(""));
        Ok(resolve(parent.join(raw)))
    }
}

/// `isSameOrInside(parent, child)` over paths.
fn inside(parent: &Path, child: &Path) -> bool {
    is_same_or_inside(parent, child)
}

/// `comparable(path)` over a path.
fn comparable_path(path: &Path) -> String {
    comparable(path)
}

/// Where a link like `src` points at the new place (into the folder being moved: the same place under `to`).
async fn new_link_target(src: &Path, from: &Path, to: &Path) -> io::Result<PathBuf> {
    let target = link_target(src).await?;
    Ok(if inside(from, &target) {
        rebase(&target, from, to)
    } else {
        target
    })
}

/// The kind of link `fs.symlink` makes: a link to a file, or a junction (a folder; no administrator rights needed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkKind {
    File,
    Junction,
}

impl LinkKind {
    /// The `type` Node's `fs.symlink` takes.
    pub fn as_str(&self) -> &'static str {
        match self {
            LinkKind::File => "file",
            LinkKind::Junction => "junction",
        }
    }
}

/// The kind of link to make for what `via` reaches: a file gets a file link, a folder (or a target that is gone) a
/// junction, which needs no administrator rights. Any other error is thrown: a junction to a file cannot be read, so
/// the kind is never guessed.
async fn link_kind(via: &Path) -> io::Result<LinkKind> {
    match fs_hooks::stat(via).await {
        Ok(st) => Ok(if st.is_file() {
            LinkKind::File
        } else {
            LinkKind::Junction
        }),
        Err(err) if error_code(&err) == "ENOENT" => Ok(LinkKind::Junction),
        Err(err) => Err(err),
    }
}

/// Makes at `dst` a link like `src` (of its kind), pointing at `next` (new_link_target).
async fn make_link_like(src: &Path, dst: &Path, next: &Path) -> io::Result<()> {
    let kind = link_kind(src).await?;
    fs_hooks::symlink(next, dst, kind).await
}

/// relink_tree's temporary names: the new link is made as <name>.playout-link, the old one renamed to this.
const LINK_ASIDE: &str = ".playout-link-old";
static STRAY_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(.+?)\.playout-link(?:-old)?$").expect("STRAY_LINK"));

/// `basename(path)`.
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

struct Relinker {
    from: PathBuf,
    to: PathBuf,
    warn: Option<WarnFn>,
    fixed: i64,
    failed: i64,
}

impl Relinker {
    fn fail(&mut self, message: String) {
        self.failed += 1;
        if let Some(warn) = &self.warn {
            warn(&message);
        }
    }

    async fn relink(&mut self, path: &Path) {
        let target = match link_target(path).await {
            Ok(target) => target,
            Err(err) => {
                self.fail(format!("link {} could not be read: {err}", path.display()));
                return;
            }
        };
        if !inside(&self.from, &target) {
            return;
        }
        let next = rebase(&target, &self.from, &self.to);
        // A junction to a file cannot be read: a file target gets a file link, a folder (or one that is gone) a
        // junction. Made beside it first: the old link goes only once its replacement stands, so a failure never
        // loses it.
        let fresh = beside_name(path, ".playout-link");
        let made: io::Result<LinkKind> = async {
            let kind = link_kind(&next).await?;
            let _ = remove_link(&fresh).await;
            fs_hooks::symlink(&next, &fresh, kind).await?;
            Ok(kind)
        }
        .await;
        let kind = match made {
            Ok(kind) => kind,
            Err(err) => {
                self.fail(format!(
                    "link {} could not be pointed at the new folder: {err}",
                    path.display()
                ));
                return;
            }
        };
        // The old link is renamed aside, never removed first: at every moment the link stands under its own name or
        // under one of the two temporary names, which a later walk (startup recovery) puts back (repair_strays).
        let aside = beside_name(path, LINK_ASIDE);
        let _ = remove_link(&aside).await;
        if let Err(err) = fs_hooks::rename(path, &aside).await {
            let _ = remove_link(&fresh).await;
            self.fail(format!(
                "link {} could not be replaced: {err}",
                path.display()
            ));
            return;
        }
        if let Err(err) = fs_hooks::rename(&fresh, path).await {
            // The old link comes back under its name; failing that, the new one is made there. Failing both, the two
            // stay under their temporary names for the next walk.
            if fs_hooks::rename(&aside, path).await.is_ok() {
                let _ = remove_link(&fresh).await;
            } else if fs_hooks::symlink(&next, path, kind).await.is_ok() {
                let _ = remove_link(&fresh).await;
                let _ = remove_link(&aside).await;
                self.fixed += 1;
                return;
            }
            self.fail(format!(
                "link {} could not be replaced: {err}",
                path.display()
            ));
            return;
        }
        // The old link (now only a leftover) goes; one try more after a short lock.
        if remove_link(&aside).await.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if let Err(err) = remove_link(&aside).await {
                if let Some(warn) = &self.warn {
                    warn(&format!(
                        "leftover link {} could not be removed: {err}",
                        aside.display()
                    ));
                }
            }
        }
        self.fixed += 1;
    }

    /// Links a walk cut short left under a temporary name: one whose own name is free goes back to it (the old link
    /// or its replacement, both are whole links; the walk then points it where it belongs), any other is a leftover
    /// and goes.
    async fn repair_strays(&mut self, dir: &Path, names: &[OsString]) {
        for name in names {
            let text = name.to_string_lossy().into_owned();
            let Some(m) = STRAY_LINK.captures(&text) else {
                continue;
            };
            let own = m.get(1).map_or("", |g| g.as_str());
            // A cut name (beside_name) cannot be mapped back to its link's name: left as it is.
            if CUT_NAME.is_match(own) {
                continue;
            }
            let path = dir.join(name);
            let base = dir.join(own);
            let repaired: anyhow::Result<()> = async {
                if !lstat_or_null(&path)
                    .await?
                    .is_some_and(|st| st.is_symbolic_link())
                {
                    return Ok(());
                }
                if lstat_or_null(&base).await?.is_some() {
                    remove_link(&path).await?;
                } else {
                    fs_hooks::rename(&path, &base).await?;
                }
                Ok(())
            }
            .await;
            if let Err(err) = repaired {
                self.fail(format!(
                    "link {} could not be put back: {err}",
                    path.display()
                ));
            }
        }
    }

    fn visit(&mut self, path: PathBuf) -> BoxFuture<'_, ()> {
        async move {
            // An entry or folder that cannot be read counts as a failure (strict: the walk fails once every other
            // link was done; a move then puts the folder back or keeps its journal), and never stops the rest of the
            // walk.
            let st = match lstat_or_null(&path).await {
                Ok(Some(st)) => st,
                Ok(None) => return,
                Err(err) => {
                    self.fail(format!("{} could not be read: {err}", path.display()));
                    return;
                }
            };
            // A link that could not be put back under its name is left as it is (never pointed elsewhere under a
            // temporary one).
            if st.is_symbolic_link() {
                if !STRAY_LINK.is_match(&file_name_of(&path)) {
                    self.relink(&path).await;
                }
                return;
            }
            if st.is_directory() {
                let mut names = match fs_hooks::readdir(&path).await {
                    Ok(names) => names,
                    Err(err) => {
                        self.fail(format!(
                            "folder {} could not be read: {err}",
                            path.display()
                        ));
                        return;
                    }
                };
                if names
                    .iter()
                    .any(|name| STRAY_LINK.is_match(&name.to_string_lossy()))
                {
                    self.repair_strays(&path, &names).await;
                    // Read again: links may be back under their own names.
                    if let Ok(again) = fs_hooks::readdir(&path).await {
                        names = again;
                    }
                }
                for name in names {
                    self.visit(path.join(name)).await;
                }
            }
        }
        .boxed()
    }
}

/// After a rename: the links inside the moved folder that still point into its old place are pointed at the same
/// place in the new one. Never follows a link. Each link keeps its kind (a link to a file stays a file link, a folder
/// gets a junction), and is replaced only once its new one stands. `strict`: a link that could not be read or
/// replaced fails the walk after every other link was done (a move then puts the folder back); else it is only
/// warned about.
pub async fn relink_tree(
    root: impl AsRef<Path>,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    warn: Option<WarnFn>,
    strict: Option<bool>,
) -> anyhow::Result<i64> {
    let strict = strict.unwrap_or(false);
    let mut walk = Relinker {
        from: from.as_ref().to_path_buf(),
        to: to.as_ref().to_path_buf(),
        warn,
        fixed: 0,
        failed: 0,
    };
    walk.visit(root.as_ref().to_path_buf()).await;
    if strict && walk.failed > 0 {
        return Err(anyhow!(
            "{} links could not be pointed at {}",
            walk.failed,
            walk.to.display()
        ));
    }
    Ok(walk.fixed)
}

#[derive(Debug, Clone, Copy, Default)]
struct CopyState {
    bytes_done: i64,
    files_done: i64,
}

/// A source file as it was when copied (size and modified time): deleted later only while it is still so.
type CopyManifest = HashMap<String, (i64, f64)>;

fn manifest_key(path: &Path) -> String {
    resolve(path).to_string_lossy().to_lowercase()
}

fn note_copied(manifest: Option<&mut CopyManifest>, src: &Path, st: &Stats) {
    if let Some(manifest) = manifest {
        manifest.insert(manifest_key(src), (st.len() as i64, st.mtime_ms()));
    }
}

fn unchanged_since(manifest: &CopyManifest, src: &Path, st: &Stats) -> bool {
    manifest
        .get(&manifest_key(src))
        .is_some_and(|(size, mtime_ms)| *size == st.len() as i64 && *mtime_ms == st.mtime_ms())
}

/// True when the folder `src` really is (through a junction or link on its way) one of `targets` or inside one.
async fn reaches_target(src: &Path, targets: &[PathBuf]) -> bool {
    let real = match tokio::fs::canonicalize(src).await {
        Ok(real) => without_namespace_prefix(&real),
        Err(_) => resolve(src),
    };
    targets.iter().any(|t| inside(t, &real) || inside(t, src))
}

/// The real paths a copy writes to (the new place, and its staging folder), for reaches_target.
async fn targets_of(paths: &[&Path]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        out.push(real_path_of(path).await);
    }
    out
}

fn tick(options: &MoveFolderOptions, phase: MovePhase, state: &CopyState, current: Option<&str>) {
    if let Some(on_progress) = &options.on_progress {
        on_progress(MoveProgressTick {
            phase,
            bytes_done: state.bytes_done,
            files_done: state.files_done,
            current: current.map(str::to_string),
        });
    }
}

fn warn_of(options: &MoveFolderOptions, message: String) {
    if let Some(warn) = &options.warn {
        warn(&message);
    }
}

/// Whether a file time can be set. Windows' zero time (1 January 1601) is what a FAT drive or a network share answers
/// for a time it does not keep: Node passes it on and Windows takes it as "leave that time as it is", Rust's
/// `set_times` refuses it with an error, which would fail the whole move.
fn settable_time(time: SystemTime) -> bool {
    const FILETIME_EPOCH_BEFORE_1970: Duration = Duration::from_secs(11_644_473_600);
    !cfg!(windows)
        || SystemTime::UNIX_EPOCH
            .duration_since(time)
            .map_or(true, |before| before < FILETIME_EPOCH_BEFORE_1970)
}

/// `fs.utimes(path, atime, mtime)`: also on a read-only file and on a folder.
pub(crate) async fn utimes(path: &Path, atime: SystemTime, mtime: SystemTime) -> io::Result<()> {
    let path = path.to_path_buf();
    crate::main_process::spawn_blocking(move || {
        let mut open = std::fs::OpenOptions::new();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_WRITE_ATTRIBUTES only (a read-only file cannot be opened for writing), and
            // FILE_FLAG_BACKUP_SEMANTICS so that a folder opens too.
            open.access_mode(0x0100).custom_flags(0x0200_0000);
        }
        #[cfg(not(windows))]
        {
            open.read(true);
        }
        let file = open.open(&path)?;
        let mut times = std::fs::FileTimes::new();
        if settable_time(atime) {
            times = times.set_accessed(atime);
        }
        if settable_time(mtime) {
            times = times.set_modified(mtime);
        }
        file.set_times(times)
    })
    .await
    .unwrap_or_else(|join| Err(io::Error::other(join.to_string())))
}

/// `st.atime` and `st.mtime`.
///
/// PORT-NOTE: these are JavaScript `Date`s in the TypeScript, so its copies had their times cut to whole milliseconds;
/// here a copy gets the exact time of its file.
fn times_of(st: &Stats) -> io::Result<(SystemTime, SystemTime)> {
    let mtime = st.modified()?;
    Ok((st.accessed().unwrap_or(mtime), mtime))
}

/// The copy of a big file, its bytes reported as they go (Node's stream pipeline).
async fn stream_copy(
    src: &Path,
    dst: &Path,
    state: &mut CopyState,
    options: &MoveFolderOptions,
    current: &str,
) -> anyhow::Result<()> {
    let mut reader = fs_hooks::create_read_stream(src).await?;
    let mut writer = fs_hooks::create_write_stream(dst).await?;
    // Node's file streams read 64 KiB at a time.
    let mut chunk = vec![0u8; 64 * 1024];
    let copied: anyhow::Result<()> = async {
        loop {
            check_abort(options.signal.as_ref())?;
            let read = reader.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            writer.write_all(&chunk[..read]).await?;
            state.bytes_done += read as i64;
            tick(options, MovePhase::Copying, state, Some(current));
        }
    }
    .await;
    // Also after a Cancel or an error: tokio's last write may still be under way, holding the file open while the
    // caller removes the partial copy (its folder would then stay behind).
    let flushed = writer.flush().await;
    copied?;
    flushed?;
    Ok(())
}

/// Copies one file with its times; checks the copy's size.
async fn copy_file_keeping_times(
    src: &Path,
    dst: &Path,
    st: &Stats,
    state: &mut CopyState,
    options: &MoveFolderOptions,
    current: &str,
    manifest: Option<&mut CopyManifest>,
) -> anyhow::Result<()> {
    check_abort(options.signal.as_ref())?;
    if st.len() > STREAM_ABOVE {
        if let Err(err) = stream_copy(src, dst, state, options, current).await {
            if options.signal.as_ref().is_some_and(|s| s.is_cancelled()) {
                return Err(MoveCancelled.into());
            }
            return Err(err);
        }
    } else {
        fs_hooks::copy_file(src, dst).await?;
        state.bytes_done += st.len() as i64;
    }
    let (atime, mtime) = times_of(st)?;
    utimes(dst, atime, mtime).await?;
    let out = fs_hooks::stat(dst).await?;
    if out.len() != st.len() {
        return Err(anyhow!(
            "the copy of {} is incomplete ({} of {} bytes)",
            src.display(),
            out.len(),
            st.len()
        ));
    }
    note_copied(manifest, src, st);
    state.files_done += 1;
    tick(options, MovePhase::Copying, state, Some(current));
    Ok(())
}

struct TreeCopy<'a> {
    from: &'a Path,
    to: &'a Path,
    options: &'a MoveFolderOptions,
    state: &'a mut CopyState,
    manifest: &'a mut CopyManifest,
    targets: &'a [PathBuf],
    only_changed: bool,
    copied: i64,
}

impl TreeCopy<'_> {
    fn visit(&mut self, src: PathBuf, out: PathBuf) -> BoxFuture<'_, anyhow::Result<()>> {
        async move {
            check_abort(self.options.signal.as_ref())?;
            let Some(st) = lstat_or_null(&src).await? else {
                return Ok(());
            };
            if st.is_symbolic_link() {
                if self.only_changed && lstat_or_null(&out).await?.is_some() {
                    return Ok(());
                }
                // A link that cannot be read fails the copy (nothing is switched): whether it points into the folder,
                // whose files it would then need, is unknown.
                let next = new_link_target(&src, self.from, self.to).await?;
                match make_link_like(&src, &out, &next).await {
                    // Noted as made again: only such a link is removed from the old folder after the switch.
                    Ok(()) => {
                        self.manifest.insert(manifest_key(&src), (-1, -1.0));
                    }
                    // It stays in the old folder, and so does what it points at there (remove_copied_tree).
                    Err(err) => warn_of(
                        self.options,
                        format!("link {} could not be made again: {err}", src.display()),
                    ),
                }
                return Ok(());
            }
            if st.is_directory() {
                // The new place itself, reached through a junction inside the old one: never copied into itself.
                if reaches_target(&src, self.targets).await {
                    warn_of(
                        self.options,
                        format!(
                            "{} is the new place itself (through a junction): not copied",
                            src.display()
                        ),
                    );
                    return Ok(());
                }
                tokio::fs::create_dir_all(&out).await?;
                for name in fs_hooks::readdir(&src).await? {
                    self.visit(src.join(&name), out.join(&name)).await?;
                }
                if let Ok((atime, mtime)) = times_of(&st) {
                    let _ = utimes(&out, atime, mtime).await;
                }
                return Ok(());
            }
            if !st.is_file() {
                return Ok(());
            }
            if self.only_changed {
                if unchanged_since(&*self.manifest, &src, &st) {
                    return Ok(());
                }
                match lstat_or_null(&out).await? {
                    Some(there) if there.is_symbolic_link() => remove_link(&out).await?,
                    Some(_) => rm(&out, RM_FILE).await?,
                    None => {}
                }
            }
            let current = relative(self.from, &src).to_string_lossy().into_owned();
            copy_file_keeping_times(
                &src,
                &out,
                &st,
                &mut *self.state,
                self.options,
                &current,
                Some(&mut *self.manifest),
            )
            .await?;
            self.copied += 1;
            Ok(())
        }
        .boxed()
    }
}

/// Copies `from` into the folder `dst`: files with their times, links made again. `only_changed` (a catch-up pass):
/// only files missing from the manifest or changed since they were noted, and links missing at `dst`. Returns the
/// number of files copied.
#[allow(clippy::too_many_arguments)]
async fn copy_tree(
    from: &Path,
    to: &Path,
    dst: &Path,
    options: &MoveFolderOptions,
    state: &mut CopyState,
    manifest: &mut CopyManifest,
    targets: &[PathBuf],
    only_changed: bool,
) -> anyhow::Result<i64> {
    let mut copy = TreeCopy {
        from,
        to,
        options,
        state,
        manifest,
        targets,
        only_changed,
        copied: 0,
    };
    copy.visit(from.to_path_buf(), dst.to_path_buf()).await?;
    Ok(copy.copied)
}

/// Catch-up passes at most: a file still being written to after them is left to the after-switch check.
const CATCH_UP_PASSES: usize = 3;

/// `(src, st, at?) => Promise<boolean>`: whether the old file (or link) `src`, as `st` describes it and read at `at`
/// (`src` itself when not given), stands copied at the new place.
pub type IsCopied = Arc<
    dyn Fn(PathBuf, Stats, Option<PathBuf>) -> BoxFuture<'static, anyhow::Result<bool>>
        + Send
        + Sync,
>;

/// remove_if_unchanged's last check: `(at, st) => Promise<boolean>`.
type UnchangedCheck =
    dyn Fn(PathBuf, Stats) -> BoxFuture<'static, anyhow::Result<bool>> + Send + Sync;

struct CopiedRemoval {
    root: PathBuf,
    is_copied: IsCopied,
    /// What links that stay point at inside `root`.
    kept: Vec<PathBuf>,
}

impl CopiedRemoval {
    fn scan(&mut self, path: PathBuf) -> BoxFuture<'_, anyhow::Result<()>> {
        async move {
            let Some(st) = lstat_or_null(&path).await? else {
                return Ok(());
            };
            if st.is_symbolic_link() {
                if (self.is_copied)(path.clone(), st, None).await? {
                    return Ok(());
                }
                let target = link_target(&path).await?;
                if inside(&self.root, &target) {
                    self.kept.push(target);
                }
            } else if st.is_directory() {
                for name in fs_hooks::readdir(&path).await? {
                    self.scan(path.join(name)).await?;
                }
            }
            Ok(())
        }
        .boxed()
    }

    fn visit(&self, path: PathBuf) -> BoxFuture<'_, anyhow::Result<i64>> {
        async move {
            let Some(st) = lstat_or_null(&path).await? else {
                return Ok(0);
            };
            if self.kept.iter().any(|target| inside(target, &path)) {
                return Ok(if st.is_directory() && !st.is_symbolic_link() {
                    match measure_tree(&path, None).await?.files {
                        0 => 1,
                        files => files,
                    }
                } else {
                    1
                });
            }
            if st.is_symbolic_link() {
                // A link that could not be made at the new place (a FAT32 drive, no rights) stays here, never lost.
                if !(self.is_copied)(path.clone(), st, None).await? {
                    return Ok(1);
                }
                let _ = remove_link(&path).await;
                return Ok(0);
            }
            if st.is_directory() {
                let mut names = readdir_or_empty(&path).await;
                if names
                    .iter()
                    .any(|name| DELETING_NAME.is_match(&name.to_string_lossy()))
                {
                    // A removal cut short (PlayOut closed): the file goes back under its name first, then is checked
                    // again.
                    for name in &names {
                        let text = name.to_string_lossy().into_owned();
                        if let Some(m) = DELETING_NAME.captures(&text) {
                            let own = m.get(1).map_or("", |g| g.as_str());
                            if !CUT_NAME.is_match(own) {
                                put_back(&path.join(name), &path.join(own)).await;
                            }
                        }
                    }
                    if let Ok(again) = fs_hooks::readdir(&path).await {
                        names = again;
                    }
                }
                let mut left = 0;
                for name in names {
                    left += self.visit(path.join(name)).await?;
                }
                let _ = tokio::fs::remove_dir(&path).await;
                return Ok(left);
            }
            if !st.is_file()
                || DELETING_NAME.is_match(&file_name_of(&path))
                || !(self.is_copied)(path.clone(), st, None).await?
            {
                return Ok(1);
            }
            let is_copied = self.is_copied.clone();
            let src = path.clone();
            let check =
                move |at: PathBuf, now: Stats| -> BoxFuture<'static, anyhow::Result<bool>> {
                    is_copied(src.clone(), now, Some(at))
                };
            Ok(if removed_for_good(&path, &check).await {
                0
            } else {
                1
            })
        }
        .boxed()
    }
}

/// Deletes the old folder after a copy: a link (as a link) only while `is_copied` says it was made again at the new
/// place; a file only while `is_copied` says it is still as it was copied, any other (written meanwhile) stays, and
/// so do its folders. A link that stays and points inside the folder keeps what it points at too (it would dangle).
/// Returns the number of files and links left. Throws (nothing removed) when a link that stays cannot be read.
pub async fn remove_copied_tree(
    root: impl AsRef<Path>,
    is_copied: IsCopied,
) -> anyhow::Result<i64> {
    let root = root.as_ref().to_path_buf();
    let mut removal = CopiedRemoval {
        root: root.clone(),
        is_copied,
        kept: Vec::new(),
    };
    removal.scan(root.clone()).await?;
    removal.visit(root).await
}

/// remove_if_unchanged's temporary name.
const DELETING: &str = ".playout-del";
static DELETING_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(.+)\.playout-del$").expect("DELETING_NAME"));

/// `aside` back under its name `path`, never over a file made there meanwhile (it then stays under its own name). A
/// hard link and an unlink, which fail when the name is taken; a drive without hard links (FAT): a rename while the
/// name is free.
async fn put_back(aside: &Path, path: &Path) {
    match tokio::fs::hard_link(aside, path).await {
        Ok(()) => {
            let _ = tokio::fs::remove_file(aside).await;
            return;
        }
        Err(err) => {
            if error_code(&err) == "EEXIST" {
                return;
            }
        }
    }
    if !exists_or_unknown(path).await {
        let _ = fs_hooks::rename(aside, path).await;
    }
}

/// Deletes the old file `path` only while `check(at, st)` (reading it at `at`) holds: it is renamed aside first, so
/// an app that writes to it by its name after the check makes a new file, never writes into the one deleted (a file
/// open in an app cannot be renamed, and stays). One that no longer passes goes back under its name. True when
/// deleted.
async fn remove_if_unchanged(path: &Path, check: &UnchangedCheck) -> bool {
    let aside = beside_name(path, DELETING);
    if exists_or_unknown(&aside).await {
        return false;
    }
    if fs_hooks::rename(path, &aside).await.is_err() {
        return false;
    }
    let removed: anyhow::Result<bool> = async {
        if let Some(st) = lstat_or_null(&aside).await? {
            if st.is_file() && check(aside.clone(), st).await? {
                rm(&aside, RM_FILE).await?;
                return Ok(true);
            }
        }
        Ok(false)
    }
    .await;
    if matches!(removed, Ok(true)) {
        return true;
    }
    // Put back (also after an error).
    put_back(&aside, path).await;
    false
}

/// remove_if_unchanged, false also when an app made the file again under its name meanwhile (it is left).
async fn removed_for_good(path: &Path, check: &UnchangedCheck) -> bool {
    remove_if_unchanged(path, check).await && !exists_or_unknown(path).await
}

/// Startup recovery (no manifest): an old file counts as copied when the new place has a clearly newer one (written
/// there since), or one with the same size and the same modified time (the copy keeps file times) while that time is
/// older than FRESH_MS before the move began (`since`, from the journal; unknown: never). Any other (within FAT's 2 s
/// step, the old file newer, or written right before or during the move, when a write may keep the time) counts only
/// when the bytes are the same: a save written again is not the copy.
pub fn copied_to(from: impl AsRef<Path>, to: impl AsRef<Path>, since: Option<i64>) -> IsCopied {
    let from = from.as_ref().to_path_buf();
    let to = to.as_ref().to_path_buf();
    Arc::new(
        move |src: PathBuf,
              st: Stats,
              at: Option<PathBuf>|
              -> BoxFuture<'static, anyhow::Result<bool>> {
            let (from, to) = (from.clone(), to.clone());
            async move {
                let at = at.unwrap_or_else(|| src.clone());
                let dst = rebase(&src, &from, &to);
                let there = lstat_or_null(&dst).await?;
                if st.is_symbolic_link() {
                    return Ok(there.is_some_and(|there| there.is_symbolic_link()));
                }
                let Some(there) = there else {
                    return Ok(false);
                };
                if !there.is_file() || there.is_symbolic_link() || there.len() != st.len() {
                    return Ok(false);
                }
                if there.mtime_ms() - st.mtime_ms() > SAME_TIME_MS {
                    return Ok(true);
                }
                if there.mtime_ms() == st.mtime_ms() && !must_compare_bytes(&st, since) {
                    return Ok(true);
                }
                Ok(same_content(&at, &dst).await.unwrap_or(false))
            }
            .boxed()
        },
    )
}

/// A free "<path>.playout-old" name (then -2, -3…).
async fn free_old_name(path: &Path) -> io::Result<PathBuf> {
    let mut i: u64 = 1;
    loop {
        let suffix = if i == 1 {
            ".playout-old".to_string()
        } else {
            format!(".playout-old-{i}")
        };
        let name = beside_name(path, &suffix);
        if lstat_or_null(&name).await?.is_none() {
            return Ok(name);
        }
        i += 1;
    }
}

/// Moves the Emulation folder `from` to `to`; see the module comment.
pub async fn move_emulation_folder(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    options: MoveFolderOptions,
) -> anyhow::Result<MoveOutcome> {
    let (from, to) = (from.as_ref(), to.as_ref());
    // Never a folder that is itself a link: only the link would move, the files would stay where it points.
    if lstat_or_null(from)
        .await?
        .is_some_and(|st| st.is_symbolic_link())
    {
        return Err(anyhow!(
            "{} is a link, not the folder itself",
            from.display()
        ));
    }
    let with_since = MoveFolderOptions {
        since: Some(
            options
                .since
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
        ),
        ..options
    };
    match with_since.mode {
        MoveFolderMode::Merge => merge_into(from, to, &with_since).await,
        MoveFolderMode::Move => move_whole(from, to, &with_since).await,
    }
}

async fn journal_write(
    options: &MoveFolderOptions,
    phase: JournalPhase,
    copy: Option<CopyTotals>,
) -> anyhow::Result<()> {
    match &options.journal {
        Some(journal) => journal.write(phase, copy).await,
        None => Ok(()),
    }
}

async fn move_whole(
    from: &Path,
    to: &Path,
    options: &MoveFolderOptions,
) -> anyhow::Result<MoveOutcome> {
    let rename = options.rename.clone().unwrap_or_else(default_rename);
    let existing = lstat_or_null(to).await?;
    if let Some(existing) = &existing {
        if !existing.is_directory() || existing.is_symbolic_link() {
            return Err(anyhow!("{} is in the way", to.display()));
        }
        if !fs_hooks::readdir(to).await?.is_empty() {
            return Err(anyhow!("{} is not empty", to.display()));
        }
        tokio::fs::remove_dir(to).await?;
    }
    if let Some(parent) = to.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    check_abort(options.signal.as_ref())?;
    let nothing = CopyState::default();
    tick(options, MovePhase::Moving, &nothing, None);

    // Recorded before the rename: a PlayOut closed while the whole folder stands at the new place (setting not
    // switched yet) finds it at the next start. Another drive overwrites this with 'copying'.
    journal_write(options, JournalPhase::Renamed, None).await?;
    let mut renamed = false;
    match rename(from, to).await {
        Ok(()) => renamed = true,
        Err(err) => {
            if error_code(&err) != "EXDEV" {
                if existing.is_some() {
                    let _ = tokio::fs::create_dir(to).await;
                }
                return Err(err.into());
            }
        }
    }

    if renamed {
        let switched: anyhow::Result<()> = async {
            relink_tree(
                to,
                from,
                to,
                options.warn.clone(),
                Some(!options.lenient_relink.unwrap_or(false)),
            )
            .await?;
            tick(options, MovePhase::Switching, &nothing, None);
            (options.commit)().await
        }
        .await;
        if let Err(err) = switched {
            // Put the folder back where it was, links included. When that fails too (something made the old folder
            // again, a handle open in the new one), every file stands at `to`: the caller switches the setting there.
            if let Err(put_back) = rename(to, from).await {
                return Err(StrandedMove::new(to, err, put_back.into()).into());
            }
            // A link not pointed back would point into the new place, which is gone: the journal ('renamed') then
            // stays, and the next start points it back.
            let links_back =
                match relink_tree(from, to, from, options.warn.clone(), Some(true)).await {
                    Ok(_) => true,
                    Err(e) => {
                        warn_of(
                            options,
                            format!("links in {} could not be pointed back: {e}", from.display()),
                        );
                        false
                    }
                };
            return Err(if links_back {
                err
            } else {
                RollbackUnfinished::new(err).into()
            });
        }
        return Ok(MoveOutcome {
            renamed: true,
            left_in_old: 0,
            kept_older: 0,
            cleanup_unfinished: None,
        });
    }

    // Another drive: copy, check, put in place, switch, then remove the old folder.
    let stage = staging_dir(to);
    remove_tree(&stage).await?;
    journal_write(options, JournalPhase::Copying, None).await?;
    let mut state = CopyState::default();
    let mut manifest: CopyManifest = HashMap::new();
    let targets = targets_of(&[to, &stage]).await;
    let copied: anyhow::Result<CopyTotals> = async {
        copy_tree(
            from,
            to,
            &stage,
            options,
            &mut state,
            &mut manifest,
            &targets,
            false,
        )
        .await?;
        tick(options, MovePhase::Verifying, &state, None);
        // Files written to the old folder while the copy ran (a save, a download) are copied again.
        for _pass in 0..CATCH_UP_PASSES {
            let again = copy_tree(
                from,
                to,
                &stage,
                options,
                &mut state,
                &mut manifest,
                &targets,
                true,
            )
            .await?;
            if again == 0 {
                break;
            }
        }
        let source = measure_tree(from, None).await?;
        let totals = measure_tree(&stage, None).await?;
        if source.files != totals.files || source.bytes != totals.bytes {
            return Err(anyhow!(
                "the copy does not match the folder ({} of {} files, {} of {} bytes)",
                totals.files,
                source.files,
                totals.bytes,
                source.bytes
            ));
        }
        check_abort(options.signal.as_ref())?;
        rename(&stage, to).await?;
        Ok(totals)
    }
    .await;
    let totals = match copied {
        Ok(totals) => totals,
        Err(err) => {
            remove_tree(&stage).await?;
            return Err(err);
        }
    };
    let switched: anyhow::Result<()> = async {
        journal_write(options, JournalPhase::Copied, Some(totals)).await?;
        tick(options, MovePhase::Switching, &state, None);
        (options.commit)().await
    }
    .await;
    if let Err(err) = switched {
        // Recorded first: a PlayOut closed during this removal keeps the old folder, never the half-removed copy. (A
        // journal that cannot be written does not stop the removal: the old folder is whole and still in use.)
        if let Err(journal_err) = journal_write(options, JournalPhase::RollingBack, None).await {
            warn_of(options, format!("move journal not written: {journal_err}"));
        }
        remove_tree(to).await?;
        return Err(err);
    }
    // The setting is switched: from here on nothing fails the move (the old folder is only being emptied).
    let manifest = Arc::new(manifest);
    let since = options.since;
    let (old, new) = (from.to_path_buf(), to.to_path_buf());
    let is_copied: IsCopied = Arc::new(
        move |src: PathBuf,
              st: Stats,
              at: Option<PathBuf>|
              -> BoxFuture<'static, anyhow::Result<bool>> {
            let manifest = manifest.clone();
            let (old, new) = (old.clone(), new.clone());
            async move {
                let at = at.unwrap_or_else(|| src.clone());
                if st.is_symbolic_link() {
                    return Ok(manifest.contains_key(&manifest_key(&src)));
                }
                if !unchanged_since(&manifest, &src, &st) {
                    return Ok(false);
                }
                // Written right before or during the move, a file may have changed without its time: only the same
                // bytes.
                Ok(!must_compare_bytes(&st, since)
                    || same_content(&at, &rebase(&src, &old, &new))
                        .await
                        .unwrap_or(false))
            }
            .boxed()
        },
    );
    let (left_in_old, cleanup_unfinished) =
        clean_after_switch(from, options, &state, is_copied).await;
    Ok(MoveOutcome {
        renamed: false,
        kept_older: 0,
        left_in_old,
        cleanup_unfinished,
    })
}

/// After the switch, the old folder emptied of what the new place holds (only what is still as it was copied goes; a
/// file written meanwhile stays). Never throws: an error leaves the rest in the old folder and is reported as
/// `cleanup_unfinished` (the journal stays 'cleaning' for the next start).
async fn clean_after_switch(
    from: &Path,
    options: &MoveFolderOptions,
    state: &CopyState,
    is_copied: IsCopied,
) -> (i64, Option<bool>) {
    if let Err(err) = journal_write(options, JournalPhase::Cleaning, None).await {
        warn_of(options, format!("move journal not written: {err}"));
    }
    tick(options, MovePhase::Cleaning, state, None);
    match remove_copied_tree(from, is_copied).await {
        Ok(left_in_old) => (left_in_old, None),
        Err(err) => {
            warn_of(
                options,
                format!(
                    "the old folder {} could not be emptied: {err}",
                    from.display()
                ),
            );
            let left = measure_tree(from, None).await.map_or(0, |left| left.files);
            (left, Some(true))
        }
    }
}

enum Undo {
    Created {
        path: PathBuf,
        link: bool,
        dir: bool,
    },
    Replaced {
        path: PathBuf,
        backup: PathBuf,
    },
}

impl Undo {
    fn path(&self) -> &Path {
        match self {
            Undo::Created { path, .. } | Undo::Replaced { path, .. } => path,
        }
    }
}

/// `file.read(buffer, 0, size, pos)` until the buffer is full or the file ends.
async fn read_chunk(file: &mut tokio::fs::File, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        let read = file.read(&mut buffer[filled..]).await?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

/// Byte for byte the same (two files of the same size).
async fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    // Opened one after the other: a file that cannot be opened never leaves the other one's handle open.
    let mut ha = tokio::fs::File::open(a).await?;
    let mut hb = tokio::fs::File::open(b).await?;
    let size = 1024 * 1024;
    let mut ba = vec![0u8; size];
    let mut bb = vec![0u8; size];
    loop {
        let ra = read_chunk(&mut ha, &mut ba).await?;
        let rb = read_chunk(&mut hb, &mut bb).await?;
        if ra != rb {
            return Ok(false);
        }
        if ra == 0 {
            return Ok(true);
        }
        if ba[..ra] != bb[..rb] {
            return Ok(false);
        }
    }
}

/// A source entry whose content now stands at the new place: removed after the switch, a file only while it is
/// still as it was when copied (its size and time noted here).
struct Consumed {
    path: PathBuf,
    link: bool,
    /// Its copy at the new place (files).
    dst: Option<PathBuf>,
    size: i64,
    mtime_ms: f64,
}

impl Consumed {
    fn link(path: &Path) -> Self {
        Consumed {
            path: path.to_path_buf(),
            link: true,
            dst: None,
            size: 0,
            mtime_ms: 0.0,
        }
    }

    fn file(path: &Path, dst: &Path, st: &Stats) -> Self {
        Consumed {
            path: path.to_path_buf(),
            link: false,
            dst: Some(dst.to_path_buf()),
            size: st.len() as i64,
            mtime_ms: st.mtime_ms(),
        }
    }
}

struct Merge<'a> {
    from: &'a Path,
    to: &'a Path,
    options: &'a MoveFolderOptions,
    rename: RenameFn,
    undo: Vec<Undo>,
    consumed: Vec<Consumed>,
    state: CopyState,
    targets: Vec<PathBuf>,
    kept_older: i64,
    /// Links that stay in the old folder (the new place has another entry of that name, or the link failed there).
    links_kept: i64,
    /// What those links point at inside the old folder: it stays too, or they would dangle.
    kept_targets: Vec<PathBuf>,
}

impl Merge<'_> {
    fn visit(&mut self, src: PathBuf, dst: PathBuf) -> BoxFuture<'_, anyhow::Result<()>> {
        async move {
            check_abort(self.options.signal.as_ref())?;
            let Some(st) = lstat_or_null(&src).await? else {
                return Ok(());
            };
            let there = lstat_or_null(&dst).await?;
            if st.is_symbolic_link() {
                // A link that cannot be read fails the merge before the switch (everything is put back): whether it
                // points into the old folder, whose files it would then need, is unknown.
                let target = link_target(&src).await?;
                let next = if inside(self.from, &target) {
                    rebase(&target, self.from, self.to)
                } else {
                    target.clone()
                };
                match &there {
                    None => match make_link_like(&src, &dst, &next).await {
                        Ok(()) => {
                            self.undo.push(Undo::Created {
                                path: dst.clone(),
                                link: true,
                                dir: false,
                            });
                            self.consumed.push(Consumed::link(&src));
                            return Ok(());
                        }
                        Err(err) => warn_of(
                            self.options,
                            format!("link {} could not be made again: {err}", src.display()),
                        ),
                    },
                    Some(there) => {
                        // The new place already has this link (the same target): the old one can go. Anything else of
                        // that name there is kept, and so is the old link, so what it points at stays reachable.
                        if there.is_symbolic_link() {
                            let theirs = match link_target(&dst).await {
                                Ok(theirs) => theirs.to_string_lossy().into_owned(),
                                Err(_) => "<none>".to_string(),
                            };
                            if comparable(theirs.as_str()) == comparable_path(&next) {
                                self.consumed.push(Consumed::link(&src));
                                return Ok(());
                            }
                        }
                    }
                }
                self.links_kept += 1;
                if inside(self.from, &target) {
                    self.kept_targets.push(target);
                }
                return Ok(());
            }
            if st.is_directory() {
                // The new place itself, reached through a junction inside the old one: never merged into itself.
                if reaches_target(&src, &self.targets).await {
                    warn_of(
                        self.options,
                        format!(
                            "{} is the new place itself (through a junction): not merged",
                            src.display()
                        ),
                    );
                    return Ok(());
                }
                match &there {
                    None => {
                        tokio::fs::create_dir(&dst).await?;
                        self.undo.push(Undo::Created {
                            path: dst.clone(),
                            link: false,
                            dir: true,
                        });
                    }
                    Some(there) => {
                        if !there.is_directory() || there.is_symbolic_link() {
                            return Ok(());
                        }
                    }
                }
                for name in fs_hooks::readdir(&src).await? {
                    self.visit(src.join(&name), dst.join(&name)).await?;
                }
                return Ok(());
            }
            if !st.is_file() {
                return Ok(());
            }
            let current = relative(self.from, &src).to_string_lossy().into_owned();
            let tmp = beside_name(&dst, ".playout-new");
            let Some(there) = there else {
                remove_tree(&tmp).await?;
                let put: anyhow::Result<()> = async {
                    copy_file_keeping_times(
                        &src,
                        &tmp,
                        &st,
                        &mut self.state,
                        self.options,
                        &current,
                        None,
                    )
                    .await?;
                    (self.rename)(&tmp, &dst).await?;
                    Ok(())
                }
                .await;
                if let Err(err) = put {
                    remove_tree(&tmp).await?;
                    return Err(err);
                }
                self.undo.push(Undo::Created {
                    path: dst.clone(),
                    link: false,
                    dir: false,
                });
                self.consumed.push(Consumed::file(&src, &dst, &st));
                return Ok(());
            };
            if !there.is_file() || there.is_symbolic_link() {
                return Ok(());
            }
            // The same file on both sides only when its bytes are: saves are often of a fixed size, and a different
            // save of the same size written within FAT's 2 s step is not the same file.
            let close = (st.mtime_ms() - there.mtime_ms()).abs() <= SAME_TIME_MS;
            // An equal time proves nothing either (FAT's 2 s step, times kept from an archive): the bytes always
            // decide.
            let same = st.len() == there.len() && close && same_content(&src, &dst).await?;
            if same {
                // Nothing to copy, and the old copy can go.
                self.state.bytes_done += st.len() as i64;
                self.state.files_done += 1;
                self.consumed.push(Consumed::file(&src, &dst, &st));
                return Ok(());
            }
            // Different files: the newer wins, the other is kept (within the 2 s step the later time counts).
            let newer = if close {
                st.mtime_ms() > there.mtime_ms()
            } else {
                st.mtime_ms() - there.mtime_ms() > SAME_TIME_MS
            };
            if !newer {
                // The new place's copy is newer: kept, the old one stays in the old folder.
                return Ok(());
            }
            remove_tree(&tmp).await?;
            if let Err(err) = copy_file_keeping_times(
                &src,
                &tmp,
                &st,
                &mut self.state,
                self.options,
                &current,
                None,
            )
            .await
            {
                remove_tree(&tmp).await?;
                return Err(err);
            }
            let aside: anyhow::Result<PathBuf> = async {
                let backup = free_old_name(&dst).await?;
                if let Some(journal) = &self.options.journal {
                    journal.replacing(&dst, &backup).await?;
                }
                (self.rename)(&dst, &backup).await?;
                Ok(backup)
            }
            .await;
            let backup = match aside {
                Ok(backup) => backup,
                Err(err) => {
                    remove_tree(&tmp).await?;
                    return Err(err);
                }
            };
            self.undo.push(Undo::Replaced {
                path: dst.clone(),
                backup,
            });
            if let Err(err) = (self.rename)(&tmp, &dst).await {
                remove_tree(&tmp).await?;
                return Err(err.into());
            }
            self.kept_older += 1;
            self.consumed.push(Consumed::file(&src, &dst, &st));
            Ok(())
        }
        .boxed()
    }
}

async fn merge_into(
    from: &Path,
    to: &Path,
    options: &MoveFolderOptions,
) -> anyhow::Result<MoveOutcome> {
    let rename = options.rename.clone().unwrap_or_else(default_rename);
    tokio::fs::create_dir_all(to).await?;
    journal_write(options, JournalPhase::Merging, None).await?;
    let targets = targets_of(&[to]).await;
    let mut merge = Merge {
        from,
        to,
        options,
        rename: rename.clone(),
        undo: Vec::new(),
        consumed: Vec::new(),
        state: CopyState::default(),
        targets,
        kept_older: 0,
        links_kept: 0,
        kept_targets: Vec::new(),
    };

    let merged: anyhow::Result<()> = async {
        merge.visit(from.to_path_buf(), to.to_path_buf()).await?;
        tick(options, MovePhase::Switching, &merge.state, None);
        (options.commit)().await
    }
    .await;
    if let Err(err) = merged {
        // Back as it was: what was added goes, what was replaced comes back.
        let mut undo_failed = 0;
        for step in merge.undo.iter().rev() {
            let undone: anyhow::Result<()> = async {
                match step {
                    // Renamed straight over the new copy (a rename replaces a file; a read-only copy is made writable
                    // first): the target's own file is never left only under its *.playout-old name, even when this
                    // rename fails.
                    Undo::Replaced { path, backup } => {
                        rename_over(backup, path, Some(rename.clone())).await?;
                    }
                    Undo::Created {
                        path, link: true, ..
                    } => remove_link(path).await?,
                    Undo::Created {
                        path, dir: true, ..
                    } => {
                        let _ = tokio::fs::remove_dir(path).await;
                    }
                    Undo::Created { path, .. } => {
                        rm(
                            path,
                            RmOptions {
                                force: true,
                                ..Default::default()
                            },
                        )
                        .await?;
                    }
                }
                Ok(())
            }
            .await;
            if let Err(undo_err) = undone {
                undo_failed += 1;
                warn_of(
                    options,
                    format!("could not undo {}: {undo_err}", step.path().display()),
                );
            }
        }
        // The journal ('merging', with what was replaced) then stays: the next start puts the rest back.
        return Err(if undo_failed > 0 {
            RollbackUnfinished::new(err).into()
        } else {
            err
        });
    }

    // The setting is switched: from here on nothing fails the move (the old folder is only being emptied).
    if let Err(err) = journal_write(options, JournalPhase::Cleaning, None).await {
        warn_of(options, format!("move journal not written: {err}"));
    }
    tick(options, MovePhase::Cleaning, &merge.state, None);
    let mut not_removed: i64 = 0;
    for entry in &merge.consumed {
        // Ok(true): nothing of it is left in the old folder.
        let removed: anyhow::Result<bool> = async {
            // What a link that stays points at stays too.
            if merge
                .kept_targets
                .iter()
                .any(|target| inside(target, &entry.path))
            {
                return Ok(lstat_or_null(&entry.path).await?.is_none());
            }
            if entry.link {
                remove_link(&entry.path).await?;
                return Ok(true);
            }
            // Written to since it was copied (a save during the merge): that newer copy stays in the old folder. A
            // file written right before or during the merge may have changed without its time: removed only when its
            // bytes are those of the copy at the new place.
            if lstat_or_null(&entry.path).await?.is_none() {
                return Ok(true);
            }
            let (size, mtime_ms, dst, since) =
                (entry.size, entry.mtime_ms, entry.dst.clone(), options.since);
            let unchanged =
                move |at: PathBuf, now: Stats| -> BoxFuture<'static, anyhow::Result<bool>> {
                    let dst = dst.clone();
                    async move {
                        if now.len() as i64 != size || now.mtime_ms() != mtime_ms {
                            return Ok(false);
                        }
                        if !must_compare_bytes(&now, since) {
                            return Ok(true);
                        }
                        Ok(match dst {
                            Some(dst) => same_content(&at, &dst).await.unwrap_or(false),
                            None => false,
                        })
                    }
                    .boxed()
                };
            Ok(removed_for_good(&entry.path, &unchanged).await)
        }
        .await;
        if !matches!(removed, Ok(true)) {
            not_removed += 1;
        }
    }
    let mut left = not_removed;
    let mut cleanup_unfinished = false;
    let emptied: anyhow::Result<()> = async {
        remove_empty_folders(from.to_path_buf()).await?;
        if lstat_or_null(from).await?.is_some() {
            left = left.max(measure_tree(from, None).await?.files);
        }
        Ok(())
    }
    .await;
    if let Err(err) = emptied {
        warn_of(
            options,
            format!(
                "the old folder {} could not be emptied: {err}",
                from.display()
            ),
        );
        cleanup_unfinished = true;
    }
    Ok(MoveOutcome {
        renamed: false,
        left_in_old: left + merge.links_kept,
        kept_older: merge.kept_older,
        cleanup_unfinished: cleanup_unfinished.then_some(true),
    })
}

/// The file calls of the move that the TypeScript tests replaced with `vi.spyOn(fs, ...)`: each goes through here, so
/// a test can stand in for one (an EPERM on `symlink`, a lock on `rename`, ...) on its own thread.
///
/// PORT-NOTE: this seam is new. The hooks are per thread (a `#[tokio::test]` runs its whole runtime on the test's
/// thread, so tests running side by side never see each other's); outside tests nothing installs any and every call
/// goes straight to the file system. `write_file` is here for the move service's journal (`emulation_move_service`),
/// whose tests replace `fs.writeFile` the same way.
pub mod fs_hooks {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use futures::future::BoxFuture;

    use super::LinkKind;
    use crate::util::fs::Stats;

    /// `fs.symlink(target, path, type)`.
    pub type SymlinkHook =
        Arc<dyn Fn(PathBuf, PathBuf, LinkKind) -> BoxFuture<'static, io::Result<()>> + Send + Sync>;
    /// `fs.rename(from, to)` and `fs.copyFile(from, to)`.
    pub type TwoPathsHook =
        Arc<dyn Fn(PathBuf, PathBuf) -> BoxFuture<'static, io::Result<()>> + Send + Sync>;
    /// `fs.stat(path)` and `fs.lstat(path)`.
    pub type StatHook = Arc<dyn Fn(PathBuf) -> BoxFuture<'static, io::Result<Stats>> + Send + Sync>;
    /// `fs.readdir(path)`.
    pub type ReaddirHook =
        Arc<dyn Fn(PathBuf) -> BoxFuture<'static, io::Result<Vec<OsString>>> + Send + Sync>;
    /// `fs.writeFile(path, data)`.
    pub type WriteFileHook =
        Arc<dyn Fn(PathBuf, Vec<u8>) -> BoxFuture<'static, io::Result<()>> + Send + Sync>;

    /// What stands in for the file calls on this thread; a call whose hook is `None` is the real one. A hook that
    /// only wants to fail some calls runs the real one (`real_symlink`, `real_rename`, ...) for the others.
    #[derive(Clone, Default)]
    pub struct FsHooks {
        pub symlink: Option<SymlinkHook>,
        pub rename: Option<TwoPathsHook>,
        pub stat: Option<StatHook>,
        pub lstat: Option<StatHook>,
        pub readdir: Option<ReaddirHook>,
        pub copy_file: Option<TwoPathsHook>,
        pub write_file: Option<WriteFileHook>,
    }

    thread_local! {
        static HOOKS: RefCell<FsHooks> = RefCell::new(FsHooks::default());
    }

    /// Puts the real file calls back when dropped (`vi.restoreAllMocks()`).
    #[must_use = "the hooks are removed when the guard is dropped"]
    pub struct FsHooksGuard(());

    impl Drop for FsHooksGuard {
        fn drop(&mut self) {
            restore();
        }
    }

    /// Replaces this thread's hooks (`vi.spyOn(fs, ...)`).
    pub fn install(hooks: FsHooks) -> FsHooksGuard {
        HOOKS.with(|slot| *slot.borrow_mut() = hooks);
        FsHooksGuard(())
    }

    /// Removes this thread's hooks.
    pub fn restore() {
        HOOKS.with(|slot| *slot.borrow_mut() = FsHooks::default());
    }

    fn current() -> FsHooks {
        HOOKS.with(|slot| slot.borrow().clone())
    }

    pub async fn symlink(target: &Path, path: &Path, kind: LinkKind) -> io::Result<()> {
        let hook = current().symlink;
        match hook {
            Some(hook) => hook(target.to_path_buf(), path.to_path_buf(), kind).await,
            None => real_symlink(target, path, kind).await,
        }
    }

    pub async fn rename(from: &Path, to: &Path) -> io::Result<()> {
        let hook = current().rename;
        match hook {
            Some(hook) => hook(from.to_path_buf(), to.to_path_buf()).await,
            None => real_rename(from, to).await,
        }
    }

    pub async fn stat(path: &Path) -> io::Result<Stats> {
        let hook = current().stat;
        match hook {
            Some(hook) => hook(path.to_path_buf()).await,
            None => real_stat(path).await,
        }
    }

    pub async fn lstat(path: &Path) -> io::Result<Stats> {
        let hook = current().lstat;
        match hook {
            Some(hook) => hook(path.to_path_buf()).await,
            None => real_lstat(path).await,
        }
    }

    pub async fn readdir(path: &Path) -> io::Result<Vec<OsString>> {
        let hook = current().readdir;
        match hook {
            Some(hook) => hook(path.to_path_buf()).await,
            None => real_readdir(path).await,
        }
    }

    pub async fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
        let hook = current().copy_file;
        match hook {
            Some(hook) => hook(from.to_path_buf(), to.to_path_buf()).await,
            None => real_copy_file(from, to).await,
        }
    }

    pub async fn write_file(path: &Path, data: &[u8]) -> io::Result<()> {
        let hook = current().write_file;
        match hook {
            Some(hook) => hook(path.to_path_buf(), data.to_vec()).await,
            None => real_write_file(path, data).await,
        }
    }

    /// `fs.createReadStream(path)` (never replaced by a test).
    pub(super) async fn create_read_stream(path: &Path) -> io::Result<tokio::fs::File> {
        tokio::fs::File::open(path).await
    }

    /// `fs.createWriteStream(path)` (never replaced by a test).
    pub(super) async fn create_write_stream(path: &Path) -> io::Result<tokio::fs::File> {
        tokio::fs::File::create(path).await
    }

    pub async fn real_rename(from: &Path, to: &Path) -> io::Result<()> {
        tokio::fs::rename(from, to).await
    }

    pub async fn real_stat(path: &Path) -> io::Result<Stats> {
        tokio::fs::metadata(path).await
    }

    /// PORT-NOTE: a folder a volume is mounted on (a junction to `\\?\Volume{...}\`) is a link to Rust's std, but
    /// Node's `lstat` (libuv) follows it and answers a plain folder: its files are copied like any others, where a link
    /// made again would point nowhere (no path names what it points at).
    pub async fn real_lstat(path: &Path) -> io::Result<Stats> {
        let st = tokio::fs::symlink_metadata(path).await?;
        if cfg!(windows) && st.file_type().is_symlink() {
            if let Ok(target) = tokio::fs::read_link(path).await {
                if target.to_string_lossy().starts_with(r"\\?\Volume{") {
                    return tokio::fs::metadata(path).await;
                }
            }
        }
        Ok(st)
    }

    pub async fn real_readdir(path: &Path) -> io::Result<Vec<OsString>> {
        let mut entries = tokio::fs::read_dir(path).await?;
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            names.push(entry.file_name());
        }
        Ok(names)
    }

    pub async fn real_copy_file(from: &Path, to: &Path) -> io::Result<()> {
        tokio::fs::copy(from, to).await.map(|_| ())
    }

    pub async fn real_write_file(path: &Path, data: &[u8]) -> io::Result<()> {
        tokio::fs::write(path, data).await
    }

    /// Node's `fs.symlink(target, path, type)`: on Windows a link to a file ('file') or a directory junction
    /// ('junction', which needs no administrator rights); elsewhere a symbolic link either way.
    pub async fn real_symlink(target: &Path, path: &Path, kind: LinkKind) -> io::Result<()> {
        let (target, path) = (target.to_path_buf(), path.to_path_buf());
        crate::main_process::spawn_blocking(move || symlink_blocking(&target, &path, kind))
            .await
            .unwrap_or_else(|join| Err(io::Error::other(join.to_string())))
    }

    #[cfg(windows)]
    fn symlink_blocking(target: &Path, path: &Path, kind: LinkKind) -> io::Result<()> {
        match kind {
            LinkKind::File => std::os::windows::fs::symlink_file(target, path),
            // Node resolves a junction's target to an absolute path.
            LinkKind::Junction => junction::create(&crate::util::paths::resolve(target), path),
        }
    }

    #[cfg(unix)]
    fn symlink_blocking(target: &Path, path: &Path, _kind: LinkKind) -> io::Result<()> {
        std::os::unix::fs::symlink(target, path)
    }

    #[cfg(not(any(windows, unix)))]
    fn symlink_blocking(_target: &Path, _path: &Path, _kind: LinkKind) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "links are not supported on this platform",
        ))
    }

    /// An NTFS directory junction, made the way libuv makes one for `fs.symlink(target, path, 'junction')`: an empty
    /// folder given a mount-point reparse point.
    #[cfg(windows)]
    mod junction {
        use std::ffi::c_void;
        use std::io;
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use std::path::Path;

        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        /// The most a reparse point's data may be (MAXIMUM_REPARSE_DATA_BUFFER_SIZE).
        const MAX_REPARSE_BYTES: usize = 16 * 1024;

        #[link(name = "kernel32")]
        extern "system" {
            fn DeviceIoControl(
                device: *mut c_void,
                control_code: u32,
                in_buffer: *const c_void,
                in_buffer_size: u32,
                out_buffer: *mut c_void,
                out_buffer_size: u32,
                bytes_returned: *mut u32,
                overlapped: *mut c_void,
            ) -> i32;
        }

        /// `target` without a `\\?\` prefix, separators as backslashes, none doubled, none at the end; a
        /// network folder `\\server\share` as `UNC\server\share` (Node's `toNamespacedPath`).
        fn clean(target: &Path) -> Vec<u16> {
            let wide: Vec<u16> = target.as_os_str().encode_wide().collect();
            let prefix: Vec<u16> = r"\\?\".encode_utf16().collect();
            let network: Vec<u16> = r"\\".encode_utf16().collect();
            let (slash, backslash) = (u16::from(b'/'), u16::from(b'\\'));
            let mut out: Vec<u16> = Vec::with_capacity(wide.len() + 3);
            let rest = if wide.starts_with(&prefix) {
                &wide[prefix.len()..]
            } else {
                if wide.starts_with(&network) {
                    out.extend("UNC".encode_utf16());
                }
                &wide[..]
            };
            let mut add_slash = false;
            for &unit in rest {
                if unit == slash || unit == backslash {
                    add_slash = true;
                    continue;
                }
                if add_slash {
                    out.push(backslash);
                    add_slash = false;
                }
                out.push(unit);
            }
            out
        }

        pub(super) fn create(target: &Path, path: &Path) -> io::Result<()> {
            let backslash = u16::from(b'\\');
            let cleaned = clean(target);
            // The substitute name (what the system follows): \??\<target>\ ; the print name (what is shown): <target>,
            // with its separator kept only for a drive's root (C:\).
            let mut substitute: Vec<u16> = r"\??\".encode_utf16().collect();
            substitute.extend_from_slice(&cleaned);
            substitute.push(backslash);
            let mut print = cleaned.clone();
            if print.len() == 2 {
                print.push(backslash);
            }
            let substitute_bytes = substitute.len() * 2;
            let print_bytes = print.len() * 2;
            // The four name fields, then both names, each with its terminating NUL.
            let data_length = 8 + substitute_bytes + 2 + print_bytes + 2;
            if 8 + data_length > MAX_REPARSE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the junction's target is too long",
                ));
            }
            let mut buffer: Vec<u8> = Vec::with_capacity(8 + data_length);
            buffer.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
            buffer.extend_from_slice(&(data_length as u16).to_le_bytes());
            buffer.extend_from_slice(&0u16.to_le_bytes());
            buffer.extend_from_slice(&0u16.to_le_bytes());
            buffer.extend_from_slice(&(substitute_bytes as u16).to_le_bytes());
            buffer.extend_from_slice(&((substitute_bytes + 2) as u16).to_le_bytes());
            buffer.extend_from_slice(&(print_bytes as u16).to_le_bytes());
            for unit in substitute.iter().chain(std::iter::once(&0u16)) {
                buffer.extend_from_slice(&unit.to_le_bytes());
            }
            for unit in print.iter().chain(std::iter::once(&0u16)) {
                buffer.extend_from_slice(&unit.to_le_bytes());
            }

            // Fails when something stands at `path` already (EEXIST), as Node's does.
            std::fs::create_dir(path)?;
            let made = (|| {
                let folder = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(path)?;
                let mut returned: u32 = 0;
                // SAFETY: `folder` is an open handle for the whole call; `buffer` is a live allocation of the length
                // given; no output buffer and no overlapped structure are passed, and `returned` outlives the call.
                let ok = unsafe {
                    DeviceIoControl(
                        folder.as_raw_handle(),
                        FSCTL_SET_REPARSE_POINT,
                        buffer.as_ptr().cast(),
                        buffer.len() as u32,
                        std::ptr::null_mut(),
                        0,
                        &mut returned,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            })();
            if made.is_err() {
                // The empty folder made for it goes again.
                let _ = std::fs::remove_dir(path);
            }
            made
        }
    }
}
