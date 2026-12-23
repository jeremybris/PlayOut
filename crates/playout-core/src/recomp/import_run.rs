//! Settings › Recompilations › Import (`import.rs` finds the folders): the preview of what was found, then moving
//! each confirmed folder into the Recompilations folder and writing PlayOut's install record for it, so the game
//! shows the recompilation as installed (port of `src/main/recomp/import-run.ts`).
//!
//! The move is the Emulation folder's (`emulation/emulation_move.rs`): one rename on the same drive; on another
//! drive a copy beside the target that is checked, renamed into place, and only then is the record written and the
//! old files deleted (a file written meanwhile stays in the old folder). Any failure before the record is written
//! puts everything back: the folder stays where it was. A journal (`<root>\.playout\import-journal.json`) records
//! each move before it starts, so a PlayOut closed half-way finishes or undoes it at the next start (recover). An
//! import waits for that recovery, and the recovery only removes the journal entries it finished.
//!
//! Never: a folder not in the last preview, a folder that is a link, a folder PlayOut or Windows needs where it is
//! (the Emulation folder, PlayOut's own folders, the user's profile folders, a drive), a recompilation already
//! installed or being installed, updated, started or played, a target that holds something, a folder a running
//! program was started from (or while the running programs cannot be listed), or while the other launcher is open.
//! The other launcher's own records are not touched (it simply finds the folder gone). Saves in the folder move with
//! it; saves elsewhere stay where they are (the save search finds them).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use playout_shared::recomp::{
    InstalledRecomp, InstalledRecompVerified, RecompEntry, RecompExeChosen, RecompImportChoice,
    RecompImportFailure, RecompImportItem, RecompImportLauncher, RecompImportMatch,
    RecompImportPhase, RecompImportProgress, RecompImportRequest, RecompImportResult,
    RecompImportScan, RecompImported, RecompImportedFrom,
};
use playout_shared::translate_vars;

use super::catalog::RecompCatalog;
use super::gamefiles::DeveloperProfile;
use super::import::{
    basename, detect_import, locale_compare, match_candidate, only_launcher_leftovers, rebase_into,
    rewrite_old_paths, utf16_len, ImportCandidate, ImportRefused,
};
use super::install::{
    default_free_space, dir_size, find_exe, format_bytes, list_files, safe_recomp_folder,
    ListFilesOptions,
};
use super::releases::{same_tag, sha256_from_digest, GhRelease};
use super::state::{default_cloud_state, recomp_playout_dir, RecompManifest, RecompState};
use super::titles::normalize_game_title;
use crate::emulation::emulation_move::{
    copied_to, measure_tree, move_emulation_folder, relink_tree, remove_copied_tree, remove_tree,
    staging_dir, CommitFn, CopyTotals, JournalPhase, MoveCancelled, MoveFolderMode,
    MoveFolderOptions, MoveJournal, MoveProgressTick, ProgressFn, RollbackUnfinished, StrandedMove,
    WarnFn,
};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::{
    error_code, is_missing, rename_retry, RenameFn, RenameRetryOptions, StatsExt,
};
use crate::util::paths::{is_inside, normalize_path, resolve};

/// A process as the process monitor lists it (only what the checks need).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportProcess {
    pub name: String,
    pub path: Option<String>,
}

/// Folders an import never takes (`ImportRunDeps::protected_dirs`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportProtectedDirs {
    /// Never a folder that is, holds or is inside one of these (the Emulation folder, PlayOut's own folders).
    pub inside: Vec<String>,
    /// Never a folder that is or holds one of these (the user's profile, Documents, Desktop, Downloads).
    pub holds: Vec<String>,
}

/// `(dir) => Promise<number | null>`: the free space of a drive.
pub type FreeSpaceFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<u64>> + Send + Sync>;

// PORT-NOTE: the members that are optional in the TypeScript (`processes?`, `protectedDirs?`, `ready?`, `now?`,
// `rename?`, `freeSpace?`) have a default here that stands for "absent".
#[async_trait]
pub trait ImportRunDeps: Send + Sync {
    async fn root(&self) -> anyhow::Result<PathBuf>;
    async fn state(&self) -> anyhow::Result<Arc<dyn RecompState>>;
    fn catalog(&self) -> Option<Arc<RecompCatalog>>;
    /// Installing, updating, being played or started in PlayOut.
    fn busy(&self, id: &str) -> bool;
    /// Every running process (None: not checked). A list that cannot be read (an error) stops the move: whether a
    /// program runs from the folder is then unknown.
    async fn processes(&self) -> Option<anyhow::Result<Vec<ImportProcess>>> {
        None
    }
    /// Folders never taken (a drive's top folder never is either). None: only the drive rule.
    async fn protected_dirs(&self) -> Option<anyhow::Result<ImportProtectedDirs>> {
        None
    }
    /// The catalog loaded (recovery may need a recompilation's entry); by default: the catalog as it is.
    async fn ready(&self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn releases_of(&self, entry: &RecompEntry) -> anyhow::Result<Vec<GhRelease>>;
    async fn read_profile(&self, dir: &Path) -> anyhow::Result<Option<DeveloperProfile>>;
    /// After the imports: look for the saves, match the library again, tell the renderer.
    async fn after_import(&self, ids: &[String]) -> anyhow::Result<()>;
    fn emit(&self, p: RecompImportProgress);
    fn log(&self) -> &Logger;
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
    /// Seam (tests): fs.rename with retries (an EXDEV acts out another drive).
    fn rename(&self) -> Option<RenameFn> {
        None
    }
    /// Seam (tests): the free space of a drive.
    fn free_space(&self) -> Option<FreeSpaceFn> {
        None
    }
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

/// The other launcher's process, by its program's name.
fn launcher_process(launcher: RecompImportLauncher) -> &'static Regex {
    static QUIVER: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)^(quiverlauncher|githublauncher)\.exe$"));
    static RECOMPLAUNCHER: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)^recomp[\s\x{FEFF}_-]*launcher[^\n\r\x{2028}\x{2029}]*\.exe$"));
    static DECOMPBUDDY: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)^decomp[\s\x{FEFF}_-]*buddy[^\n\r\x{2028}\x{2029}]*\.exe$"));
    static PLAYOUT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^playout\.exe$"));
    match launcher {
        RecompImportLauncher::Quiver => &QUIVER,
        RecompImportLauncher::Recomplauncher => &RECOMPLAUNCHER,
        RecompImportLauncher::Decompbuddy => &DECOMPBUDDY,
        RecompImportLauncher::Playout => &PLAYOUT,
    }
}

pub fn launcher_name(l: RecompImportLauncher) -> String {
    t_main(&format!("mainRecomp.import.launcher.{}", l.as_str()), None)
}

/// A string of `mainRecomp.import`.
fn text(key: &str) -> String {
    t_main(&format!("mainRecomp.import.{key}"), None)
}

