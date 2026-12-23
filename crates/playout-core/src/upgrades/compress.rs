//! Compression upgrade: a game folder compressed by Windows (WOF, the same API CompactGUI uses) through compact.exe,
//! or uncompressed again. The spec is docs/research/upgrades/aio-compact.md (part B). compact.exe runs on lists of
//! files PlayOut walked itself (relative to the game folder), so links are never followed, the file types CompactGUI
//! leaves alone are skipped, and progress is exact. Every outside effect goes through the injected deps.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::{ready, BoxFuture};
use futures::StreamExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::upgrades::{CompressAlgorithm, CompressStateState};
use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::emulator_setup::presets::keys::js_number;
use crate::i18n::t_main;
use crate::system::powershell::ps_quote;
use crate::util::fs::list_dir;
use crate::util::paths::resolve;
use crate::util::real_fs::{Dirent, StatsExt};
use crate::util::text::is_js_whitespace;

/// Where Windows keeps compact.exe.
pub const COMPACT_EXE: &str = r"C:\Windows\System32\compact.exe";

/// The algorithm used when none is chosen (the spec's recommendation: a balance of speed and saving).
pub const DEFAULT_COMPRESS_ALGORITHM: CompressAlgorithm = CompressAlgorithm::Xpress8k;

/// File types that hardly shrink (already-compressed media and archives): CompactGUI's "non-compressible" list
/// (Settings.cs nonCompressableList). PlayOut leaves them alone when compressing.
pub const SKIPPED_EXTENSIONS: &[&str] = &[
    ".dl_", ".gif", ".jpg", ".jpeg", ".png", ".wmf", ".mkv", ".mp4", ".wmv", ".avi", ".bik",
    ".bk2", ".flv", ".ogg", ".mpg", ".m2v", ".m4v", ".vob", ".mp3", ".aac", ".wma", ".flac",
    ".zip", ".xap", ".rar", ".7z", ".cab", ".lzx", ".docx", ".xlsx", ".pptx", ".vssx", ".vstx",
    ".onepkg", ".tar", ".gz", ".dmg", ".bz2", ".tgz", ".lz", ".xz", ".txz",
];

/// Files this small (one NTFS cluster) cannot take less space, so they are not compressed (as in CompactGUI).
pub const MIN_COMPRESSIBLE_SIZE: i64 = 4096;

/// Folders deeper than this inside the game are not walked.
const MAX_DEPTH: usize = 32;
/// At most this many files are walked in one game folder.
const MAX_FILES: usize = 1_000_000;
/// A compact.exe command line stays under this many characters (Windows allows 32,767).
const MAX_COMMAND_CHARS: usize = 30_000;
/// Files measured at the same time by measure_folder.
const MEASURE_CONCURRENCY: usize = 16;

fn algorithm_switch(algorithm: CompressAlgorithm) -> &'static str {
    match algorithm {
        CompressAlgorithm::Xpress4k => "XPRESS4K",
        CompressAlgorithm::Xpress8k => "XPRESS8K",
        CompressAlgorithm::Xpress16k => "XPRESS16K",
        CompressAlgorithm::Lzx => "LZX",
    }
}

/// CompactGUI's database CompType numbers (0 XPRESS4K, 1 XPRESS8K, 2 XPRESS16K, 3 LZX).
fn database_comp_type(algorithm: CompressAlgorithm) -> f64 {
    match algorithm {
        CompressAlgorithm::Xpress4k => 0.0,
        CompressAlgorithm::Xpress8k => 1.0,
        CompressAlgorithm::Xpress16k => 2.0,
        CompressAlgorithm::Lzx => 3.0,
    }
}

/// One progress report of a compression run (0..1 when known, and one line for the player).
#[derive(Debug, Clone, PartialEq)]
pub struct CompressProgressReport {
    pub progress: Option<f64>,
    pub message: String,
}

/// Told each progress report of a compression run.
pub type CompressProgress = Arc<dyn Fn(CompressProgressReport) + Send + Sync>;

/// What compress_folder / uncompress_folder give the spawn dep for one compact.exe run.
#[derive(Clone)]
pub struct CompactSpawnOptions {
    /// The game folder: the file arguments are relative to it.
    pub cwd: PathBuf,
    /// Cancelled when the player stops the run: the dep must then end compact.exe.
    pub signal: CancellationToken,
    /// compact.exe's output as it arrives. The dep should decode it with the OEM code page (437 on en-US Windows);
    /// progress only counts lines, so a wrongly decoded file name does no harm.
    pub on_stdout: Arc<dyn Fn(&str) + Send + Sync>,
}

/// How one compact.exe run ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompactSpawnResult {
    /// The exit code (None when it could not run or was killed).
    pub code: Option<i32>,
}

/// Runs compact.exe (file, arguments, options) without a shell and resolves with its exit code.
pub type CompactSpawn = Arc<
    dyn Fn(
            &str,
            &[String],
            CompactSpawnOptions,
        ) -> BoxFuture<'static, anyhow::Result<CompactSpawnResult>>
        + Send
        + Sync,
>;

/// Free bytes on a folder's drive (None when unknown).
pub type FreeSpace =
    Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<Option<i64>>> + Send + Sync>;

/// The bytes a file takes on disk (GetCompressedFileSizeW); a negative answer counts as unknown.
pub type CompressedSize =
    Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<i64>> + Send + Sync>;

/// What [`CompressIo::stat`] answers (the parts of `fs.Stats` this module uses).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CompressStat {
    pub size: i64,
    pub mtime_ms: f64,
    pub is_directory: bool,
}

