//! Puts a newer build over an installed emulator folder, the way the emulators' own updaters do: every file of the new
//! build replaces the installed one, and everything else in the folder (settings, saves, the junctions into the data
//! Emulation folder) stays. docs/emulator-setup.md, "Updates". (Port of `src/main/emulator-setup/overlay.ts`.)
//!
//! - A file listed by `keep` that is already installed is not replaced (the user's settings shipped as defaults).
//! - A folder or file that is a junction or symbolic link in the installed folder is never written through: it points
//!   into the data Emulation folder (saves, BIOS), so the build's files under it are left out.
//! - Each replaced file is first moved into `backup_dir` (same volume: a rename), so `undo` puts the folder back
//!   exactly as it was when a step fails; `commit` deletes the backup.
//! - Every step is written to a journal (`<backup_dir>.journal`) before it is made. PlayOut closed half-way leaves the
//!   journal and the backup: `recover_overlay` puts the folder back from them (at the next start, and before the next
//!   update of that folder). A backup is never deleted while one of its files could not be put back.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexSet;
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::emulation::emulation_move::fs_hooks;
use crate::i18n::t_main;
use crate::util::fs::{error_code, rename_retry, RenameRetryOptions, Stats, RM_RETRY};
use crate::util::paths::resolve;
use crate::util::real_fs::{rm, RmOptions};

/// `(rel) => boolean`: whether the installed file at the relative path `rel` is kept.
pub type KeepRule = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone, Default)]
pub struct OverlayOptions {
    /// Relative paths (with `\` or `/`, any case) not replaced when they are already installed.
    pub keep: Option<KeepRule>,
    /// Where replaced files are moved until commit or undo.
    pub backup_dir: PathBuf,
}

impl fmt::Debug for OverlayOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OverlayOptions")
            .field("keep", &self.keep.as_ref().map(|_| "<fn>"))
            .field("backup_dir", &self.backup_dir)
            .finish()
    }
}

/// An overlay that was made: what it did, and how to undo or keep it.
#[derive(Debug)]
pub struct Overlay {
    /// Files that replaced an installed one, and new files.
    pub replaced: u32,
    pub added: u32,
    /// Relative paths left out: kept settings and paths under a link.
    pub skipped: Vec<String>,
    target: PathBuf,
    backup_dir: PathBuf,
    steps: Vec<Step>,
}

impl Overlay {
    /// Puts the folder back as it was. True when every file went back (the backup is then deleted); false when one
    /// could not (the backup and its journal are kept, for recover_overlay). Never fails.
    pub async fn undo(&self) -> bool {
        undo_steps(&self.target, &self.backup_dir, &self.steps).await
    }

    /// Keeps the new build: deletes the journal, then the backup. Fails (keeping both) when the journal can be
    /// neither deleted nor emptied; the caller then undoes.
    pub async fn commit(&self) -> anyhow::Result<()> {
        let journal = journal_of(&self.backup_dir);
        // The journal goes first: a commit cut short leaves a backup without one, which recover_overlay just deletes
        // (undoing from a journal whose backup is half gone would remove the new build's files). A journal that cannot
        // be deleted is emptied (an empty journal undoes nothing); one that cannot be emptied either fails, keeping
        // the backup, so the overlay can still be undone.
        if rm(&journal, RM_FILE).await.is_err() {
            tokio::fs::write(&journal, "").await?;
        }
        let _ = rm(&self.backup_dir, RM_RETRY).await;
        Ok(())
    }
}

/// `{ force: true, maxRetries: 5, retryDelay: 200 }`.
const RM_FILE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 5,
    retry_delay: 200,
};

/// `{ force: true }`.
const RM_FORCE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

/// The journal of an overlay into `backup_dir`.
pub fn journal_of(backup_dir: impl AsRef<Path>) -> PathBuf {
    let mut journal: OsString = backup_dir.as_ref().as_os_str().to_os_string();
    journal.push(".journal");
    PathBuf::from(journal)
}

/// Moves a file, riding out short antivirus locks; copies when a rename is refused (another volume).
async fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    match rename_retry(from, to, RenameRetryOptions::default()).await {
        Ok(()) => Ok(()),
        Err(err) => {
            if error_code(&err) != "EXDEV" {
                return Err(err);
            }
            tokio::fs::copy(from, to).await?;
            rm(from, RM_FILE).await
        }
    }
}