fn message(err: &anyhow::Error) -> String {
    err.to_string()
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Whether `a` is `b` or inside it (paths compared as Windows does).
fn same_or_inside(b: impl AsRef<Path>, a: impl AsRef<Path>) -> bool {
    normalize_path(a.as_ref()) == normalize_path(b.as_ref()) || is_inside(b, a)
}

static CAMEL_STEP: LazyLock<Regex> = LazyLock::new(|| re(r"([a-z0-9])([A-Z])"));
static NOT_ALNUM: LazyLock<Regex> = LazyLock::new(|| re(r"[^A-Za-z0-9]+"));
static FILLER_WORD: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(the|and|of|for|pc|port|recomp|recompiled|native)$"));

/// The words of a name (normalized), for telling whether two names speak of the same game.
fn words_of(name: &str) -> HashSet<String> {
    let spaced = CAMEL_STEP.replace_all(name, "$1 $2");
    NOT_ALNUM
        .split(&spaced)
        .map(normalize_game_title)
        .filter(|w| utf16_len(w) >= 3 && !FILLER_WORD.is_match(w))
        .collect()
}

// --- the manifest ---------------------------------------------------------------------------------------------------

async fn read_manifest(st: &Arc<dyn RecompState>) -> anyhow::Result<RecompManifest> {
    st.read().await
}

/// `st.update(fn)`: `change` mutates the copy it gets; an error writes nothing.
async fn update_manifest(
    st: &Arc<dyn RecompState>,
    change: impl FnOnce(&mut RecompManifest) -> anyhow::Result<()> + Send + 'static,
) -> anyhow::Result<()> {
    // The inherent `update` of `dyn RecompState` (a plain closure), not the trait's boxed form.
    let state: &dyn RecompState = st.as_ref();
    state.update(change).await?;
    Ok(())
}

// --- journal ------------------------------------------------------------------------------------------------------

/// One move of the journal. The entry is kept as it was read, so an entry written back is byte for byte what the
/// file held (the TypeScript wrote the parsed objects back).
#[derive(Debug, Clone)]
struct JournalEntry {
    raw: Map<String, Value>,
    from: String,
    to: String,
    recomp_id: String,
    /// A `JournalPhase` as text (an unknown one is read too, as in the TypeScript).
    phase: String,
}

impl JournalEntry {
    fn new(
        from: &str,
        to: &str,
        recomp_id: &str,
        phase: JournalPhase,
        since: i64,
        candidate: &ImportCandidate,
    ) -> Self {
        let mut raw = Map::new();
        raw.insert("from".to_string(), Value::from(from));
        raw.insert("to".to_string(), Value::from(to));
        raw.insert("recompId".to_string(), Value::from(recomp_id));
        raw.insert("phase".to_string(), Value::from(phase.as_str()));
        raw.insert("since".to_string(), Value::from(since));
        // What was read from the folder (the install record is made from it, should the folder be left at `to`).
        raw.insert(
            "candidate".to_string(),
            serde_json::to_value(candidate).unwrap_or(Value::Null),
        );
        JournalEntry {
            raw,
            from: from.to_string(),
            to: to.to_string(),
            recomp_id: recomp_id.to_string(),
            phase: phase.as_str().to_string(),
        }
    }

    fn read(value: &Value) -> Option<Self> {
        let raw = value.as_object()?;
        Some(JournalEntry {
            from: raw.get("from")?.as_str()?.to_string(),
            to: raw.get("to")?.as_str()?.to_string(),
            recomp_id: raw.get("recompId")?.as_str()?.to_string(),
            phase: raw.get("phase")?.as_str()?.to_string(),
            raw: raw.clone(),
        })
    }

    /// When the move began (`Date.now()`), when the entry says.
    fn since(&self) -> Option<i64> {
        self.raw.get("since")?.as_f64().map(|ms| ms as i64)
    }

    // PORT-NOTE: the TypeScript used whatever object the journal held; a candidate that does not read as one is no
    // candidate here (the folder is then not recorded where it stands, as for an entry without one).
    fn candidate(&self) -> Option<ImportCandidate> {
        serde_json::from_value(self.raw.get("candidate")?.clone()).ok()
    }

    fn is(&self, phase: JournalPhase) -> bool {
        self.phase == phase.as_str()
    }
}

fn journal_path(root: &Path) -> PathBuf {
    PathBuf::from(recomp_playout_dir(root)).join("import-journal.json")
}

async fn read_journal(root: &Path) -> Vec<JournalEntry> {
    let Ok(bytes) = tokio::fs::read(journal_path(root)).await else {
        return Vec::new();
    };
    let Ok(data) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    data.get("entries")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(JournalEntry::read).collect())
        .unwrap_or_default()
}

/// The imports not finished or undone yet: the folder each makes and its recompilation.
pub(crate) async fn unfinished_imports(root: &Path) -> Vec<(String, String)> {
    let entries = read_journal(root).await;
    entries.into_iter().map(|e| (e.to, e.recomp_id)).collect()
}

async fn write_journal(root: &Path, entries: Vec<JournalEntry>) -> anyhow::Result<()> {
    let file = journal_path(root);
    if entries.is_empty() {
        // `fs.rm(file, { force: true })`.
        return match tokio::fs::remove_file(&file).await {
            Ok(()) => Ok(()),
            Err(err) if is_missing(&err) => Ok(()),
            Err(err) => Err(err.into()),
        };
    }
    tokio::fs::create_dir_all(PathBuf::from(recomp_playout_dir(root))).await?;
    let mut tmp = file.clone().into_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut data = Map::new();
    data.insert("version".to_string(), Value::from(1));
    data.insert(
        "entries".to_string(),
        Value::Array(entries.into_iter().map(|e| Value::Object(e.raw)).collect()),
    );
    tokio::fs::write(&tmp, serde_json::to_string_pretty(&Value::Object(data))?).await?;
    rename_retry(&tmp, &file, RenameRetryOptions::default()).await?;
    Ok(())
}

fn journal_key(e: &JournalEntry) -> String {
    format!("{}|{}", normalize_path(&e.from), normalize_path(&e.to))
}

// --- small file helpers ---------------------------------------------------------------------------------------------

/// `fs.lstat(path).catch(() => null)` answered: something stands there.
async fn exists(path: impl AsRef<Path>) -> bool {
    tokio::fs::symlink_metadata(path.as_ref()).await.is_ok()
}

/// Whether something is in the way at `target` (a file, a folder that is not empty).
async fn target_taken(target: &Path) -> bool {
    let Ok(there) = tokio::fs::symlink_metadata(target).await else {
        return false;
    };
    if !there.is_directory() {
        return true;
    }
    // A folder that cannot be listed counts as taken.
    match tokio::fs::read_dir(target).await {
        Ok(mut entries) => !matches!(entries.next_entry().await, Ok(None)),
        Err(_) => true,
    }
}

async fn taken_names(root: &Path) -> HashSet<String> {
    let mut names = HashSet::new();
    if let Ok(mut entries) = tokio::fs::read_dir(root).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            names.insert(entry.file_name().to_string_lossy().to_lowercase());
        }
    }
    names
}

/// Node's `path.parse(dir).root`.
fn root_of(dir: &Path) -> PathBuf {
    let mut root = PathBuf::new();
    for component in dir.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => root.push(component.as_os_str()),
            _ => break,
        }
    }
    root
}

/// Node's `path.relative(dir, full)` for a `full` inside `dir`.
fn relative_inside(dir: &Path, full: &Path) -> String {
    match full.strip_prefix(resolve(dir)) {
        Ok(rest) => path_string(rest),
        Err(_) => path_string(full),
    }
}

/// Bytes on disk of a folder (None when it could not be measured).
async fn measure_dir(dir: &Path) -> Option<u64> {
    Some(dir_size(dir).await as u64)
}

fn default_rename() -> RenameFn {
    Arc::new(
        |from: &Path, to: &Path| -> BoxFuture<'static, io::Result<()>> {
            let (from, to) = (from.to_path_buf(), to.to_path_buf());
            async move { rename_retry(from, to, RenameRetryOptions::default()).await }.boxed()
        },
    )
}