/// The file system calls of this module (tests may pass fakes; the default is [`NodeCompressIo`]).
#[async_trait]
pub trait CompressIo: Send + Sync {
    async fn readdir(&self, dir: &Path) -> io::Result<Vec<Dirent>>;
    async fn stat(&self, path: &Path) -> io::Result<CompressStat>;
}

/// The real file system.
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeCompressIo;

#[async_trait]
impl CompressIo for NodeCompressIo {
    async fn readdir(&self, dir: &Path) -> io::Result<Vec<Dirent>> {
        // An unreadable folder lists as empty: the walk skips it either way.
        Ok(list_dir(dir).await)
    }

    async fn stat(&self, path: &Path) -> io::Result<CompressStat> {
        let meta = tokio::fs::metadata(path).await?;
        Ok(CompressStat {
            size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
            mtime_ms: meta.mtime_ms(),
            is_directory: meta.is_directory(),
        })
    }
}

/// The real file system (TS `nodeCompressIo`), as the deps take it.
pub fn node_compress_io() -> Arc<dyn CompressIo> {
    Arc::new(NodeCompressIo)
}

/// What compress_folder and uncompress_folder need from outside.
#[derive(Clone)]
pub struct CompactDeps {
    pub spawn: CompactSpawn,
    /// Default COMPACT_EXE (the service may pass %SystemRoot%\System32\compact.exe).
    pub compact_exe: Option<String>,
    pub io: Option<Arc<dyn CompressIo>>,
    /// Free bytes on the game's drive. When given, compression refuses to start with less than twice the largest
    /// file free, and uncompressing with less than (size - bytes on disk) + the largest file free (CompactGUI's
    /// guards).
    pub free_space: Option<FreeSpace>,
    /// The bytes a file takes on disk (GetCompressedFileSizeW), used by uncompress_folder's free-space guard.
    /// Without it the guard uses `options.on_disk` (the last measured total) when given.
    pub compressed_size: Option<CompressedSize>,
}

impl CompactDeps {
    /// Only `spawn`, everything else left at its default.
    pub fn new(spawn: CompactSpawn) -> Self {
        CompactDeps {
            spawn,
            compact_exe: None,
            io: None,
            free_space: None,
            compressed_size: None,
        }
    }
}

/// One file of a game folder found by the walk.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderFile {
    /// Path inside the game folder ("Engine\\Binaries\\game.exe").
    pub rel_path: String,
    pub size: i64,
    pub mtime_ms: f64,
}

/// How a compression or uncompression ended, with the line for the player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressOutcome {
    pub ok: bool,
    pub message: String,
}

impl CompressOutcome {
    fn ok(message: String) -> Self {
        CompressOutcome { ok: true, message }
    }

    fn failed(message: String) -> Self {
        CompressOutcome { ok: false, message }
    }
}

/// The length of Node's `path.parse(dir).root` ("C:\", "\\server\share\", "/", nothing for a relative path).
fn root_len(dir: &str) -> usize {
    let mut len = 0;
    for component in Path::new(dir).components() {
        match component {
            Component::Prefix(prefix) => len += prefix.as_os_str().len(),
            Component::RootDir => len += 1,
            _ => break,
        }
    }
    // A bare "\\server\share" has an implied root folder that is not in the text.
    len.min(dir.len())
}

fn trim_trailing_separators(dir: &str) -> &str {
    let root = root_len(dir);
    let mut out = dir;
    while out.len() > root && out.ends_with(['\\', '/']) {
        out = &out[..out.len() - 1];
    }
    out
}

/// `n.toLocaleString('en-US')` of a count: thousands separated by commas.
fn with_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What [`compact_args`] asks of compact.exe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactAction {
    Compress,
    Uncompress,
    Query,
}

/// What a run over a list of files does ([`compact_file_batches`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactFileAction {
    Compress,
    Uncompress,
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// The compact.exe arguments for a whole folder (recursing with /S): compress with WOF (/EXE, the algorithm given or
/// XPRESS8K; `force` adds /F so files compressed with another algorithm are redone), uncompress (/U /EXE, which WOF
/// files need), or query (/Q, the per-folder summary). /I keeps going after errors, /A includes hidden and system
/// files. The folder travels as one "/S:dir" argument without a trailing backslash (it would break Windows quoting).
pub fn compact_args(
    action: CompactAction,
    dir: &Path,
    algorithm: Option<CompressAlgorithm>,
    force: Option<bool>,
) -> Vec<String> {
    let dir = dir.to_string_lossy();
    let s = format!("/S:{}", trim_trailing_separators(&dir));
    match action {
        CompactAction::Compress => {
            let exe = format!(
                "/EXE:{}",
                algorithm_switch(algorithm.unwrap_or(DEFAULT_COMPRESS_ALGORITHM))
            );
            let mut args = strings(&["/C", &s, "/A", "/I", &exe]);
            if force.unwrap_or(false) {
                args.push("/F".to_string());
            }
            args
        }
        CompactAction::Uncompress => strings(&["/U", &s, "/A", "/I", "/EXE"]),
        CompactAction::Query => strings(&["/Q", &s, "/A"]),
    }
}

/// The compact.exe switches (before the file names) for one batch of files.
fn file_switches(
    action: CompactFileAction,
    algorithm: CompressAlgorithm,
    force: bool,
) -> Vec<String> {
    match action {
        CompactFileAction::Compress => {
            let exe = format!("/EXE:{}", algorithm_switch(algorithm));
            let mut args = strings(&["/C", "/A", "/I", &exe]);
            if force {
                args.push("/F".to_string());
            }
            args
        }
        CompactFileAction::Uncompress => strings(&["/U", "/A", "/I", "/EXE"]),
    }
}