/// `fs.lstat`, as Node answers it: a folder a volume is mounted on is a plain folder, not a link.
async fn lstat_safe(path: &Path) -> Option<Stats> {
    fs_hooks::real_lstat(path).await.ok()
}

/// The steps of a journal: 'B' a file moved into the backup, 'C' a file put into the folder, 'D' a folder made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StepKind {
    B,
    C,
    D,
}

impl StepKind {
    fn as_str(self) -> &'static str {
        match self {
            StepKind::B => "B",
            StepKind::C => "C",
            StepKind::D => "D",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    kind: StepKind,
    rel: String,
}

/// `/(^|[\\/])\.\.([\\/]|$)/`
static PARENT_SEGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[\\/])\.\.([\\/]|$)").expect("static regex"));
/// `/^([a-z]:|[\\/])/i`
static ABSOLUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([a-z]:|[\\/])").expect("static regex"));

fn parse_journal(text: &str, target: &Path) -> Vec<Step> {
    let mut steps = Vec::new();
    let root = format!(
        "{}{MAIN_SEPARATOR}",
        resolve(target).to_string_lossy().to_lowercase()
    );
    // Only whole lines: a last line cut short (power loss) could name another file.
    let whole = match text.rfind('\n') {
        Some(at) => &text[..=at],
        None => "",
    };
    for line in whole.split('\n') {
        // /^([BCD])\t(.+)$/
        let line = line.strip_suffix('\r').unwrap_or(line);
        let mut chars = line.chars();
        let kind = match chars.next() {
            Some('B') => StepKind::B,
            Some('C') => StepKind::C,
            Some('D') => StepKind::D,
            _ => continue,
        };
        if chars.next() != Some('\t') {
            continue;
        }
        let rel = chars.as_str();
        if rel.is_empty() || rel.contains(['\r', '\u{2028}', '\u{2029}']) {
            continue;
        }
        // Only relative paths inside the folder (a damaged journal must not reach outside it).
        if PARENT_SEGMENT.is_match(rel) || ABSOLUTE.is_match(rel) {
            continue;
        }
        if !resolve(target.join(rel))
            .to_string_lossy()
            .to_lowercase()
            .starts_with(&root)
        {
            continue;
        }
        steps.push(Step {
            kind,
            rel: rel.to_string(),
        });
    }
    steps
}

/// Undo `steps` in `target`: new files removed, replaced files moved back from `backup_dir`, new folders removed when
/// empty. True when every backed-up file that is in the backup went back. The backup and journal are deleted only
/// then.
async fn undo_steps(target: &Path, backup_dir: &Path, steps: &[Step]) -> bool {
    let mut ok = true;
    let backed_up: IndexSet<&str> = steps
        .iter()
        .filter(|s| s.kind == StepKind::B)
        .map(|s| s.rel.as_str())
        .collect();
    for s in steps.iter().rev() {
        if s.kind != StepKind::C {
            continue;
        }
        // A replaced file's new copy goes when its backup comes back (below); a new file goes now.
        if backed_up.contains(s.rel.as_str()) {
            continue;
        }
        // A stray new file is harmless next to the old build.
        let _ = rm(target.join(&s.rel), RM_FILE).await;
    }
    for rel in backed_up.iter().rev() {
        let back = backup_dir.join(rel);
        if lstat_safe(&back).await.is_none() {
            // Never moved (closed before it was): the installed file is still there.
            continue;
        }
        let put_back = async {
            rm(target.join(rel), RM_FILE).await?;
            move_file(&back, &target.join(rel)).await
        };
        if put_back.await.is_err() {
            ok = false;
        }
    }
    for s in steps.iter().rev() {
        if s.kind == StepKind::D {
            let _ = tokio::fs::remove_dir(target.join(&s.rel)).await;
        }
    }
    if ok {
        // Every file is back: the journal can go, then the backup (now empty of files that matter).
        let _ = rm(journal_of(backup_dir), RM_FORCE).await;
        let _ = rm(backup_dir, RM_RETRY).await;
    }
    ok
}