fn notes_of(c: &ImportCandidate) -> Vec<String> {
    let mut notes = Vec::new();
    if c.tag.as_deref().is_none_or(str::is_empty) {
        notes.push(text("noteVersionUnknown"));
    }
    if c.installer_only {
        notes.push(text("noteInstaller"));
    }
    if c.reads_game_in_place {
        notes.push(text("noteGameInPlace"));
    }
    if let Some(backups) = c.launcher_backups.as_deref().filter(|b| !b.is_empty()) {
        notes.push(t_main(
            "mainRecomp.import.noteBackups",
            Some(&translate_vars! { "path" => backups }),
        ));
    }
    notes
}

/// Whether `dir` is, holds or is inside the Recompilations folder (never taken).
fn touches_root(root: &Path, dir: impl AsRef<Path>) -> bool {
    is_inside(root, dir.as_ref()) || is_inside(dir.as_ref(), root)
}

/// A repository's recompilation of several (a multi-game repository) named as the other launcher names it.
fn named_choice(c: &ImportCandidate, choices: &[RecompImportChoice]) -> Option<String> {
    let names: Vec<String> = std::iter::once(&c.name)
        .chain(c.other_names.iter())
        .map(|n| normalize_game_title(n))
        .filter(|n| utf16_len(n) >= 3)
        .collect();
    let named = |n: &str| -> bool {
        let norm = normalize_game_title(n);
        names
            .iter()
            .any(|w| norm == *w || (utf16_len(w) >= 6 && norm.ends_with(w.as_str())))
    };
    // By the game first (the games of one repository share the project's name), then by the recompilation's name.
    fn game_of(ch: &RecompImportChoice) -> &str {
        &ch.game
    }
    fn name_of(ch: &RecompImportChoice) -> &str {
        &ch.name
    }
    let pickers: [fn(&RecompImportChoice) -> &str; 2] = [game_of, name_of];
    for pick_of in pickers {
        let hits: Vec<&RecompImportChoice> =
            choices.iter().filter(|ch| named(pick_of(ch))).collect();
        if !hits.is_empty() {
            return if hits.len() == 1 {
                Some(hits[0].id.clone())
            } else {
                None
            };
        }
    }
    None
}

static LINK_NOT_FIXED: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^link [^\n\r\x{2028}\x{2029}]* could not be (pointed at the new folder|replaced)")
});

// --- the importer -------------------------------------------------------------------------------------------------

/// The start-up recovery while it runs.
type RecoverJob = Shared<BoxFuture<'static, Result<(), Arc<anyhow::Error>>>>;

struct Inner {
    deps: Arc<dyn ImportRunDeps>,
    /// The last preview's folders (only these may be moved), by normalized path.
    scanned: Mutex<HashMap<String, ImportCandidate>>,
    /// The run under way: its stop signal.
    active: Mutex<Option<CancellationToken>>,
    cancelled: AtomicBool,
    /// Recompilations being imported now (importing()).
    importing_ids: Mutex<HashSet<String>>,
    /// The start-up recovery while it runs: an import waits for it.
    recovering: Mutex<Option<RecoverJob>>,
    /// Serializes journal writes.
    journal_tail: tokio::sync::Mutex<()>,
}

pub struct RecompImporter {
    inner: Arc<Inner>,
}

impl Clone for RecompImporter {
    fn clone(&self) -> Self {
        RecompImporter {
            inner: Arc::clone(&self.inner),
        }
    }
}

pub fn create_recomp_importer(deps: Arc<dyn ImportRunDeps>) -> RecompImporter {
    RecompImporter {
        inner: Arc::new(Inner {
            deps,
            scanned: Mutex::new(HashMap::new()),
            active: Mutex::new(None),
            cancelled: AtomicBool::new(false),
            importing_ids: Mutex::new(HashSet::new()),
            recovering: Mutex::new(None),
            journal_tail: tokio::sync::Mutex::new(()),
        }),
    }
}

/// `finally { active = null }`, also when the run is dropped half-way.
struct ActiveGuard(Arc<Inner>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        *self.0.active.lock() = None;
    }
}

/// `finally { importingIds.delete(id) }`, also when the import is dropped half-way.
struct ImportingGuard(Arc<Inner>, String);

impl Drop for ImportingGuard {
    fn drop(&mut self) {
        self.0.importing_ids.lock().remove(&self.1);
    }
}

/// `finally { recovering = null }`.
struct RecoveringGuard(Arc<Inner>);

impl Drop for RecoveringGuard {
    fn drop(&mut self) {
        *self.0.recovering.lock() = None;
    }
}

/// The move's journal of one import.
struct ImportJournal {
    inner: Arc<Inner>,
    root: PathBuf,
    from: String,
    to: String,
    recomp_id: String,
    since: i64,
    candidate: ImportCandidate,
}

#[async_trait]
impl MoveJournal for ImportJournal {
    async fn write(&self, phase: JournalPhase, _copy: Option<CopyTotals>) -> anyhow::Result<()> {
        let entry = JournalEntry::new(
            &self.from,
            &self.to,
            &self.recomp_id,
            phase,
            self.since,
            &self.candidate,
        );
        let target = normalize_path(&self.to);
        self.inner
            .update_journal(&self.root, move |list| {
                let mut list: Vec<JournalEntry> = list
                    .into_iter()
                    .filter(|e| normalize_path(&e.to) != target)
                    .collect();
                list.push(entry);
                list
            })
            .await
    }
}

impl Inner {
    fn log(&self) -> &Logger {
        self.deps.log()
    }

    async fn update_journal(
        &self,
        root: &Path,
        change: impl FnOnce(Vec<JournalEntry>) -> Vec<JournalEntry> + Send,
    ) -> anyhow::Result<()> {
        let _turn = self.journal_tail.lock().await;
        write_journal(root, change(read_journal(root).await)).await
    }

    fn entry_of(&self, id: &str) -> Option<RecompEntry> {
        self.deps.catalog()?.entries.get(id).cloned()
    }

    fn rename_fn(&self) -> RenameFn {
        self.deps.rename().unwrap_or_else(default_rename)
    }

    /// The running programs; None when they cannot be listed.
    async fn processes(&self) -> Option<Vec<ImportProcess>> {
        match self.deps.processes().await {
            None => Some(Vec::new()),
            Some(Ok(list)) => Some(list),
            Some(Err(err)) => {
                self.log().warn(format!(
                    "recomp import: the running programs could not be listed ({})",
                    message(&err)
                ));
                None
            }
        }
    }

    /// The programs (.exe names, lowercase) in a folder: a process whose path is unknown is matched by its name.
    async fn exe_names(&self, folder: &Path) -> HashSet<String> {
        let files = list_files(
            folder,
            ListFilesOptions {
                max_depth: Some(6),
                ..Default::default()
            },
        )
        .await;
        let mut names = HashSet::new();
        for f in &files {
            let key: &str = &f.key;
            if key.to_lowercase().ends_with(".exe") {
                names.insert(key.rsplit('/').next().unwrap_or(key).to_lowercase());
            }
        }
        names
    }