/// How many characters an argument takes on the Windows command line (quotes when it has spaces).
fn command_chars(arg: &str) -> usize {
    let quoted = if arg.contains(|c: char| c == '"' || is_js_whitespace(c)) {
        2 + arg.matches('"').count()
    } else {
        0
    };
    arg.encode_utf16().count() + 1 + quoted
}

/// Split files into compact.exe runs whose command lines stay under the Windows limit: each batch is the arguments
/// of one run (switches first, then the files, relative to the game folder). Defaults: DEFAULT_COMPRESS_ALGORITHM,
/// not forced, COMPACT_EXE.
pub fn compact_file_batches(
    action: CompactFileAction,
    files: &[String],
    algorithm: Option<CompressAlgorithm>,
    force: Option<bool>,
    exe: Option<&str>,
) -> Vec<Vec<String>> {
    let switches = file_switches(
        action,
        algorithm.unwrap_or(DEFAULT_COMPRESS_ALGORITHM),
        force.unwrap_or(false),
    );
    let base = command_chars(exe.unwrap_or(COMPACT_EXE))
        + switches.iter().map(|a| command_chars(a)).sum::<usize>();
    let mut batches: Vec<Vec<String>> = Vec::new();
    let mut current = switches.clone();
    let mut chars = base;
    for file in files {
        let n = command_chars(file);
        if current.len() > switches.len() && chars + n > MAX_COMMAND_CHARS {
            batches.push(std::mem::replace(&mut current, switches.clone()));
            chars = base;
        }
        current.push(file.clone());
        chars += n;
    }
    if current.len() > switches.len() {
        batches.push(current);
    }
    batches
}

/// Every file in a game folder, links and junctions never followed (neither files nor folders), hidden files
/// included. Unreadable folders are skipped. Folders deeper than MAX_DEPTH levels are not read
/// (measure_folder_script uses the same limit), and the whole walk ends at MAX_FILES files or as soon as `signal` is
/// cancelled (the list is then incomplete: callers check the signal).
pub async fn list_folder_files(
    dir: &Path,
    io: Option<Arc<dyn CompressIo>>,
    signal: Option<&CancellationToken>,
) -> Vec<FolderFile> {
    /// A folder being read: its entries still to look at, and where it is.
    struct Level {
        entries: std::vec::IntoIter<Dirent>,
        abs: PathBuf,
        rel: String,
        depth: usize,
    }
    let io = io.unwrap_or_else(node_compress_io);
    let mut out: Vec<FolderFile> = Vec::new();
    let cancelled = || signal.is_some_and(CancellationToken::is_cancelled);
    if cancelled() {
        return out;
    }
    let Ok(entries) = io.readdir(dir).await else {
        return out;
    };
    let mut levels = vec![Level {
        entries: entries.into_iter(),
        abs: dir.to_path_buf(),
        rel: String::new(),
        depth: 0,
    }];
    while let Some(level) = levels.last_mut() {
        if out.len() >= MAX_FILES || cancelled() {
            break;
        }
        let Some(entry) = level.entries.next() else {
            levels.pop();
            continue;
        };
        if entry.is_symbolic_link() {
            continue;
        }
        let abs = level.abs.join(&entry.name);
        let rel = if level.rel.is_empty() {
            entry.name.clone()
        } else {
            format!("{}\\{}", level.rel, entry.name)
        };
        if entry.is_directory() {
            let depth = level.depth + 1;
            if depth <= MAX_DEPTH {
                if let Ok(entries) = io.readdir(&abs).await {
                    levels.push(Level {
                        entries: entries.into_iter(),
                        abs,
                        rel,
                        depth,
                    });
                }
            }
        } else if entry.is_file() {
            // Vanished or unreadable: left out.
            if let Ok(st) = io.stat(&abs).await {
                out.push(FolderFile {
                    rel_path: rel,
                    size: st.size,
                    mtime_ms: st.mtime_ms,
                });
            }
        }
    }
    out
}

/// Whether compression is worth trying on a file: bigger than one cluster and not a type CompactGUI skips.
pub fn is_compressible_file(rel_path: &str, size: i64) -> bool {
    if size <= MIN_COMPRESSIBLE_SIZE {
        return false;
    }
    let name = rel_path.rsplit('\\').next().unwrap_or(rel_path);
    match name.rfind('.') {
        None | Some(0) => true,
        Some(dot) => !SKIPPED_EXTENSIONS.contains(&name[dot..].to_lowercase().as_str()),
    }
}

/// Counts compact.exe's per-file lines in streamed output. A file line does not start with a space (folder headers
/// do) and ends with a bracketed result ("a1.txt  300000 :  12288 = 24.4 to 1 [OK]"); the summary lines do not. No
/// English word is matched, so it works in every Windows language.
#[derive(Debug, Clone, Default)]
pub struct CompactLineCounter {
    rest: String,
    /// File lines seen so far.
    pub count: usize,
}

impl CompactLineCounter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the next piece of output; returns the new count.
    pub fn push(&mut self, text: &str) -> usize {
        self.rest.push_str(text);
        let buffered = std::mem::take(&mut self.rest);
        let mut lines = buffered.split('\n');
        // The last piece has no line break yet: it waits for more output.
        self.rest = lines.next_back().unwrap_or_default().to_string();
        for line in lines {
            self.count_line(line);
        }
        self.count
    }

    /// Count a last line that had no line break.
    pub fn end(&mut self) -> usize {
        let rest = std::mem::take(&mut self.rest);
        self.count_line(&rest);
        self.count
    }

    /// The "\r" of a "\r\n" may still be there: it is white space at the end, which does not matter here.
    fn count_line(&mut self, line: &str) {
        if !line.starts_with(is_js_whitespace)
            && line.trim_end_matches(is_js_whitespace).ends_with(']')
        {
            self.count += 1;
        }
    }
}