/// What [`recover_overlay`] did: 'none' (nothing to do), 'restored', or 'incomplete'.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecoverOverlayResult {
    #[serde(rename = "none")]
    None,
    #[serde(rename = "restored")]
    Restored,
    #[serde(rename = "incomplete")]
    Incomplete,
}

impl RecoverOverlayResult {
    pub fn as_str(&self) -> &'static str {
        match self {
            RecoverOverlayResult::None => "none",
            RecoverOverlayResult::Restored => "restored",
            RecoverOverlayResult::Incomplete => "incomplete",
        }
    }
}

impl FromStr for RecoverOverlayResult {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(RecoverOverlayResult::None),
            "restored" => Ok(RecoverOverlayResult::Restored),
            "incomplete" => Ok(RecoverOverlayResult::Incomplete),
            other => Err(anyhow::anyhow!("unknown overlay recovery result: {other}")),
        }
    }
}

/// An overlay into `target` that PlayOut did not finish (closed half-way, or an undo that could not put everything
/// back): puts the folder back from the journal and the backup. Returns 'none' when there was nothing to do,
/// 'restored', or 'incomplete' (some files could not be put back; the backup is kept). A backup without a journal (from
/// a commit that was cut short) is deleted: its overlay finished. Never fails.
pub async fn recover_overlay(
    target: impl AsRef<Path>,
    backup_dir: impl AsRef<Path>,
) -> RecoverOverlayResult {
    let (target, backup_dir) = (target.as_ref(), backup_dir.as_ref());
    let text = match tokio::fs::read(journal_of(backup_dir)).await {
        Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Err(err) => {
            // Only a journal that is not there means "nothing to undo"; one that cannot be read (locked) is left, and
            // so is its backup, for the next try.
            if error_code(&err) != "ENOENT" {
                return RecoverOverlayResult::Incomplete;
            }
            None
        }
    };
    let Some(text) = text else {
        // commit deletes the journal first: a backup left without one belongs to an overlay that was kept.
        if lstat_safe(backup_dir).await.is_some() {
            let _ = rm(backup_dir, RM_RETRY).await;
        }
        return RecoverOverlayResult::None;
    };
    if undo_steps(target, backup_dir, &parse_journal(&text, target)).await {
        RecoverOverlayResult::Restored
    } else {
        RecoverOverlayResult::Incomplete
    }
}

/// The walk of [`overlay_folder`]: its folders, and what it did so far.
struct Walk<'a> {
    source: &'a Path,
    target: &'a Path,
    backup_dir: &'a Path,
    journal: &'a Path,
    keep: Option<&'a KeepRule>,
    steps: Vec<Step>,
    skipped: Vec<String>,
    replaced: u32,
    added: u32,
}

impl Walk<'_> {
    async fn record(&mut self, kind: StepKind, rel: &str) -> io::Result<()> {
        self.steps.push(Step {
            kind,
            rel: rel.to_string(),
        });
        let mut journal = tokio::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.journal)
            .await?;
        journal
            .write_all(format!("{}\t{rel}\n", kind.as_str()).as_bytes())
            .await?;
        journal.flush().await
    }

    fn walk(&mut self, rel: String) -> BoxFuture<'_, io::Result<()>> {
        async move {
            let folder = if rel.is_empty() {
                self.source.to_path_buf()
            } else {
                self.source.join(&rel)
            };
            let mut entries: Vec<(String, Option<std::fs::FileType>)> = Vec::new();
            let mut reader = tokio::fs::read_dir(&folder).await?;
            while let Some(entry) = reader.next_entry().await? {
                let name = entry.file_name().to_string_lossy().into_owned();
                entries.push((name, entry.file_type().await.ok()));
            }
            for (name, file_type) in entries {
                let child_rel = if rel.is_empty() {
                    name
                } else {
                    format!("{rel}{MAIN_SEPARATOR}{name}")
                };
                let from = self.source.join(&child_rel);
                let to = self.target.join(&child_rel);
                let there = lstat_safe(&to).await;
                if there.as_ref().is_some_and(|st| st.file_type().is_symlink()) {
                    // A junction or link (into the data Emulation folder): never written through.
                    self.skipped.push(child_rel);
                    continue;
                }
                if file_type.is_some_and(|t| t.is_dir()) {
                    match &there {
                        None => {
                            self.record(StepKind::D, &child_rel).await?;
                            tokio::fs::create_dir(&to).await?;
                        }
                        Some(st) if !st.is_dir() => {
                            self.skipped.push(child_rel);
                            continue;
                        }
                        Some(_) => {}
                    }
                    self.walk(child_rel).await?;
                } else if file_type.is_some_and(|t| t.is_file()) {
                    if let Some(st) = &there {
                        if !st.is_file() || self.keep.is_some_and(|keep| keep(&child_rel)) {
                            self.skipped.push(child_rel);
                            continue;
                        }
                        let back = self.backup_dir.join(&child_rel);
                        if let Some(parent) = back.parent() {
                            tokio::fs::create_dir_all(parent).await?;
                        }
                        self.record(StepKind::B, &child_rel).await?;
                        move_file(&to, &back).await?;
                        self.replaced += 1;
                    } else {
                        self.added += 1;
                    }
                    // Recorded before the move: a half-written file is removed by undo too.
                    self.record(StepKind::C, &child_rel).await?;
                    move_file(&from, &to).await?;
                }
            }
            Ok(())
        }
        .boxed()
    }
}