    /// Why a folder cannot move now: the running programs cannot be listed, a program started from it (or, its path
    /// unknown, one of the same name as a program in it), or the launcher that made it, is running.
    async fn running_reason(
        &self,
        folder: &str,
        launcher: RecompImportLauncher,
        list: Option<&[ImportProcess]>,
    ) -> Option<String> {
        let Some(list) = list else {
            return Some(text("processesUnknown"));
        };
        let running = |program: &str| {
            t_main(
                "mainRecomp.import.running",
                Some(&translate_vars! { "program" => program }),
            )
        };
        let path_of = |p: &ImportProcess| p.path.clone().filter(|path| !path.is_empty());
        for p in list {
            if let Some(path) = path_of(p) {
                if is_inside(folder, &path) {
                    return Some(if p.name.is_empty() {
                        running(&basename(&path))
                    } else {
                        running(&p.name)
                    });
                }
            }
        }
        let unknown_path: Vec<&ImportProcess> = list
            .iter()
            .filter(|p| path_of(p).is_none() && !p.name.is_empty())
            .collect();
        if !unknown_path.is_empty() {
            let names = self.exe_names(Path::new(folder)).await;
            if let Some(hit) = unknown_path
                .iter()
                .find(|p| names.contains(&basename(&p.name).to_lowercase()))
            {
                return Some(running(&hit.name));
            }
        }
        let pattern = launcher_process(launcher);
        let open = list.iter().any(|p| {
            if p.name.is_empty() {
                pattern.is_match(&basename(p.path.as_deref().unwrap_or("")))
            } else {
                pattern.is_match(&p.name)
            }
        });
        if open {
            return Some(t_main(
                "mainRecomp.import.launcherRunning",
                Some(&translate_vars! { "launcher" => launcher_name(launcher) }),
            ));
        }
        None
    }

    /// Why a folder is never taken (a folder PlayOut or Windows needs where it is), else None.
    async fn protected_reason(&self, folder: &str) -> Option<String> {
        let dir = resolve(folder);
        let refuse = t_main(
            "mainRecomp.import.protected",
            Some(&translate_vars! { "path" => path_string(&dir) }),
        );
        if normalize_path(root_of(&dir)) == normalize_path(&dir) {
            return Some(refuse);
        }
        let dirs = match self.deps.protected_dirs().await {
            None => return None,
            Some(Ok(dirs)) => dirs,
            Some(Err(err)) => {
                self.log().warn(format!(
                    "recomp import: the protected folders could not be read ({})",
                    message(&err)
                ));
                return Some(refuse);
            }
        };
        for p in &dirs.inside {
            if !p.is_empty() && (same_or_inside(p, &dir) || is_inside(&dir, p)) {
                return Some(refuse);
            }
        }
        for p in &dirs.holds {
            if !p.is_empty() && same_or_inside(&dir, p) {
                return Some(refuse);
            }
        }
        None
    }

    async fn choice_of(
        &self,
        id: &str,
        root: &Path,
        installed: &IndexMap<String, InstalledRecomp>,
    ) -> Option<RecompImportChoice> {
        let e = self.entry_of(id)?;
        let target = root.join(safe_recomp_folder(&e));
        Some(RecompImportChoice {
            id: id.to_string(),
            name: e.name.clone(),
            game: e.game.clone(),
            console: e.console.clone(),
            installed: installed.contains_key(id),
            target_taken: target_taken(&target).await,
            target: path_string(&target),
        })
    }

    async fn scan(&self, picked: &[String]) -> anyhow::Result<RecompImportScan> {
        let root = resolve(self.deps.root().await?);
        let m = read_manifest(&self.deps.state().await?).await?;
        let installed_dirs: Vec<String> = m.installed.values().map(|r| r.dir.clone()).collect();
        let skip = |dir: &Path| {
            is_inside(&root, dir)
                || installed_dirs
                    .iter()
                    .any(|d| is_inside(d, dir) || is_inside(dir, d))
        };
        let detection = detect_import(picked, Some(&skip)).await;
        let list = self.processes().await;
        let catalog = self.deps.catalog();
        let mut items: Vec<RecompImportItem> = Vec::new();
        // The candidate of each item (same index).
        let mut found: Vec<ImportCandidate> = Vec::new();
        let mut next: HashMap<String, ImportCandidate> = HashMap::new();
        for c in detection.candidates {
            if touches_root(&root, &c.folder) {
                continue;
            }
            let matched = match_candidate(&c, catalog.as_deref());
            let mut choices: Vec<RecompImportChoice> = Vec::new();
            for id in &matched.ids {
                if let Some(choice) = self.choice_of(id, &root, &m.installed).await {
                    choices.push(choice);
                }
            }
            // One sure match is the pick; several (a multi-game repository): the one the other launcher names, else
            // the user picks; a match by name only: the user confirms it.
            let pick: Option<String> = if matched.match_ == RecompImportMatch::Title {
                choices
                    .iter()
                    .find(|ch| !ch.installed && !ch.target_taken)
                    .or_else(|| choices.first())
                    .map(|ch| ch.id.clone())
            } else if choices.len() == 1 {
                Some(choices[0].id.clone())
            } else {
                named_choice(&c, &choices)
            };
            if let Some(pick) = &pick {
                if choices.len() > 1 {
                    if let Some(at) = choices.iter().position(|ch| ch.id == *pick) {
                        let chosen = choices.remove(at);
                        choices.insert(0, chosen);
                    }
                }
            }
            let own = tokio::fs::symlink_metadata(&c.folder).await.ok();
            let blocked: Option<String> = if c.refused == Some(ImportRefused::NotWindows) {
                Some(text("notWindows"))
            } else if own.as_ref().is_some_and(|st| st.is_symbolic_link()) {
                Some(text("isLink"))
            } else {
                match self.protected_reason(&c.folder).await {
                    Some(reason) => Some(reason),
                    None => {
                        self.running_reason(&c.folder, c.launcher, list.as_deref())
                            .await
                    }
                }
            };
            let mut notes = notes_of(&c);
            let sure = matches!(
                matched.match_,
                RecompImportMatch::Repo | RecompImportMatch::LauncherId
            );
            let picked0: Option<RecompImportChoice> = pick
                .as_ref()
                .and_then(|pick| choices.iter().find(|ch| ch.id == *pick))
                .cloned();
            let folder_name = basename(&c.folder);
            // `game || name`.
            let shown = |ch: &RecompImportChoice| -> String {
                if ch.game.is_empty() {
                    ch.name.clone()
                } else {
                    ch.game.clone()
                }
            };
            // A launcher's own name for it that shares no word with the recompilation's game: worth a look.
            if let Some(picked0) = picked0.as_ref().filter(|_| sure && c.name != folder_name) {
                let own_words = words_of(&c.name);
                let mut theirs = words_of(&picked0.game);
                theirs.extend(words_of(&picked0.name));
                if !own_words.is_empty() && own_words.is_disjoint(&theirs) {
                    notes.push(t_main(
                        "mainRecomp.import.noteNameDiffers",
                        Some(&translate_vars! {
                            "launcher" => launcher_name(c.launcher),
                            "name" => &c.name,
                            "game" => shown(picked0),
                        }),
                    ));
                }
            }
            let item = RecompImportItem {
                folder: c.folder.clone(),
                // A folder the launcher gave no name (RecompLauncher's app id) shows the recompilation it surely is.
                name: match picked0.as_ref() {
                    Some(picked0) if sure && c.name == folder_name => shown(picked0),
                    _ => c.name.clone(),
                },
                launcher: c.launcher,
                bytes: measure_dir(Path::new(&c.folder)).await,
                match_: if choices.is_empty() {
                    RecompImportMatch::None
                } else {
                    matched.match_
                },
                recomp_id: pick,
                choices,
                version: c.tag.clone(),
                blocked,
                notes,
            };
            items.push(item);
            next.insert(normalize_path(&c.folder), c.clone());
            found.push(c);
        }
        // Two folders of the same recompilation (installed with both launchers): only one starts chosen, the one
        // with the game in it (not only a setup program) and a known version; the other starts at Skip and says so.
        let sure_of = |i: &RecompImportItem| -> bool {
            i.blocked.as_deref().is_none_or(str::is_empty)
                && i.recomp_id.as_deref().is_some_and(|id| !id.is_empty())
                && matches!(
                    i.match_,
                    RecompImportMatch::Repo | RecompImportMatch::LauncherId
                )
        };
        let mut by_id: IndexMap<String, Vec<usize>> = IndexMap::new();
        for (at, item) in items.iter().enumerate() {
            if sure_of(item) {
                if let Some(id) = &item.recomp_id {
                    by_id.entry(id.clone()).or_default().push(at);
                }
            }
        }
        let score = |c: &ImportCandidate| -> u32 {
            (if c.installer_only { 0 } else { 2 })
                + u32::from(c.tag.as_deref().is_some_and(|t| !t.is_empty()))
        };
        for group in by_id.values() {
            if group.len() < 2 {
                continue;
            }
            let mut best = group[0];
            for &at in &group[1..] {
                if score(&found[at]) > score(&found[best]) {
                    best = at;
                }
            }
            for &at in group {
                if at == best {
                    continue;
                }
                items[at].recomp_id = None;
                items[at].notes.insert(
                    0,
                    t_main(
                        "mainRecomp.import.noteDuplicate",
                        Some(&translate_vars! {
                            "launcher" => launcher_name(found[best].launcher),
                            "folder" => &found[best].folder,
                        }),
                    ),
                );
            }
        }
        *self.scanned.lock() = next;
        let taken = taken_names(&root).await;
        let mut all: Vec<RecompImportChoice> = Vec::new();
        if let Some(catalog) = &catalog {
            for e in catalog.entries.values() {
                let folder = safe_recomp_folder(e);
                let target = root.join(&folder);
                all.push(RecompImportChoice {
                    id: e.id.clone(),
                    name: e.name.clone(),
                    game: e.game.clone(),
                    console: e.console.clone(),
                    installed: m.installed.contains_key(&e.id),
                    // Only a name that is there needs a look (an empty folder is not in the way).
                    target_taken: if taken.contains(&folder.to_lowercase()) {
                        target_taken(&target).await
                    } else {
                        false
                    },
                    target: path_string(&target),
                });
            }
        }
        all.sort_by(|a, b| {
            locale_compare(&a.name, &b.name).then_with(|| locale_compare(&a.id, &b.id))
        });
        self.log().info(format!(
            "recomp import: {} app folder(s) found in {} ({} other folder(s))",
            items.len(),
            picked.join(", "),
            detection.ignored
        ));
        Ok(RecompImportScan {
            picked: picked.to_vec(),
            items,
            ignored: detection.ignored,
            catalog: all,
        })
    }