/// The per-file progress of [`run_batches`]: each count is reported once.
struct BatchReporter {
    action: CompactFileAction,
    total: usize,
    on_progress: CompressProgress,
    last_reported: Mutex<Option<usize>>,
}

impl BatchReporter {
    fn report(&self, n: usize) {
        let shown = n.min(self.total);
        if self.last_reported.lock().replace(shown) == Some(shown) {
            return;
        }
        let key = match self.action {
            CompactFileAction::Compress => "mainUpgrades.compress.progress",
            CompactFileAction::Uncompress => "mainUpgrades.uncompress.progress",
        };
        (self.on_progress)(CompressProgressReport {
            progress: (self.total > 0).then(|| shown as f64 / self.total as f64),
            message: t_main(
                key,
                Some(&translate_vars! {
                    "done" => with_thousands(shown),
                    "total" => with_thousands(self.total),
                    "count" => self.total,
                }),
            ),
        });
    }
}

struct BatchesResult {
    failed_runs: usize,
    stopped: bool,
    processed: usize,
}

#[allow(clippy::too_many_arguments)]
async fn run_batches(
    dir: &Path,
    action: CompactFileAction,
    files: &[String],
    algorithm: CompressAlgorithm,
    force: bool,
    on_progress: &CompressProgress,
    signal: &CancellationToken,
    deps: &CompactDeps,
) -> BatchesResult {
    let exe = deps.compact_exe.as_deref().unwrap_or(COMPACT_EXE);
    let mut result = BatchesResult {
        failed_runs: 0,
        stopped: false,
        processed: 0,
    };
    let mut done = 0;
    let reporter = Arc::new(BatchReporter {
        action,
        total: files.len(),
        on_progress: on_progress.clone(),
        last_reported: Mutex::new(None),
    });
    reporter.report(0);
    let switches = file_switches(action, algorithm, force).len();
    for args in compact_file_batches(action, files, Some(algorithm), Some(force), Some(exe)) {
        if signal.is_cancelled() {
            result.stopped = true;
            return result;
        }
        let batch_size = args.len() - switches;
        let counter = Arc::new(Mutex::new(CompactLineCounter::new()));
        let on_stdout = {
            let (counter, reporter) = (counter.clone(), reporter.clone());
            Arc::new(move |text: &str| {
                let count = counter.lock().push(text);
                reporter.report(done + count.min(batch_size));
            })
        };
        let run = (deps.spawn)(
            exe,
            &args,
            CompactSpawnOptions {
                cwd: dir.to_path_buf(),
                signal: signal.clone(),
                on_stdout,
            },
        )
        .await
        .unwrap_or_default();
        result.processed += counter.lock().end().min(batch_size);
        if signal.is_cancelled() {
            result.stopped = true;
            return result;
        }
        if run.code != Some(0) {
            result.failed_runs += 1;
        }
        // Files compact.exe skipped silently (already compressed) count as done once their run ends.
        done += batch_size;
        reporter.report(done);
    }
    result
}

/// The options of [`compress_folder`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompressFolderOptions {
    /// Redo every file (/F), whatever it is compressed with.
    pub force: Option<bool>,
    /// The algorithm the folder was last compressed with, if known.
    pub previous_algorithm: Option<CompressAlgorithm>,
}

fn counting(on_progress: &CompressProgress) {
    on_progress(CompressProgressReport {
        progress: None,
        message: t_main("mainUpgrades.compress.counting", None),
    });
}

/// The free bytes on `dir`'s drive; None when not known (or the look-up failed).
async fn known_free_space(free_space: &FreeSpace, dir: &Path) -> Option<i64> {
    free_space(dir).await.unwrap_or(None)
}

/// Compress a game folder with Windows compression (compact.exe /C /EXE:<algorithm>). The files are listed first
/// (links never followed), files of one cluster or less and the types CompactGUI skips are left alone, and the rest
/// go to compact.exe in runs that fit the command line, with progress per file. compact.exe leaves files that are
/// already compressed as they are, whatever their algorithm, so switching algorithm needs /F: it is added when
/// `options.previous_algorithm` (the algorithm the folder was last compressed with, if known) differs from
/// `algorithm`, or when `options.force` is set (slower: every file is redone). The message says how many files
/// compact.exe really compressed. Stopping (the signal) ends compact.exe; files done so far stay compressed. Never
/// fails with an error.
pub async fn compress_folder(
    dir: &Path,
    algorithm: CompressAlgorithm,
    on_progress: &CompressProgress,
    signal: &CancellationToken,
    deps: &CompactDeps,
    options: CompressFolderOptions,
) -> CompressOutcome {
    counting(on_progress);
    let mut files = list_folder_files(dir, deps.io.clone(), Some(signal)).await;
    if signal.is_cancelled() {
        return CompressOutcome::failed(t_main("mainUpgrades.compress.stopped", None));
    }
    files.retain(|f| is_compressible_file(&f.rel_path, f.size));
    if files.is_empty() {
        return CompressOutcome::ok(t_main("mainUpgrades.compress.nothing", None));
    }
    if let Some(free_space) = &deps.free_space {
        let largest = files.iter().map(|f| f.size).max().unwrap_or(0);
        let free = known_free_space(free_space, dir).await;
        if free.is_some_and(|free| free < largest.saturating_mul(2)) {
            return CompressOutcome::failed(t_main("mainUpgrades.compress.noSpace", None));
        }
    }
    let force = options.force.unwrap_or(false)
        || options
            .previous_algorithm
            .is_some_and(|previous| previous != algorithm);
    let paths: Vec<String> = files.into_iter().map(|f| f.rel_path).collect();
    let BatchesResult {
        failed_runs,
        stopped,
        processed,
    } = run_batches(
        dir,
        CompactFileAction::Compress,
        &paths,
        algorithm,
        force,
        on_progress,
        signal,
        deps,
    )
    .await;
    if stopped {
        return CompressOutcome::failed(t_main("mainUpgrades.compress.stopped", None));
    }
    if failed_runs > 0 {
        return CompressOutcome::failed(t_main("mainUpgrades.compress.someFailed", None));
    }
    if processed == 0 {
        return CompressOutcome::ok(t_main("mainUpgrades.compress.alreadyCompressed", None));
    }
    let key = if processed < paths.len() {
        "mainUpgrades.compress.someAlready"
    } else {
        "mainUpgrades.compress.doneFiles"
    };
    CompressOutcome::ok(t_main(
        key,
        Some(&translate_vars! { "count" => processed, "files" => with_thousands(processed) }),
    ))
}