/// Copy (move) every file of `source` over `target`. On an error the folder is put back first, then it fails. Fails
/// at once, touching nothing, when an earlier overlay of this folder left a backup it could not put back.
pub async fn overlay_folder(
    source: impl AsRef<Path>,
    target: impl AsRef<Path>,
    options: OverlayOptions,
) -> anyhow::Result<Overlay> {
    let (source, target) = (source.as_ref(), target.as_ref());
    let backup_dir = options.backup_dir.as_path();
    let journal = journal_of(backup_dir);
    if recover_overlay(target, backup_dir).await == RecoverOverlayResult::Incomplete {
        return Err(anyhow::anyhow!(t_main(
            "mainEmulatorSetup.update.earlierKept",
            Some(&translate_vars! { "folder" => backup_dir.to_string_lossy() }),
        )));
    }
    if let Some(parent) = journal.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&journal, "").await?;

    let mut walk = Walk {
        source,
        target,
        backup_dir,
        journal: &journal,
        keep: options.keep.as_ref(),
        steps: Vec::new(),
        skipped: Vec::new(),
        replaced: 0,
        added: 0,
    };
    let walked = walk.walk(String::new()).await;
    let Walk {
        steps,
        skipped,
        replaced,
        added,
        ..
    } = walk;
    if let Err(err) = walked {
        let back = undo_steps(target, backup_dir, &steps).await;
        if !back {
            let text = t_main(
                "mainEmulatorSetup.update.notPutBack",
                Some(&translate_vars! {
                    "error" => err.to_string(),
                    "folder" => backup_dir.to_string_lossy(),
                }),
            );
            return Err(anyhow::Error::new(err).context(text));
        }
        return Err(err.into());
    }
    Ok(Overlay {
        replaced,
        added,
        skipped,
        target: target.to_path_buf(),
        backup_dir: backup_dir.to_path_buf(),
        steps,
    })
}

/// `/[\\/]+/g`
static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\\/]+").expect("static regex"));

/// A keep rule from patterns: a pattern ending in `/` keeps every file under that folder, otherwise it names one file.
/// Case-insensitive; `\` and `/` are the same.
pub fn keep_rule<S: AsRef<str>>(patterns: &[S]) -> KeepRule {
    fn norm(p: &str) -> String {
        let slashed = SEPARATORS.replace_all(p, "/");
        slashed.strip_prefix('/').unwrap_or(&slashed).to_lowercase()
    }
    let is_dir = |p: &str| p.ends_with(['\\', '/']);
    let dirs: Vec<String> = patterns
        .iter()
        .map(AsRef::as_ref)
        .filter(|p| is_dir(p))
        .map(norm)
        .collect();
    let files: std::collections::HashSet<String> = patterns
        .iter()
        .map(AsRef::as_ref)
        .filter(|p| !is_dir(p))
        .map(norm)
        .collect();
    Arc::new(move |rel: &str| {
        let r = norm(&rel.split(MAIN_SEPARATOR).collect::<Vec<_>>().join("/"));
        files.contains(&r) || dirs.iter().any(|d| r.starts_with(d.as_str()))
    })
}