    /// What the releases say of the version the other launcher installed: its release, when PlayOut finds it.
    async fn release_of(&self, entry: &RecompEntry, c: &ImportCandidate) -> Option<GhRelease> {
        let tag = c.tag.as_deref().filter(|tag| !tag.is_empty())?;
        match self.deps.releases_of(entry).await {
            Ok(releases) => releases.into_iter().find(|r| same_tag(&r.tag_name, tag)),
            Err(err) => {
                self.log().warn(format!(
                    "recomp import: the releases of {} could not be read ({})",
                    entry.id,
                    message(&err)
                ));
                None
            }
        }
    }

    /// The install record of the folder now at `dir`.
    async fn record_for(
        &self,
        entry: &RecompEntry,
        c: &ImportCandidate,
        dir: &Path,
        release: Option<&GhRelease>,
    ) -> anyhow::Result<InstalledRecomp> {
        let at = self
            .deps
            .now()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let profile = self.deps.read_profile(dir).await.ok().flatten();
        let hint: Option<String> = c
            .exe_hint
            .clone()
            .or_else(|| {
                profile
                    .as_ref()
                    .and_then(|p| p.start.as_ref())
                    .and_then(|start| start.program.clone())
            })
            .or_else(|| entry.exe.clone());
        let auto: Option<String> = find_exe(dir, hint.as_deref(), entry).await;
        let asset = c
            .asset
            .as_deref()
            .filter(|name| !name.is_empty())
            .and_then(|name| release.and_then(|r| r.assets.iter().find(|a| a.name == name)));
        let digest = sha256_from_digest(asset.and_then(|a| a.digest.as_deref()));
        let verified = match (digest.as_deref(), c.sha256.as_deref()) {
            (Some(digest), Some(sha256))
                if !digest.is_empty() && !sha256.is_empty() && digest == sha256 =>
            {
                InstalledRecompVerified::Github
            }
            _ => InstalledRecompVerified::Unverified,
        };
        let mut rec = InstalledRecomp {
            id: entry.id.clone(),
            dir: path_string(dir),
            tag: release
                .map(|r| r.tag_name.clone())
                .or_else(|| c.tag.clone())
                .unwrap_or_default(),
            published_at: release.and_then(|r| r.published_at.clone()),
            asset: c.asset.clone().unwrap_or_default(),
            download_bytes: asset.map_or(0, |a| a.size),
            disk_bytes: measure_dir(dir).await,
            sha256: c.sha256.clone().unwrap_or_default(),
            verified,
            exe: auto.clone(),
            exe_chosen: None,
            auto_exe: None,
            exe_identified: None,
            image_ask_after: None,
            installed_at: c.installed_at.clone().unwrap_or_else(|| at.clone()),
            updated_at: at.clone(),
            // Only Decomp Buddy lists what the release shipped. Anything else counts as the player's (never deleted
            // by an update; overwritten files are kept beside as *.playout-old).
            release_files: c.release_files.clone(),
            auto_update: false,
            game_files: IndexMap::new(),
            save_paths: Vec::new(),
            save_source: None,
            save_suggestions: None,
            save_copy_folder: None,
            old_copy_adopted: None,
            cloud: default_cloud_state(),
            prev_tag: None,
            pinned_tag: None,
            imported: Some(RecompImportedFrom {
                from: c.launcher,
                at,
                from_dir: c.folder.clone(),
                version_known: release.is_some(),
            }),
        };
        // The program the player chose in the other launcher (Quiver): at the same place in the new folder, or
        // where it is (a setup program's game installed elsewhere), while the file is there.
        if let Some(user_exe) = c.user_exe.as_deref().filter(|exe| !exe.is_empty()) {
            let moved = rebase_into(user_exe, &c.folder, dir);
            let full = moved.clone().unwrap_or_else(|| resolve(user_exe));
            if tokio::fs::metadata(&full)
                .await
                .is_ok_and(|st| st.is_file())
            {
                rec.auto_exe = Some(auto);
                rec.exe = Some(if moved.is_some() {
                    relative_inside(dir, &full)
                } else {
                    path_string(&full)
                });
                rec.exe_chosen = Some(RecompExeChosen::User);
            }
        }
        Ok(rec)
    }