/// The bytes one file takes on disk (a file the look-up fails on counts at its size).
async fn disk_size(dir: &Path, file: &FolderFile, compressed_size: &CompressedSize) -> i64 {
    match compressed_size(&dir.join(&file.rel_path)).await {
        Ok(disk) if disk >= 0 => disk,
        _ => file.size,
    }
}

/// The bytes the files take on disk now, asking compressed_size for each (a file it fails on counts at its size).
async fn bytes_on_disk(
    dir: &Path,
    files: &[FolderFile],
    compressed_size: &CompressedSize,
    signal: &CancellationToken,
) -> i64 {
    futures::stream::iter(0..files.len())
        .take_while(|_| ready(!signal.is_cancelled()))
        .map(|i| async move {
            let file = &files[i];
            disk_size(dir, file, compressed_size).await.min(file.size)
        })
        .buffer_unordered(MEASURE_CONCURRENCY)
        .fold(0, |total: i64, disk| ready(total + disk))
        .await
}

/// The options of [`uncompress_folder`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UncompressFolderOptions {
    /// What the folder took on disk when last measured, if known.
    pub on_disk: Option<i64>,
}

/// Uncompress a game folder (compact.exe /U /EXE: every file, whatever compressed it). Same listing, runs, progress
/// and stopping as compress_folder. With deps.free_space it first refuses when the drive has less free than the space
/// the files will grow by plus the largest file (CompactGUI's guard); how much they take now comes from
/// deps.compressed_size, else from `options.on_disk` (the last measured total), else is not known (then only the
/// largest file is required). Never fails with an error.
pub async fn uncompress_folder(
    dir: &Path,
    on_progress: &CompressProgress,
    signal: &CancellationToken,
    deps: &CompactDeps,
    options: UncompressFolderOptions,
) -> CompressOutcome {
    counting(on_progress);
    let files = list_folder_files(dir, deps.io.clone(), Some(signal)).await;
    if signal.is_cancelled() {
        return CompressOutcome::failed(t_main("mainUpgrades.uncompress.stopped", None));
    }
    if files.is_empty() {
        return CompressOutcome::ok(t_main("mainUpgrades.uncompress.nothing", None));
    }
    if let Some(free_space) = &deps.free_space {
        let size: i64 = files.iter().map(|f| f.size).sum();
        let largest = files.iter().map(|f| f.size).max().unwrap_or(0);
        let on_disk = if let Some(compressed_size) = &deps.compressed_size {
            on_progress(CompressProgressReport {
                progress: None,
                message: t_main("mainUpgrades.uncompress.checkingSpace", None),
            });
            let on_disk = bytes_on_disk(dir, &files, compressed_size, signal).await;
            if signal.is_cancelled() {
                return CompressOutcome::failed(t_main("mainUpgrades.uncompress.stopped", None));
            }
            Some(on_disk)
        } else {
            options.on_disk.map(|on_disk| on_disk.max(0).min(size))
        };
        let needed = on_disk.map_or(0, |on_disk| size - on_disk) + largest;
        let free = known_free_space(free_space, dir).await;
        if free.is_some_and(|free| free < needed) {
            return CompressOutcome::failed(t_main("mainUpgrades.uncompress.noSpace", None));
        }
    }
    let paths: Vec<String> = files.into_iter().map(|f| f.rel_path).collect();
    let BatchesResult {
        failed_runs,
        stopped,
        ..
    } = run_batches(
        dir,
        CompactFileAction::Uncompress,
        &paths,
        DEFAULT_COMPRESS_ALGORITHM,
        false,
        on_progress,
        signal,
        deps,
    )
    .await;
    if stopped {
        return CompressOutcome::failed(t_main("mainUpgrades.uncompress.stopped", None));
    }
    if failed_runs > 0 {
        return CompressOutcome::failed(t_main("mainUpgrades.uncompress.someFailed", None));
    }
    CompressOutcome::ok(t_main(
        "mainUpgrades.uncompress.doneFiles",
        Some(&translate_vars! {
            "count" => paths.len(),
            "files" => with_thousands(paths.len()),
        }),
    ))
}

/// File counts behind a folder's compression state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompressCounts {
    /// Files Windows stores in less space than their size (any type).
    pub compressed_files: i64,
    /// Files worth compressing (is_compressible_file).
    pub eligible: i64,
    /// Of those, the ones stored compressed.
    pub eligible_compressed: i64,
    /// Of the eligible files not stored compressed, the ones changed after the folder was compressed (a game update
    /// rewrote them); None when the time of the compression is not known.
    pub changed: Option<i64>,
}