    /// A folder left at `dir` (its old place could not take it back): recorded as installed there, so it is not
    /// lost. False when it cannot be (the recompilation is unknown, or installed already).
    async fn record_stranded(
        &self,
        entry: Option<&RecompEntry>,
        c: Option<&ImportCandidate>,
        dir: &Path,
    ) -> anyhow::Result<bool> {
        let (Some(entry), Some(c)) = (entry, c) else {
            return Ok(false);
        };
        let st = self.deps.state().await?;
        let rec = self.record_for(entry, c, dir, None).await?;
        let done = Arc::new(AtomicBool::new(false));
        {
            let done = Arc::clone(&done);
            let id = entry.id.clone();
            update_manifest(&st, move |m| {
                if m.installed.contains_key(&id) {
                    return Ok(());
                }
                m.installed.insert(id, rec);
                done.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await?;
        }
        let done = done.load(Ordering::SeqCst);
        if done {
            self.log().warn(format!(
                "recomp import: {} is now {}, recorded as {}",
                c.folder,
                dir.display(),
                entry.id
            ));
        }
        Ok(done)
    }

    /// Stops a move of a recompilation PlayOut started installing, updating or starting meanwhile.
    fn check_not_busy(&self, entry: &RecompEntry) -> anyhow::Result<()> {
        if self.deps.busy(&entry.id) {
            return Err(anyhow!(text("recompBusy")));
        }
        Ok(())
    }

    async fn import_one(
        self: &Arc<Self>,
        req: &RecompImportRequest,
        index: u32,
        total: u32,
        root: &Path,
        chosen: &mut HashSet<String>,
    ) -> anyhow::Result<RecompImported> {
        let c = self
            .scanned
            .lock()
            .get(&normalize_path(&req.folder))
            .cloned();
        let Some(c) = c else {
            return Err(anyhow!(text("notScanned")));
        };
        let Some(entry) = self.entry_of(&req.recomp_id) else {
            return Err(anyhow!(t_main("mainRecomp.notInCatalog", None)));
        };
        if chosen.contains(&entry.id) {
            return Err(anyhow!(t_main(
                "mainRecomp.import.chosenTwice",
                Some(&translate_vars! { "name" => &entry.name }),
            )));
        }
        // Checked and taken in one step: from here an install, update or start of it waits (importing()), and the
        // import checks again before the folder moves and before it is recorded.
        self.check_not_busy(&entry)?;
        if !self.importing_ids.lock().insert(entry.id.clone()) {
            return Err(anyhow!(text("recompBusy")));
        }
        let _importing = ImportingGuard(Arc::clone(self), entry.id.clone());
        self.import_taken(&c, &entry, index, total, root, chosen)
            .await
    }

    async fn import_taken(
        self: &Arc<Self>,
        c: &ImportCandidate,
        entry: &RecompEntry,
        index: u32,
        total: u32,
        root: &Path,
        chosen: &mut HashSet<String>,
    ) -> anyhow::Result<RecompImported> {
        chosen.insert(entry.id.clone());
        let progress: Arc<dyn Fn(RecompImportPhase, u64, Option<u64>) + Send + Sync> = {
            let deps = Arc::clone(&self.deps);
            let folder = c.folder.clone();
            let name = entry.name.clone();
            Arc::new(move |phase, bytes_done, bytes_total| {
                deps.emit(RecompImportProgress {
                    index,
                    total,
                    folder: folder.clone(),
                    name: name.clone(),
                    phase,
                    bytes_done,
                    bytes_total,
                })
            })
        };
        progress(RecompImportPhase::Checking, 0, None);

        if c.refused == Some(ImportRefused::NotWindows) {
            return Err(anyhow!(text("notWindows")));
        }
        let Ok(own) = tokio::fs::symlink_metadata(&c.folder).await else {
            return Err(anyhow!(text("gone")));
        };
        if own.is_symbolic_link() || !own.is_directory() {
            return Err(anyhow!(text("isLink")));
        }
        if touches_root(root, &c.folder) {
            return Err(anyhow!(text("notScanned")));
        }
        if let Some(guarded) = self.protected_reason(&c.folder).await {
            return Err(anyhow!(guarded));
        }
        let st = self.deps.state().await?;
        let already_installed = || {
            anyhow!(t_main(
                "mainRecomp.import.alreadyInstalled",
                Some(&translate_vars! { "name" => &entry.name }),
            ))
        };
        if read_manifest(&st).await?.installed.contains_key(&entry.id) {
            return Err(already_installed());
        }
        let list = self.processes().await;
        if let Some(reason) = self
            .running_reason(&c.folder, c.launcher, list.as_deref())
            .await
        {
            return Err(anyhow!(reason));
        }
        let target = root.join(safe_recomp_folder(entry));
        if target_taken(&target).await {
            return Err(anyhow!(t_main(
                "mainRecomp.import.targetTaken",
                Some(&translate_vars! { "path" => path_string(&target) }),
            )));
        }

        let size = measure_tree(&c.folder, None).await?;
        let size_bytes = u64::try_from(size.bytes).unwrap_or(0);
        let release = self.release_of(entry, c).await;
        let signal = self.active.lock().clone();
        if signal.as_ref().is_some_and(|s| s.is_cancelled()) {
            return Err(MoveCancelled::new().into());
        }
        self.check_not_busy(entry)?;

        let since = Utc::now().timestamp_millis();
        let journal = Arc::new(ImportJournal {
            inner: Arc::clone(self),
            root: root.to_path_buf(),
            from: c.folder.clone(),
            to: path_string(&target),
            recomp_id: entry.id.clone(),
            since,
            candidate: c.clone(),
        });
        let record: Arc<Mutex<Option<InstalledRecomp>>> = Arc::new(Mutex::new(None));
        let moved = Arc::new(AtomicBool::new(false));
        let links_not_fixed = Arc::new(AtomicU32::new(0));
        let warn: WarnFn = {
            let inner = Arc::clone(self);
            let links_not_fixed = Arc::clone(&links_not_fixed);
            Arc::new(move |w: &str| {
                if LINK_NOT_FIXED.is_match(w) {
                    links_not_fixed.fetch_add(1, Ordering::SeqCst);
                }
                inner.log().warn(format!("recomp import: {w}"));
            })
        };
        let rename: RenameFn = {
            let inner = Arc::clone(self);
            let entry_id = entry.id.clone();
            let folder = PathBuf::from(&c.folder);
            let root = root.to_path_buf();
            let base = self.rename_fn();
            let checked_space = Arc::new(AtomicBool::new(false));
            Arc::new(
                move |from: &Path, to: &Path| -> BoxFuture<'static, io::Result<()>> {
                    let (from, to) = (from.to_path_buf(), to.to_path_buf());
                    let inner = Arc::clone(&inner);
                    let entry_id = entry_id.clone();
                    let folder = folder.clone();
                    let root = root.clone();
                    let base = Arc::clone(&base);
                    let checked_space = Arc::clone(&checked_space);
                    async move {
                        // Right before the folder itself moves: nothing of it started in PlayOut meanwhile.
                        if from == folder && inner.deps.busy(&entry_id) {
                            return Err(io::Error::other(text("recompBusy")));
                        }
                        // Another drive: room for a full copy first (a rename needs none).
                        let Err(err) = base(&from, &to).await else {
                            return Ok(());
                        };
                        if error_code(&err) == "EXDEV"
                            && !checked_space.swap(true, Ordering::SeqCst)
                        {
                            let free: Option<u64> = match inner.deps.free_space() {
                                Some(free_space) => free_space(&root).await,
                                None => default_free_space(&root).await.map(|n| n as u64),
                            };
                            if let Some(free) = free {
                                if free < size_bytes + 512 * 1024 * 1024 {
                                    return Err(io::Error::other(t_main(
                                        "mainRecomp.import.noSpace",
                                        Some(&translate_vars! {
                                            "needed" => format_bytes(size_bytes as _),
                                            "free" => format_bytes(free as _),
                                        }),
                                    )));
                                }
                            }
                        }
                        Err(err)
                    }
                    .boxed()
                },
            )
        };
        let on_progress: ProgressFn = {
            let progress = Arc::clone(&progress);
            Arc::new(move |tick: MoveProgressTick| {
                if let Ok(phase) = tick.phase.as_str().parse::<RecompImportPhase>() {
                    progress(
                        phase,
                        u64::try_from(tick.bytes_done).unwrap_or(0),
                        Some(size_bytes),
                    );
                }
            })
        };
        let commit: CommitFn = {
            let inner = Arc::clone(self);
            let entry = entry.clone();
            let c = c.clone();
            let target = target.clone();
            let release = release.clone();
            let st = Arc::clone(&st);
            let record = Arc::clone(&record);
            let moved = Arc::clone(&moved);
            Arc::new(move || -> BoxFuture<'static, anyhow::Result<()>> {
                let inner = Arc::clone(&inner);
                let entry = entry.clone();
                let c = c.clone();
                let target = target.clone();
                let release = release.clone();
                let st = Arc::clone(&st);
                let record = Arc::clone(&record);
                let moved = Arc::clone(&moved);
                async move {
                    inner.check_not_busy(&entry)?;
                    let rec = inner
                        .record_for(&entry, &c, &target, release.as_ref())
                        .await?;
                    *record.lock() = Some(rec.clone());
                    let id = entry.id.clone();
                    let name = entry.name.clone();
                    update_manifest(&st, move |m| {
                        if m.installed.contains_key(&id) {
                            return Err(anyhow!(t_main(
                                "mainRecomp.import.alreadyInstalled",
                                Some(&translate_vars! { "name" => &name }),
                            )));
                        }
                        m.installed.insert(id, rec);
                        Ok(())
                    })
                    .await?;
                    moved.store(true, Ordering::SeqCst);
                    Ok(())
                }
                .boxed()
            })
        };
        let moved_folder = move_emulation_folder(
            &c.folder,
            &target,
            MoveFolderOptions {
                mode: MoveFolderMode::Move,
                since: Some(since),
                signal,
                journal: Some(journal),
                warn: Some(warn),
                // A link that cannot be pointed at the new folder (a file link needs Developer Mode) is reported,
                // not a reason to put the whole app back.
                lenient_relink: Some(true),
                rename: Some(rename),
                on_progress: Some(on_progress),
                commit,
            },
        )
        .await;
        let outcome = match moved_folder {
            Ok(outcome) => outcome,
            Err(err) => {
                // The folder could not go back (something made its old place again): it is recorded where it is
                // now.
                let stranded_at = err.downcast_ref::<StrandedMove>().map(|s| s.dir.clone());
                if let Some(dir) = stranded_at {
                    if !moved.load(Ordering::SeqCst)
                        && self.record_stranded(Some(entry), Some(c), &dir).await?
                    {
                        let at = normalize_path(&dir);
                        let _ = self
                            .update_journal(root, move |list| {
                                list.into_iter()
                                    .filter(|e| normalize_path(&e.to) != at)
                                    .collect()
                            })
                            .await;
                        self.scanned.lock().remove(&normalize_path(&c.folder));
                        let rec = read_manifest(&st).await?.installed.get(&entry.id).cloned();
                        return Ok(RecompImported {
                            folder: c.folder.clone(),
                            recomp_id: entry.id.clone(),
                            name: entry.name.clone(),
                            dir: path_string(&dir),
                            renamed: true,
                            left_in_old: 0,
                            links_not_fixed: links_not_fixed.load(Ordering::SeqCst),
                            version_known: rec
                                .and_then(|rec| rec.imported)
                                .is_some_and(|imported| imported.version_known),
                        });
                    }
                }
                return Err(err);
            }
        };
        // Moved and recorded: nothing from here on fails the import (a failure is only warned about).
        let rewritten = match rewrite_old_paths(&target, &c.folder, &target).await {
            // The old folder's path in the app's own settings files is the new one.
            Ok(rewritten) => rewritten,
            Err(err) => {
                self.log().warn(format!(
                    "recomp import: settings in {} could not be updated ({})",
                    target.display(),
                    message(&err)
                ));
                Vec::new()
            }
        };
        if !outcome.cleanup_unfinished.unwrap_or(false) {
            let at = normalize_path(&target);
            let updated = self
                .update_journal(root, move |list| {
                    list.into_iter()
                        .filter(|e| normalize_path(&e.to) != at)
                        .collect()
                })
                .await;
            if let Err(err) = updated {
                self.log().warn(format!(
                    "recomp import: the import journal could not be updated ({})",
                    message(&err)
                ));
            }
        }
        self.scanned.lock().remove(&normalize_path(&c.folder));
        let left_in_old = u32::try_from(outcome.left_in_old).unwrap_or(0);
        let links_not_fixed = links_not_fixed.load(Ordering::SeqCst);
        let tag = record
            .lock()
            .as_ref()
            .map(|rec| rec.tag.clone())
            .filter(|tag| !tag.is_empty())
            .unwrap_or_else(|| "an unknown version".to_string());
        self.log().info(format!(
            "recomp import: {} ({}) -> {} as {} at {}{}{}{}{}",
            c.folder,
            c.launcher.as_str(),
            target.display(),
            entry.id,
            tag,
            if outcome.renamed {
                " (renamed)"
            } else {
                " (copied)"
            },
            if left_in_old > 0 {
                format!(", {left_in_old} file(s) left in the old folder")
            } else {
                String::new()
            },
            if rewritten.is_empty() {
                String::new()
            } else {
                format!(", {} settings file(s) updated", rewritten.len())
            },
            if links_not_fixed > 0 {
                format!(", {links_not_fixed} link(s) not pointed at the new folder")
            } else {
                String::new()
            },
        ));
        progress(RecompImportPhase::Done, size_bytes, Some(size_bytes));
        Ok(RecompImported {
            folder: c.folder.clone(),
            recomp_id: entry.id.clone(),
            name: entry.name.clone(),
            dir: path_string(&target),
            renamed: outcome.renamed,
            left_in_old,
            links_not_fixed,
            version_known: release.is_some(),
        })
    }

    /// A move's error in words for the summary.
    fn failure_text(&self, err: &anyhow::Error, c: Option<&ImportCandidate>) -> String {
        if let Some(stranded) = err.downcast_ref::<StrandedMove>() {
            return t_main(
                "mainRecomp.import.stranded",
                Some(&translate_vars! { "path" => path_string(&stranded.dir) }),
            );
        }
        let code = err.downcast_ref::<io::Error>().map_or("", error_code);
        if matches!(code, "EPERM" | "EBUSY" | "EACCES") {
            return t_main(
                "mainRecomp.import.inUse",
                Some(&translate_vars! {
                    "launcher" => c.map(|c| launcher_name(c.launcher)).unwrap_or_default(),
                }),
            );
        }
        message(err)
    }

    async fn run(
        self: &Arc<Self>,
        items: &[RecompImportRequest],
    ) -> anyhow::Result<RecompImportResult> {
        {
            let mut active = self.active.lock();
            if active.is_some() {
                return Err(anyhow!(text("busy")));
            }
            *active = Some(CancellationToken::new());
            // Under the lock `cancel` takes: a Stop right after the start is not lost.
            self.cancelled.store(false, Ordering::SeqCst);
        }
        let running = ActiveGuard(Arc::clone(self));
        let mut result = RecompImportResult {
            imported: Vec::new(),
            failed: Vec::new(),
            not_started: Vec::new(),
        };
        let mut chosen: HashSet<String> = HashSet::new();
        // The start-up recovery first: it finishes what an earlier PlayOut left, and never touches this run's moves.
        let recovering = self.recovering.lock().clone();
        if let Some(recovering) = recovering {
            let _ = recovering.await;
        }
        let root = resolve(self.deps.root().await?);
        let total = u32::try_from(items.len()).unwrap_or(u32::MAX);
        for (i, req) in items.iter().enumerate() {
            if self.cancelled.load(Ordering::SeqCst) {
                result.not_started.push(req.folder.clone());
                continue;
            }
            let index = u32::try_from(i + 1).unwrap_or(u32::MAX);
            match self.import_one(req, index, total, &root, &mut chosen).await {
                Ok(imported) => result.imported.push(imported),
                Err(err) => {
                    if err.downcast_ref::<MoveCancelled>().is_some() {
                        result.not_started.push(req.folder.clone());
                        continue;
                    }
                    let c = self
                        .scanned
                        .lock()
                        .get(&normalize_path(&req.folder))
                        .cloned();
                    // Undone (the folder is where it was): nothing to finish at the next start.
                    if err.downcast_ref::<StrandedMove>().is_none()
                        && err.downcast_ref::<RollbackUnfinished>().is_none()
                    {
                        let from = normalize_path(&req.folder);
                        let _ = self
                            .update_journal(&root, move |list| {
                                list.into_iter()
                                    .filter(|e| normalize_path(&e.from) != from)
                                    .collect()
                            })
                            .await;
                    }
                    self.log().warn(format!(
                        "recomp import: {} as {} failed ({})",
                        req.folder,
                        req.recomp_id,
                        message(&err)
                    ));
                    result.failed.push(RecompImportFailure {
                        folder: req.folder.clone(),
                        recomp_id: req.recomp_id.clone(),
                        message: self.failure_text(&err, c.as_ref()),
                    });
                }
            }
        }
        drop(running);
        if !result.imported.is_empty() {
            let ids: Vec<String> = result
                .imported
                .iter()
                .map(|r| r.recomp_id.clone())
                .collect();
            if let Err(err) = self.deps.after_import(&ids).await {
                self.log().warn(format!(
                    "recomp import: after the import ({})",
                    message(&err)
                ));
            }
        }
        Ok(result)
    }