/// The folder's state from its counts: 'none' when no file is stored compressed. When the time of the last
/// compression is known, 'partial' means files were rewritten since (files compact.exe tried but could not shrink do
/// not count); otherwise 'partial' means some worthwhile files are not compressed (such files then also count).
pub fn compress_state_of(counts: &CompressCounts) -> CompressStateState {
    if counts.compressed_files == 0 {
        return CompressStateState::None;
    }
    let partial = match counts.changed {
        Some(changed) => changed > 0,
        None => counts.eligible_compressed < counts.eligible,
    };
    if partial {
        CompressStateState::Partial
    } else {
        CompressStateState::Compressed
    }
}

/// What measure_folder needs from outside.
#[derive(Clone)]
pub struct MeasureDeps {
    /// The bytes a file takes on disk (GetCompressedFileSizeW); the file's size when it is not compressed.
    pub compressed_size: CompressedSize,
    /// When PlayOut last compressed the folder (ms since 1970), to tell a game update apart from incompressible
    /// files.
    pub compressed_at: Option<i64>,
    pub io: Option<Arc<dyn CompressIo>>,
}

/// A measured game folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderMeasure {
    /// The size of its files.
    pub size: i64,
    /// What they take on disk now.
    pub on_disk: i64,
    pub state: CompressStateState,
}

/// Measure a game folder: the size of its files, what they take on disk now, and its compression state (see
/// compress_state_of). Asks deps.compressed_size for every file (a file it fails on counts at its size). For big
/// games prefer one PowerShell call: measure_folder_script + parse_folder_measure.
pub async fn measure_folder(dir: &Path, deps: &MeasureDeps) -> FolderMeasure {
    let files = list_folder_files(dir, deps.io.clone(), None).await;
    let files = files.as_slice();
    let mut size = 0;
    let mut on_disk = 0;
    let mut counts = CompressCounts {
        changed: deps.compressed_at.map(|_| 0),
        ..CompressCounts::default()
    };
    let mut measured = futures::stream::iter(0..files.len())
        .map(|i| async move { (i, disk_size(dir, &files[i], &deps.compressed_size).await) })
        .buffer_unordered(MEASURE_CONCURRENCY);
    while let Some((i, disk)) = measured.next().await {
        let file = &files[i];
        size += file.size;
        on_disk += disk;
        let packed = disk < file.size;
        if packed {
            counts.compressed_files += 1;
        }
        if is_compressible_file(&file.rel_path, file.size) {
            counts.eligible += 1;
            if packed {
                counts.eligible_compressed += 1;
            } else if deps
                .compressed_at
                .is_some_and(|since| file.mtime_ms > since as f64)
            {
                counts.changed = Some(counts.changed.unwrap_or(0) + 1);
            }
        }
    }
    FolderMeasure {
        size,
        on_disk,
        state: compress_state_of(&counts),
    }
}

/// A PowerShell script (for the PowerShell worker, which converts its result to JSON) that measures a whole folder in
/// one call with GetCompressedFileSizeW: it walks the folder without following links or junctions and returns
/// { size, onDisk, files, compressedFiles, eligible, eligibleCompressed, changed }, with the same rules and limits
/// (MAX_DEPTH, MAX_FILES) as measure_folder. Files NTFS (LZNT1) compressed count in onDisk but not as compressed,
/// since PlayOut did not compress them. `compressed_at` (ms since 1970) is when PlayOut last compressed the folder,
/// if known. Big games take a while: give the worker a long timeout.
pub fn measure_folder_script(dir: &Path, compressed_at: Option<i64>) -> String {
    let dir = ps_quote(&dir.to_string_lossy());
    let skip = SKIPPED_EXTENSIONS
        .iter()
        .map(|e| format!("'{e}'"))
        .collect::<Vec<_>>()
        .join(",");
    let since = compressed_at.unwrap_or(0).max(0);
    [
        format!("$dir = {dir}").as_str(),
        &format!("$sinceMs = [double]{since}"),
        "if (-not ('PlayOutWof.Size' -as [type])) {",
        r#"  Add-Type -Namespace PlayOutWof -Name Size -MemberDefinition '[DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] public static extern uint GetCompressedFileSizeW(string lpFileName, out uint lpFileSizeHigh);'"#,
        "}",
        "$skip = @{}",
        &format!("foreach ($e in @({skip})) {{ $skip[$e] = $true }}"),
        "$since = $null",
        "if ($sinceMs -gt 0) { $since = (New-Object DateTime 1970, 1, 1, 0, 0, 0, ([DateTimeKind]::Utc)).AddMilliseconds($sinceMs) }",
        "$size = [double]0; $onDisk = [double]0",
        "$files = 0; $compressedFiles = 0; $eligible = 0; $eligibleCompressed = 0; $changed = 0",
        "$stack = New-Object System.Collections.Stack",
        "$stack.Push([pscustomobject]@{ d = (New-Object System.IO.DirectoryInfo $dir); depth = 0 })",
        "$full = $false",
        "while ($stack.Count -gt 0 -and -not $full) {",
        "  $top = $stack.Pop()",
        "  $d = $top.d",
        "  try { $items = $d.GetFileSystemInfos() } catch { continue }",
        "  foreach ($i in $items) {",
        "    if (($i.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) { continue }",
        &format!("    if ($i -is [System.IO.DirectoryInfo]) {{ if ($top.depth -lt {MAX_DEPTH}) {{ $stack.Push([pscustomobject]@{{ d = $i; depth = $top.depth + 1 }}) }}; continue }}"),
        &format!("    if ($files -ge {MAX_FILES}) {{ $full = $true; break }}"),
        "    $files++",
        "    $len = [double]$i.Length",
        "    $hi = [uint32]0",
        "    $lo = [PlayOutWof.Size]::GetCompressedFileSizeW($i.FullName, [ref]$hi)",
        "    if ($lo -eq [uint32]::MaxValue -and [Runtime.InteropServices.Marshal]::GetLastWin32Error() -ne 0) { $disk = $len }",
        "    else { $disk = [double]$hi * 4294967296 + [double]$lo }",
        "    $size += $len; $onDisk += $disk",
        "    $lznt1 = ($i.Attributes -band [System.IO.FileAttributes]::Compressed) -ne 0",
        "    $packed = ($disk -lt $len) -and -not $lznt1",
        "    if ($packed) { $compressedFiles++ }",
        &format!("    if ($len -gt {MIN_COMPRESSIBLE_SIZE} -and -not $skip.ContainsKey($i.Extension.ToLowerInvariant())) {{"),
        "      $eligible++",
        "      if ($packed) { $eligibleCompressed++ }",
        "      elseif ($since -ne $null -and $i.LastWriteTimeUtc -gt $since) { $changed++ }",
        "    }",
        "  }",
        "}",
        "[pscustomobject]@{ size = $size; onDisk = $onDisk; files = $files; compressedFiles = $compressedFiles; eligible = $eligible; eligibleCompressed = $eligibleCompressed; changed = $(if ($since -ne $null) { $changed } else { $null }) }",
    ]
    .join("\n")
}

/// A number (or a number written as text) that is finite and not negative.
fn num(value: Option<&Value>) -> Option<f64> {
    let n = match value? {
        Value::String(text) => js_number(text),
        Value::Number(n) => n.as_f64()?,
        _ => return None,
    };
    (n.is_finite() && n >= 0.0).then_some(n)
}

/// A script's result: the object itself, or its JSON text parsed (None when that is not JSON).
fn result_value(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => serde_json::from_str(text).ok(),
        other => Some(other.clone()),
    }
}

/// Read measure_folder_script's result (the parsed object, or its JSON text) into the size, the bytes on disk and the
/// compression state; None when it is not that shape.
pub fn parse_folder_measure(value: &Value) -> Option<FolderMeasure> {
    let value = result_value(value)?;
    let o = value.as_object()?;
    let int = |key: &str| num(o.get(key)).map(|n| n as i64);
    Some(FolderMeasure {
        size: int("size")?,
        on_disk: int("onDisk")?,
        state: compress_state_of(&CompressCounts {
            compressed_files: int("compressedFiles")?,
            eligible: int("eligible")?,
            eligible_compressed: int("eligibleCompressed")?,
            changed: int("changed"),
        }),
    })
}

/// Read CompactGUI's community database (database.json: an array of { SteamID, CompressionResults: [{ CompType,
/// BeforeBytes, AfterBytes, TotalResults }] }) into Steam app id -> estimated saving (0..1 of the size). The estimate
/// is CompactGUI's: the after/before ratios weighted by their number of results, over every algorithm, or only the
/// one given. Results with a zero size and games without results are left out; text that is not the database gives
/// an empty map.
pub fn parse_compact_database(
    json: &str,
    algorithm: Option<CompressAlgorithm>,
) -> IndexMap<String, f64> {
    let mut out = IndexMap::new();
    let Ok(Value::Array(data)) = serde_json::from_str::<Value>(json) else {
        return out;
    };
    let wanted = algorithm.map(database_comp_type);
    for entry in &data {
        let id = match entry.get("SteamID") {
            Some(Value::String(id)) => id.clone(),
            // String(number): its digits when it is whole, else text the check below refuses.
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|n| *n < 1e21)
                .map_or_else(String::new, |n| n.to_string()),
            _ => String::new(),
        };
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || id == "0" {
            continue;
        }
        let Some(Value::Array(results)) = entry.get("CompressionResults") else {
            continue;
        };
        let mut weighted = 0.0;
        let mut weights = 0.0;
        for res in results {
            if wanted.is_some() && res.get("CompType").and_then(Value::as_f64) != wanted {
                continue;
            }
            let amount = |key: &str| num(res.get(key)).filter(|n| *n != 0.0);
            let (Some(before), Some(after), Some(results)) = (
                amount("BeforeBytes"),
                amount("AfterBytes"),
                amount("TotalResults"),
            ) else {
                continue;
            };
            weighted += (after / before) * results;
            weights += results;
        }
        if weights == 0.0 {
            continue;
        }
        let saving: f64 = 1.0 - weighted / weights;
        out.insert(id, saving.clamp(0.0, 1.0));
    }
    out
}

/// The file system and drive type of a folder's volume.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VolumeInfo {
    /// "NTFS", "exFAT", "FAT32", "ReFS"…; None when unknown.
    pub file_system: Option<String>,
    /// A network drive.
    pub network: bool,
    /// The folder itself has the NTFS (LZNT1) Compressed attribute ("compress contents to save disk space"); false
    /// when unknown.
    pub folder_compressed: bool,
}

/// A PowerShell script (for the PowerShell worker) returning { fileSystem, network, folderCompressed } for a folder:
/// its drive's file system and type, and whether the folder has the NTFS (LZNT1) Compressed attribute.
pub fn volume_info_script(dir: &Path) -> String {
    let dir = ps_quote(&dir.to_string_lossy());
    [
        format!("$dir = {dir}").as_str(),
        "$lznt1 = $false",
        "try { $lznt1 = ([System.IO.File]::GetAttributes($dir) -band [System.IO.FileAttributes]::Compressed) -ne 0 } catch { }",
        "try {",
        "  $drive = New-Object System.IO.DriveInfo ([System.IO.Path]::GetPathRoot($dir))",
        "  [pscustomobject]@{ fileSystem = $drive.DriveFormat; network = ($drive.DriveType -eq [System.IO.DriveType]::Network); folderCompressed = $lznt1 }",
        "} catch {",
        "  [pscustomobject]@{ fileSystem = $null; network = $false; folderCompressed = $lznt1 }",
        "}",
    ]
    .join("\n")
}