    /// Finishes or undoes one interrupted move; true when its journal entry can go.
    async fn recover_one(&self, e: &JournalEntry, m: &RecompManifest) -> anyhow::Result<bool> {
        let warn: WarnFn = {
            let deps = Arc::clone(&self.deps);
            Arc::new(move |w: &str| deps.log().warn(format!("recomp import: {w}")))
        };
        let committed = m
            .installed
            .get(&e.recomp_id)
            .is_some_and(|rec| normalize_path(&rec.dir) == normalize_path(&e.to));
        if committed {
            // The record is written: what is still in the old folder exactly as copied goes (only after a copy).
            if !e.is(JournalPhase::Renamed) && exists(&e.from).await && exists(&e.to).await {
                remove_copied_tree(&e.from, copied_to(&e.from, &e.to, e.since())).await?;
            }
            return Ok(true);
        }
        if e.is(JournalPhase::Renamed) {
            if !exists(&e.to).await {
                return Ok(true);
            }
            // Renamed, the record not written: the folder goes back. Its old place made again by the launcher
            // (Quiver's placeholder): that goes first.
            if exists(&e.from).await && only_launcher_leftovers(&e.from).await {
                remove_tree(&e.from).await?;
                if exists(&e.from).await {
                    return Err(anyhow!("{} could not be cleared", e.from));
                }
            }
            if !exists(&e.from).await {
                let rename = self.rename_fn();
                rename(Path::new(&e.to), Path::new(&e.from)).await?;
                // Links in it that were pointed at the new place point back (strict: else the entry stays for a
                // next try).
                relink_tree(&e.from, &e.to, &e.from, Some(warn), Some(true)).await?;
                return Ok(true);
            }
            // Something else is at the old place now: the folder stays where it is and is recorded there.
            let _ = self.deps.ready().await;
            let entry = self.entry_of(&e.recomp_id);
            let candidate = e.candidate();
            if self
                .record_stranded(entry.as_ref(), candidate.as_ref(), Path::new(&e.to))
                .await?
            {
                return Ok(true);
            }
            warn(&format!(
                "{} (from {}) is left in the Recompilations folder; {} is taken",
                e.to, e.from, e.from
            ));
            return Ok(false);
        }
        if e.is(JournalPhase::Copying) {
            // A copy not finished: the old folder is whole; the partial copy goes.
            remove_tree(staging_dir(&e.to)).await?;
            return Ok(true);
        }
        if e.is(JournalPhase::Copied) || e.is(JournalPhase::RollingBack) {
            // Copied but not recorded: the old folder is whole; the copy goes.
            if exists(&e.from).await && exists(&e.to).await {
                remove_tree(&e.to).await?;
            }
            return Ok(true);
        }
        Ok(true)
    }

    async fn recover_now(&self) -> anyhow::Result<()> {
        let root = resolve(self.deps.root().await?);
        let entries = read_journal(&root).await;
        if entries.is_empty() {
            return Ok(());
        }
        let m = read_manifest(&self.deps.state().await?).await?;
        let mut handled: HashSet<String> = HashSet::new();
        for e in &entries {
            match self.recover_one(e, &m).await {
                Ok(true) => {
                    handled.insert(journal_key(e));
                    self.log().info(format!(
                        "recomp import: finished the interrupted import of {} ({})",
                        e.from, e.phase
                    ));
                }
                Ok(false) => {}
                Err(err) => self.log().warn(format!(
                    "recomp import: the interrupted import of {} ({})",
                    e.from,
                    message(&err)
                )),
            }
        }
        // Only what was finished here goes (an entry kept is tried again at the next start).
        self.update_journal(&root, move |list| {
            list.into_iter()
                .filter(|e| !handled.contains(&journal_key(e)))
                .collect()
        })
        .await
    }
}

impl RecompImporter {
    pub async fn scan(&self, picked: &[String]) -> anyhow::Result<RecompImportScan> {
        self.inner.scan(picked).await
    }

    pub async fn run(&self, items: &[RecompImportRequest]) -> anyhow::Result<RecompImportResult> {
        self.inner.run(items).await
    }

    /// Stop after the folder being moved (a copy to another drive stops at once and is undone).
    pub fn cancel(&self) {
        let active = self.inner.active.lock();
        if let Some(signal) = active.as_ref() {
            self.inner.cancelled.store(true, Ordering::SeqCst);
            signal.cancel();
        }
    }

    pub fn running(&self) -> bool {
        self.inner.active.lock().is_some()
    }

    /// Being imported now (from its checks until it is recorded or put back): install, update, start wait.
    pub fn importing(&self, id: &str) -> bool {
        self.inner.importing_ids.lock().contains(id)
    }

    /// At start: finish or undo the moves a closed PlayOut left half-way.
    // PORT-NOTE: as in the TypeScript the recovery starts when this is called, not when the answer is awaited (it
    // runs as a task of the tokio runtime this is called in), and a second call while it runs waits for the same one.
    pub fn recover(&self) -> BoxFuture<'static, anyhow::Result<()>> {
        // Never beside an import (it waits for this; one already running has its own entries in the journal). The lock
        // is held until the recovery is on record: an import that starts now then sees it.
        let active = self.inner.active.lock();
        if active.is_some() {
            return async { Ok(()) }.boxed();
        }
        let job: RecoverJob = {
            let mut slot = self.inner.recovering.lock();
            match slot.as_ref() {
                Some(job) => job.clone(),
                None => {
                    let inner = Arc::clone(&self.inner);
                    let task = crate::main_process::spawn_awaited(async move {
                        let _done = RecoveringGuard(Arc::clone(&inner));
                        inner.recover_now().await.map_err(Arc::new)
                    });
                    let job: RecoverJob = async move {
                        match task.await {
                            Ok(result) => result,
                            Err(err) => Err(Arc::new(anyhow!(err))),
                        }
                    }
                    .boxed()
                    .shared();
                    *slot = Some(job.clone());
                    job
                }
            }
        };
        drop(active);
        async move { job.await.map_err(|err| anyhow!("{err}")) }.boxed()
    }
}