/// Read volume_info_script's result (the parsed object or its JSON text); None when it is not that shape.
pub fn parse_volume_info(value: &Value) -> Option<VolumeInfo> {
    let value = result_value(value)?;
    let o = value.as_object()?;
    let flag = |key: &str| o.get(key) == Some(&Value::Bool(true));
    Some(VolumeInfo {
        file_system: o
            .get("fileSystem")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        network: flag("network"),
        folder_compressed: flag("folderCompressed"),
    })
}

/// A folder's drive (volume_info_script + parse_volume_info); None when it cannot be read.
pub type VolumeInfoFn =
    Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<Option<VolumeInfo>>> + Send + Sync>;

/// What compress_unavailable needs from outside.
#[derive(Clone)]
pub struct UnavailableDeps {
    /// The folder's drive (volume_info_script + parse_volume_info); None when it cannot be read.
    pub volume_info: VolumeInfoFn,
    /// The Windows folder (%WINDIR%), refused like CompactGUI does. Default C:\Windows.
    pub windows_dir: Option<PathBuf>,
    pub io: Option<Arc<dyn CompressIo>>,
}

impl UnavailableDeps {
    /// Only `volume_info`, everything else left at its default.
    pub fn new(volume_info: VolumeInfoFn) -> Self {
        UnavailableDeps {
            volume_info,
            windows_dir: None,
            io: None,
        }
    }
}

/// True when `child` is `parent` or inside it, whatever the letter case (Node's `relative`: a first folder whose name
/// starts with ".." does not count as inside).
fn is_inside(child: &str, parent: &Path) -> bool {
    let child = resolve(child.to_lowercase());
    let parent = resolve(parent.to_string_lossy().to_lowercase());
    child
        .strip_prefix(&parent)
        .is_ok_and(|rel| !rel.to_string_lossy().starts_with(".."))
}

static LONG_UNC_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\\/]{2}[?.][\\/][Uu][Nn][Cc][\\/]").expect("static regex"));
static LONG_LOCAL_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([\\/]{2}[?.][\\/])[A-Za-z]:").expect("static regex"));

/// A path without the Windows long-path prefix: "\\?\D:\X" and "\\.\D:\X" become "D:\X", "\\?\UNC\server\share"
/// becomes "\\server\share". Other paths are returned as they are.
fn strip_long_path_prefix(dir: &str) -> String {
    if let Some(unc) = LONG_UNC_PREFIX.find(dir) {
        return format!(r"\\{}", &dir[unc.end()..]);
    }
    match LONG_LOCAL_PREFIX.captures(dir) {
        Some(local) => dir[local[1].len()..].to_string(),
        None => dir.to_string(),
    }
}

/// Why a game folder cannot be compressed here, or None when it can: a protected folder (WindowsApps), a missing
/// folder, a whole drive, the Windows folder, a OneDrive folder, a network drive (a UNC path or a network drive
/// letter), a drive that is not NTFS, or a folder NTFS-compressed (LZNT1) already, which CompactGUI also leaves alone.
/// A long-path prefix ("\\?\") is ignored. When the drive cannot be read, compression is allowed (compact.exe then
/// reports its own failure).
pub async fn compress_unavailable(dir: &Path, deps: &UnavailableDeps) -> Option<String> {
    let full_path = resolve(strip_long_path_prefix(&dir.to_string_lossy()));
    let full = full_path.to_string_lossy();
    let lower = full.to_lowercase();
    let segments: Vec<&str> = lower.split(['\\', '/']).collect();
    if segments.contains(&"windowsapps") {
        return Some(t_main("mainUpgrades.compress.protected", None));
    }
    let io = deps.io.clone().unwrap_or_else(node_compress_io);
    if !io.stat(&full_path).await.is_ok_and(|st| st.is_directory) {
        return Some(t_main("mainUpgrades.compress.folderMissing", None));
    }
    if trim_trailing_separators(&full).len() <= root_len(&full) {
        return Some(t_main("mainUpgrades.compress.wholeDrive", None));
    }
    let windows_dir = deps
        .windows_dir
        .as_deref()
        .unwrap_or(Path::new(r"C:\Windows"));
    if is_inside(&full, windows_dir) {
        return Some(t_main("mainUpgrades.compress.windows", None));
    }
    if segments
        .iter()
        .any(|s| *s == "onedrive" || s.starts_with("onedrive - "))
    {
        return Some(t_main("mainUpgrades.compress.oneDrive", None));
    }
    let mut chars = full.chars();
    let is_separator = |c: Option<char>| matches!(c, Some('\\' | '/'));
    if is_separator(chars.next()) && is_separator(chars.next()) {
        return Some(t_main("mainUpgrades.compress.network", None));
    }
    let volume = (deps.volume_info)(&full_path)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if volume.network {
        return Some(t_main("mainUpgrades.compress.network", None));
    }
    if let Some(file_system) = volume.file_system.filter(|fs| !fs.is_empty()) {
        if file_system.to_uppercase() != "NTFS" {
            return Some(t_main(
                "mainUpgrades.compress.notNtfs",
                Some(&translate_vars! { "fileSystem" => file_system }),
            ));
        }
    }
    if volume.folder_compressed {
        return Some(t_main("mainUpgrades.compress.ntfsCompressed", None));
    }
    None
}
