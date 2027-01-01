//! Settings › Convert's runs: each picked file (or folder) through the direction's converter targets, one file at a
//! time (or all together, for packages the converter combines with their updates). A result is written next to the
//! original; only a complete result the converter verified sends the original and the files it needs to the Recycle
//! Bin, and moves the game's library record (play time, sessions, art) to the new file. A two-step direction goes
//! through a temporary file in the work folder.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::convert::{
    convert_pair, direction_formats, ConvertBuiltIn, ConvertDirection, ConvertDirectionRequest,
    ConvertDownloading, ConvertFormat, ConvertItem, ConvertItemState, ConvertMissing, ConvertNeed,
    ConvertRequest, ConvertStatus, ConvertTool, DirectionFormats, XboxCommand,
};
use playout_shared::translate_vars;
use playout_shared::types::{Game, SourceId};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::emulation::rom_scanner::{
    game_folder_executable_file, ps3_folder_kind, rom_game_folder,
};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::services::held_files::is_held_dir_name;
use crate::util::fs::is_file;
use crate::util::ids::make_game_id;
use crate::util::paths::lexical_normalize;
use crate::util::real_fs::{rm, RmOptions};

use super::converter_tool::{
    ensure_converter, installed_converter, version_at_least, ConverterInstall, ConverterToolDeps,
    OnBytes, MIN_CONVERTER_VERSION,
};
use super::god::{god_games, god_packages_in, locale_compare};
use super::ps4_pkg::{unpack_ps4_pkg, PkgError, UnpackOptions, UnpackProgress, UnpackResult};
use super::requirements::{
    find_tools, missing_for, need_place, tool_args, ConvertTools, FindToolsDeps,
};
use super::sources::{m3u_files, source_files};
use super::xbox_helper::{helper_output, helper_present, spawn_helper, HelperRun, PARTIAL_MARKER};
use crate::emulation::ps3_hdd::ps3_disc_encrypted;

// ---------------------------------------------------------------------------------------------------------------
// The dependencies
// ---------------------------------------------------------------------------------------------------------------

/// Maps a media URL of a game to the URL of the same file in the game's moved media folder.
pub type MediaUrl = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// The library, as far as Convert needs it (TS `deps.library`).
pub trait ConvertLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    /// Moves a ROM game's record to its converted file; the new id, or `None` when nothing moved.
    fn rekey_rom(
        &self,
        from_id: &str,
        external_id: &str,
        rom_path: &str,
        media_url: Option<MediaUrl>,
    ) -> Option<String>;
}

/// The image cache, as far as Convert needs it (TS `deps.imageCache`).
#[async_trait]
pub trait ConvertImageCache: Send + Sync {
    /// Move a game's media folder to another game id; resolves to the map from each old media URL to the moved one.
    async fn move_game(&self, from_id: &str, to_id: &str) -> anyhow::Result<MediaUrl>;
}

/// Told each line a program prints.
pub type OnLine = Arc<dyn Fn(&str) + Send + Sync>;

/// Run the converter, telling each line it prints; resolves to its exit code.
pub type ConvertRun = Arc<
    dyn Fn(
            PathBuf,
            Vec<String>,
            OnLine,
            CancellationToken,
        ) -> BoxFuture<'static, anyhow::Result<i32>>
        + Send
        + Sync,
>;

/// The converter, downloaded when it has to be.
pub type ConvertEnsure =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<ConverterInstall>> + Send + Sync>;

/// Unpack a PS4 package (the package, the folder to make, the options).
pub type ConvertUnpackPs4 = Arc<
    dyn Fn(PathBuf, PathBuf, UnpackOptions) -> BoxFuture<'static, anyhow::Result<UnpackResult>>
        + Send
        + Sync,
>;

pub struct ConvertServiceDeps {
    /// Where the converter is downloaded to (`<userData>\tools\game-format-converter`).
    pub tool_root: PathBuf,
    /// Temporary files of two-step directions (`<userData>\tools\convert-work`).
    pub work_dir: PathBuf,
    pub emulation_dir: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    pub emulator_path: Arc<dyn Fn(&str) -> BoxFuture<'static, Option<PathBuf>> + Send + Sync>,
    pub library: Arc<dyn ConvertLibrary>,
    /// A ROM system's file and folder extensions (lowercase, with the dot), `None` for an unknown system.
    pub rom_extensions: Arc<dyn Fn(&str) -> Option<Vec<String>> + Send + Sync>,
    pub image_cache: Arc<dyn ConvertImageCache>,
    /// Send a file or folder to the Recycle Bin.
    pub trash: Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    /// Rescan the ROM folder (the converted games' new files).
    pub rescan_roms: Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    pub emit: Arc<dyn Fn(ConvertStatus) + Send + Sync>,
    pub log: Logger,
    /// Tests: run the converter, telling each line it prints; resolves to its exit code.
    pub run: Option<ConvertRun>,
    /// Tests.
    pub ensure: Option<ConvertEnsure>,
    /// Tests: unpack a PS4 package (PlayOut's own unpacker otherwise).
    pub unpack_ps4: Option<ConvertUnpackPs4>,
    /// The Xbox image helper (`resources\xbox\PlayOutXbox.exe`), which runs every Xbox / Xbox 360 direction.
    pub xbox_helper: Option<PathBuf>,
    /// Tests: run the Xbox helper (spawned otherwise).
    pub run_helper: Option<HelperRun>,
    /// The PS5 package helper (`resources\ps5pkg\PlayOutPs5Pkg.exe`, ps5pkg-helper/: PS5PKGTool's extraction), which
    /// unpacks fake PS5 packages. It is run with `run_helper` too (same one-JSON-object-per-line output).
    pub ps5_helper: Option<PathBuf>,
}

// PORT-NOTE: main_process hands the library service itself over as `library` (as the original did): this is the
// narrow view of it Convert uses.
impl ConvertLibrary for crate::services::library_service::LibraryService {
    fn games(&self) -> Vec<Game> {
        crate::services::library_service::LibraryService::games(self)
    }

    fn rekey_rom(
        &self,
        from_id: &str,
        external_id: &str,
        rom_path: &str,
        media_url: Option<MediaUrl>,
    ) -> Option<String> {
        crate::services::library_service::LibraryService::rekey_rom(
            self,
            from_id,
            external_id,
            rom_path,
            media_url,
        )
    }
}

/// A refusal of `start` that callers tell apart (the original set a `code` on the error): Trim Games tells a refusal
/// about one file from one about the run, in any language.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    /// `code: 'convert-path'`: a picked path is not of the direction's format.
    #[error("{0}")]
    Path(String),
    /// `code: 'convert-busy'`: a conversion is already running.
    #[error("{0}")]
    Busy(String),
}

impl ConvertError {
    /// The original error's `code`.
    pub fn code(&self) -> &'static str {
        match self {
            ConvertError::Path(_) => "convert-path",
            ConvertError::Busy(_) => "convert-busy",
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Verdicts
// ---------------------------------------------------------------------------------------------------------------

/// The converter's verdict on an input: `state` is `Done`, `Failed` or `Skipped`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub state: ConvertItemState,
    pub detail: String,
}

/// A verdict with the input it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedVerdict {
    pub name: String,
    pub state: ConvertItemState,
    pub detail: String,
}

/// `/^(OK|FAIL|SKIP)\s+(.+?):\s*(.*)$/`: JavaScript's `.` stops at every line terminator, a lone \r included.
static VERDICT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(OK|FAIL|SKIP)\s+([^\n\r\u{2028}\u{2029}]+?):\s*([^\n\r\u{2028}\u{2029}]*)$")
        .expect("a valid pattern")
});

/// `text.trim()`: JavaScript also counts the byte order mark as white space.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// "OK   Game.iso: …", "FAIL Game.iso: …", "SKIP Game.iso: …": the converter's verdict, with the input it names.
pub fn read_verdict(line: &str) -> Option<NamedVerdict> {
    let m = VERDICT.captures(js_trim(line))?;
    Some(NamedVerdict {
        name: m[2].to_string(),
        state: match &m[1] {
            "OK" => ConvertItemState::Done,
            "FAIL" => ConvertItemState::Failed,
            _ => ConvertItemState::Skipped,
        },
        detail: js_trim(&m[3]).to_string(),
    })
}

/// The verdict on the input named `name`, if the line is one.
pub fn parse_verdict(line: &str, name: &str) -> Option<Verdict> {
    let v = read_verdict(line)?;
    if v.name != name {
        return None;
    }
    Some(Verdict {
        state: v.state,
        detail: v.detail,
    })
}

/// The converter refused the target for this file ("can't become 'cue' (it can become: …)"): try the next one.
fn refused_target(v: &Verdict) -> bool {
    v.state == ConvertItemState::Failed && v.detail.contains("can't become '")
}

/// An OK that did not make everything: some results were already there (the converter keeps its sources then).
fn partly_existing(detail: &str) -> bool {
    detail.to_lowercase().contains("already existed")
}

const ABORTED: i32 = 130;

// ---------------------------------------------------------------------------------------------------------------
// Paths as text (Node's `path`), and small file helpers
// ---------------------------------------------------------------------------------------------------------------

fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// A path as the text the items, the events and the library hold.
fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// Node's `basename(path)`.
fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches(is_sep);
    match trimmed.rfind(is_sep) {
        Some(at) => trimmed[at + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// Node's `extname(path)`: from the last dot of the name ('' when it has none, or only a leading one).
fn extname(path: &str) -> String {
    let name = basename(path);
    match name.rfind('.') {
        None | Some(0) => String::new(),
        Some(_) if name == ".." => String::new(),
        Some(at) => name[at..].to_string(),
    }
}

/// Node's `basename(path, extname(path))`.
fn stem(path: &str) -> String {
    let name = basename(path);
    let ext = extname(path);
    if !ext.is_empty() && name.len() > ext.len() && name.ends_with(&ext) {
        name[..name.len() - ext.len()].to_string()
    } else {
        name
    }
}

/// Node's `dirname(path)`.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => text(parent),
        Some(_) => ".".to_string(),
        None => path.to_string(),
    }
}

/// Node's `join(dir, name)`: normalized, so a picked "C:/roms/Game.iso" gives its results with one kind of separator
/// (they are compared as text with the paths the helpers report).
fn join(dir: &str, name: &str) -> String {
    text(lexical_normalize(Path::new(dir).join(name)))
}

/// An exit code as Node reports it: Windows codes are unsigned (3221225477 for 0xC0000005, not -1073741819).
fn exit_code(code: i32) -> i64 {
    if cfg!(windows) {
        i64::from(code as u32)
    } else {
        i64::from(code)
    }
}

/// Node's `relative(from, to)`: the way from one folder to a path; `to` itself (absolute) when they share no root.
fn relative(from: &str, to: &str) -> String {
    let from = crate::util::paths::resolve(from);
    let to = crate::util::paths::resolve(to);
    let parts = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    let a = parts(&from);
    let b = parts(&to);
    let same = |x: &str, y: &str| {
        if cfg!(windows) {
            x.to_lowercase() == y.to_lowercase()
        } else {
            x == y
        }
    };
    let mut shared = 0;
    while shared < a.len() && shared < b.len() && same(&a[shared], &b[shared]) {
        shared += 1;
    }
    if shared == 0 {
        return text(&to);
    }
    let mut out: Vec<String> = vec!["..".to_string(); a.len() - shared];
    out.extend(b[shared..].iter().cloned());
    out.join(std::path::MAIN_SEPARATOR_STR)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The entries of `dir`, without a recompilation's hidden holding folder (.playout-held): a disc image moved aside
/// while a conversion runs in the same folder is never taken for this run's output, nor removed with it.
async fn list_names(dir: impl AsRef<Path>) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(mut reader) = tokio::fs::read_dir(dir.as_ref()).await else {
        return names;
    };
    loop {
        match reader.next_entry().await {
            Ok(Some(entry)) => {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !is_held_dir_name(&name) {
                    names.push(name);
                }
            }
            Ok(None) => break,
            // readdir failed as a whole: nothing is listed.
            Err(_) => return Vec::new(),
        }
    }
    names
}

async fn is_directory(path: impl AsRef<Path>) -> bool {
    tokio::fs::metadata(path.as_ref())
        .await
        .is_ok_and(|m| m.is_dir())
}

async fn exists(path: impl AsRef<Path>) -> bool {
    tokio::fs::metadata(path.as_ref()).await.is_ok()
}

/// `fs.rm(path, { recursive: true, force: true })`: a folder with everything in it, or a file; nothing there is fine.
async fn remove_all(path: impl AsRef<Path>) -> std::io::Result<()> {
    let options = RmOptions {
        recursive: true,
        force: true,
        ..RmOptions::default()
    };
    rm(path, options).await
}

/// Remove what a stopped or refused run wrote (the entries of `dir` that were not in `before`).
pub async fn remove_new(dir: impl AsRef<Path>, before: &HashSet<String>) {
    let dir = dir.as_ref();
    for name in list_names(dir).await {
        if !before.contains(&name) && !is_held_dir_name(&name) {
            let _ = remove_all(dir.join(&name)).await;
        }
    }
}

/// Of the new entries in `dir`, the converted game itself: one of the target format's files (or a folder for a folder
/// format). The converter writes some results into a folder of their own (`Game\Game.cue` with its BINs): those files
/// move up next to the original when nothing there has their names, so the result sits where the original was.
pub async fn primary_output(
    dir: impl AsRef<Path>,
    made: &[String],
    format: &ConvertFormat,
) -> anyhow::Result<Option<PathBuf>> {
    let dir = dir.as_ref();
    let matches = |name: &str| -> bool { format.exts.contains(&extname(name).to_lowercase()) };
    let made: Vec<&String> = made.iter().filter(|name| !is_held_dir_name(name)).collect();
    for name in &made {
        let path = lexical_normalize(dir.join(name));
        let folder = is_directory(&path).await;
        let hit = if format.is_folder() {
            folder
        } else {
            !folder && matches(name)
        };
        if hit {
            return Ok(Some(path));
        }
    }
    if format.is_folder() {
        return Ok(None);
    }
    for name in &made {
        let sub = lexical_normalize(dir.join(name));
        if !is_directory(&sub).await {
            continue;
        }
        // Not through list_names: everything in the converter's own folder moves up.
        let mut inside: Vec<String> = Vec::new();
        let mut reader = tokio::fs::read_dir(&sub).await?;
        while let Some(entry) = reader.next_entry().await? {
            inside.push(entry.file_name().to_string_lossy().into_owned());
        }
        let Some(game) = inside.iter().find(|n| matches(n)).cloned() else {
            continue;
        };
        let mut taken = false;
        for n in &inside {
            if exists(dir.join(n)).await {
                taken = true;
            }
        }
        if taken {
            return Ok(Some(sub.join(game)));
        }
        for n in &inside {
            tokio::fs::rename(sub.join(n), dir.join(n)).await?;
        }
        let _ = tokio::fs::remove_dir(&sub).await;
        return Ok(Some(lexical_normalize(dir.join(game))));
    }
    Ok(None)
}

fn same_path(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// `output` renamed to `original` (whose file went to the Recycle Bin), when that name is free and both share a folder
/// and an extension; else `output` as it is.
pub async fn take_name(output: impl AsRef<Path>, original: impl AsRef<Path>) -> PathBuf {
    let output_path = output.as_ref().to_path_buf();
    let original_path = original.as_ref().to_path_buf();
    let output = text(&output_path);
    let original = text(&original_path);
    if same_path(&output, &original) {
        return output_path;
    }
    if dirname(&output).to_lowercase() != dirname(&original).to_lowercase() {
        return output_path;
    }
    if extname(&output).to_lowercase() != extname(&original).to_lowercase() {
        return output_path;
    }
    if exists(&original_path).await {
        return output_path;
    }
    // free
    match tokio::fs::rename(&output_path, &original_path).await {
        Ok(()) => original_path,
        Err(_) => output_path,
    }
}

/// What is at `out` is the Xbox helper's own result: it exited 0 and its done line names `out` (and, for a file, its
/// size is the one reported). Anything else there is not this run's to remove.
async fn made_by_this_run(
    code: i32,
    reported: Option<&str>,
    out: &str,
    result: Option<&Value>,
) -> bool {
    let Some(reported) = reported.filter(|r| !r.is_empty()) else {
        return false;
    };
    if code != 0 || !same_path(reported, out) {
        return false;
    }
    let Ok(stat) = tokio::fs::metadata(out).await else {
        return false;
    };
    let expected = result
        .and_then(|r| r.get("outputBytes"))
        .and_then(Value::as_f64);
    !(stat.is_file() && expected.is_some_and(|bytes| stat.len() as f64 != bytes))
}

/// A step's targets: `a|b` names alternatives, tried in order.
fn alternatives(step: &str) -> Vec<&str> {
    step.split('|').filter(|s| !s.is_empty()).collect()
}

/// One line of a helper (the Xbox image helper, the PS5 package helper): its JSON object when the line is one of the
/// helper's own (`progress`, `done` or `error`), `None` for anything else (stderr's free-form diagnostics).
///
/// PORT-NOTE: the original read `parseHelperLine`'s result through casts, fields the Xbox helper's line type does not
/// name included (the PS5 helper's `done` / `total`); the object is kept whole here so every field stays readable.
fn helper_json(line: &str) -> Option<Value> {
    let trimmed = js_trim(line);
    if !trimmed.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    match value.get("type").and_then(Value::as_str) {
        Some("progress" | "done" | "error") => Some(value),
        _ => None,
    }
}

/// The converter itself (a packed program that runs a child of its own): each line of its stdout and stderr is told.
fn default_run(
    exe: PathBuf,
    args: Vec<String>,
    on_line: OnLine,
    signal: CancellationToken,
) -> BoxFuture<'static, anyhow::Result<i32>> {
    async move {
        if signal.is_cancelled() {
            return Ok(ABORTED);
        }
        let mut command = tokio::process::Command::new(&exe);
        command
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let cwd = dirname(&text(&exe));
        if cwd != "." {
            command.current_dir(&cwd);
        }
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn()?;
        crate::util::child_job::end_with_playout(&child);
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut buffered = String::new();
        // Both pipes feed one buffer, as they did: whole lines are told, the rest waits for its end.
        let take = |chunk: &[u8], buffered: &mut String| {
            buffered.push_str(&String::from_utf8_lossy(chunk));
            while let Some(at) = buffered.find('\n') {
                let whole: String = buffered.drain(..=at).collect();
                let line = whole.strip_suffix('\n').unwrap_or(&whole);
                let line = line.strip_suffix('\r').unwrap_or(line);
                if !js_trim(line).is_empty() {
                    on_line(line);
                }
            }
        };
        // The converter is a packed program that runs a child of its own: the whole tree goes.
        let abort = |child: &mut tokio::process::Child| match child.id() {
            Some(pid) => {
                let mut kill = tokio::process::Command::new("taskkill");
                kill.args(["/T", "/F", "/PID", &pid.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                #[cfg(windows)]
                kill.creation_flags(CREATE_NO_WINDOW);
                if kill.spawn().is_err() {
                    let _ = child.start_kill();
                }
            }
            None => {
                let _ = child.start_kill();
            }
        };
        let mut aborted = false;
        let mut out_buf = vec![0u8; 16 * 1024];
        let mut err_buf = vec![0u8; 16 * 1024];
        while stdout.is_some() || stderr.is_some() {
            tokio::select! {
                read = read_some(&mut stdout, &mut out_buf), if stdout.is_some() => match read {
                    Some(n) => take(&out_buf[..n], &mut buffered),
                    None => stdout = None,
                },
                read = read_some(&mut stderr, &mut err_buf), if stderr.is_some() => match read {
                    Some(n) => take(&err_buf[..n], &mut buffered),
                    None => stderr = None,
                },
                _ = signal.cancelled(), if !aborted => {
                    aborted = true;
                    abort(&mut child);
                }
            }
        }
        let status = loop {
            tokio::select! {
                status = child.wait() => break status?,
                _ = signal.cancelled(), if !aborted => {
                    aborted = true;
                    abort(&mut child);
                }
            }
        };
        if !js_trim(&buffered).is_empty() {
            on_line(&buffered);
        }
        Ok(status.code().unwrap_or(1))
    }
    .boxed()
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The next bytes of a pipe; `None` once it is closed (or broken).
async fn read_some<R: tokio::io::AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buf: &mut [u8],
) -> Option<usize> {
    match pipe {
        Some(pipe) => match pipe.read(buf).await {
            Ok(0) | Err(_) => None,
            Ok(n) => Some(n),
        },
        None => std::future::pending().await,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------------------------

/// One picked file (or folder) of the run. Shared: the run changes it as it goes, and every status tells it as it is.
type Item = Arc<Mutex<ConvertItem>>;

fn new_item(path: &str, state: ConvertItemState) -> Item {
    Arc::new(Mutex::new(ConvertItem {
        path: path.to_string(),
        state,
        detail: None,
        output: None,
        progress: None,
    }))
}

/// The item's new state, with its detail when one is given (the detail it had stays otherwise).
fn settle(item: &Item, state: ConvertItemState, detail: Option<String>) {
    let mut it = item.lock();
    it.state = state;
    if detail.is_some() {
        it.detail = detail;
    }
}

/// The key of an item in `State::keep_original` (the original keyed a WeakMap by the item itself).
fn item_key(item: &Item) -> usize {
    Arc::as_ptr(item) as usize
}

fn t(key: &str) -> String {
    t_main(key, None)
}

#[derive(Default)]
struct State {
    tool: Option<ConverterInstall>,
    downloading: Option<ConvertDownloading>,
    running: bool,
    items: Vec<Item>,
    error: Option<String>,
    controller: Option<CancellationToken>,
    /// PlayOut is closing (close()): no run starts any more.
    closed: bool,
    /// The run going on, until it has ended and cleaned up.
    task: Option<Shared<BoxFuture<'static, ()>>>,
    /// Items done whose original stays, and why (an Xbox extract that had to rename files for Windows).
    keep_original: HashMap<usize, String>,
    last_bytes_emit: i64,
}

struct StepResult {
    verdict: Option<Verdict>,
    /// Verdicts on inputs other than the one given (a folder that holds other games).
    others: usize,
    code: i32,
    before: HashSet<String>,
    /// Every verdict the converter gave, by the input it names, in the order they came.
    verdicts: IndexMap<String, Verdict>,
}

#[derive(Default)]
struct StepLines {
    verdict: Option<Verdict>,
    others: usize,
    verdicts: IndexMap<String, Verdict>,
}

/// What a helper said while it ran.
#[derive(Default)]
struct HelperLines {
    done: Option<Value>,
    failure: Option<String>,
    last_emit: i64,
}

impl HelperLines {
    /// Whether a status is due (one every half second at most), noting it as told.
    fn emit_due(&mut self) -> bool {
        let now = now_ms();
        if now - self.last_emit >= 500 {
            self.last_emit = now;
            true
        } else {
            false
        }
    }
}

struct Inner {
    deps: ConvertServiceDeps,
    state: Mutex<State>,
}

impl Inner {
    fn snapshot(&self) -> ConvertStatus {
        let s = self.state.lock();
        ConvertStatus {
            tool: s.tool.as_ref().map(|tool| ConvertTool {
                version: tool.version.clone(),
            }),
            downloading: s.downloading.clone(),
            running: s.running,
            items: s.items.iter().map(|i| i.lock().clone()).collect(),
            error: s.error.clone().filter(|e| !e.is_empty()),
        }
    }

    fn emit(&self) {
        // Outside the lock: the listener may ask for the status.
        let status = self.snapshot();
        (self.deps.emit)(status);
    }

    fn items(&self) -> Vec<Item> {
        self.state.lock().items.clone()
    }

    fn on_bytes(&self, done: u64, total: u64) {
        let now = now_ms();
        {
            let mut s = self.state.lock();
            if now - s.last_bytes_emit < 250 && done < total {
                return;
            }
            s.last_bytes_emit = now;
            s.downloading = Some(ConvertDownloading {
                fraction: if total > 0 {
                    Some((done as f64 / total as f64).min(1.0))
                } else {
                    None
                },
            });
        }
        self.emit();
    }

    async fn run(
        &self,
        exe: &Path,
        args: Vec<String>,
        on_line: OnLine,
        signal: &CancellationToken,
    ) -> anyhow::Result<i32> {
        match &self.deps.run {
            Some(run) => run(exe.to_path_buf(), args, on_line, signal.clone()).await,
            None => default_run(exe.to_path_buf(), args, on_line, signal.clone()).await,
        }
    }

    async fn ensure(self: &Arc<Self>) -> anyhow::Result<ConverterInstall> {
        if let Some(ensure) = &self.deps.ensure {
            return ensure().await;
        }
        let this = self.clone();
        let on_bytes: OnBytes = Arc::new(move |done, total| this.on_bytes(done, total));
        ensure_converter(
            &ConverterToolDeps {
                root: self.deps.tool_root.clone(),
                log: self.deps.log.clone(),
                fetch: None,
            },
            Some(on_bytes),
        )
        .await
    }

    async fn unpack_ps4(
        &self,
        pkg: &str,
        out_dir: &str,
        options: UnpackOptions,
    ) -> anyhow::Result<UnpackResult> {
        match &self.deps.unpack_ps4 {
            Some(unpack) => unpack(PathBuf::from(pkg), PathBuf::from(out_dir), options).await,
            None => unpack_ps4_pkg(Path::new(pkg), Path::new(out_dir), options).await,
        }
    }

    async fn run_helper(
        &self,
        exe: &Path,
        args: Vec<String>,
        on_line: OnLine,
        signal: &CancellationToken,
    ) -> anyhow::Result<i32> {
        match &self.deps.run_helper {
            Some(run) => run(exe.to_path_buf(), args, on_line, signal.clone()).await,
            None => spawn_helper(exe.to_path_buf(), args, on_line, signal.clone()).await,
        }
    }

    fn resolve_direction(
        &self,
        request: &ConvertDirectionRequest,
    ) -> anyhow::Result<DirectionFormats<'static>> {
        convert_pair(&request.platform_id, &request.pair_id)
            .and_then(|pair| direction_formats(pair, request.reversed))
            .ok_or_else(|| anyhow!(t("mainConvert.notOffered")))
    }

    async fn tools_for(
        &self,
        request: &ConvertDirectionRequest,
    ) -> anyhow::Result<(ConvertTools, Vec<ConvertMissing>)> {
        let direction = self.resolve_direction(request)?.direction;
        let needs: &[ConvertNeed] = direction.needs.as_deref().unwrap_or(&[]);
        let emulation_dir = (self.deps.emulation_dir)();
        let tools = find_tools(
            needs,
            &FindToolsDeps {
                emulation_dir: emulation_dir.clone(),
                emulator_path: self.deps.emulator_path.clone(),
            },
        )
        .await;
        let missing = missing_for(needs, &tools, &emulation_dir);
        Ok((tools, missing))
    }

    /// The library's ROM game whose file (or one of its files) is among `sources`, if any.
    fn game_of(&self, sources: &[String]) -> Option<Game> {
        self.deps.library.games().into_iter().find(|g| {
            if g.source != SourceId::Rom {
                return false;
            }
            let Some(rom_path) = g.rom_path.as_deref().filter(|p| !p.is_empty()) else {
                return false;
            };
            let folder = rom_game_folder(rom_path, g).unwrap_or_else(|| rom_path.to_string());
            sources
                .iter()
                .any(|s| same_path(s, rom_path) || same_path(s, &folder))
        })
    }

    /// Where a converted game's library record goes for this result, as the ROM scan will find it: the result itself
    /// when its system lists it (a folder: when its name carries one of the system's folder extensions); a PS3 game
    /// folder (PS3_GAME, or USRDIR with PARAM.SFO) itself; for another extracted game folder, the file the scan makes
    /// it one game through (an Xbox 360 game's default.xex, an Xbox game's default.xbe, a PS4 dump's eboot.bin), else
    /// the first file in it with one of the system's extensions. `None` when the system cannot list the result (an
    /// Xbox 360 game as CHD): the record then stays where it was, as a game whose file is gone.
    async fn landing_of(&self, game: &Game, output: &str) -> Option<String> {
        let exts: Vec<String> = (self.deps.rom_extensions)(&game.platform_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e != ".")
            .collect();
        let listed = |path: &str| -> bool {
            let ext = extname(path).to_lowercase();
            !ext.is_empty() && exts.contains(&ext)
        };
        if listed(output) {
            return Some(output.to_string());
        }
        if !is_directory(output).await {
            return None;
        }
        if game.platform_id == "ps3" {
            return if ps3_folder_kind(output, Some(true)).await.is_some() {
                Some(output.to_string())
            } else {
                None
            };
        }
        let mut names = list_names(output).await;
        names.sort_by(|a, b| locale_compare(a, b));
        let mut files: Vec<String> = Vec::new();
        for name in names {
            if is_file(join(output, &name)).await {
                files.push(name);
            }
        }
        let executable =
            game_folder_executable_file(&game.platform_id).map(|file| file.to_string());
        let pick = match executable.filter(|file| !file.is_empty()) {
            Some(executable) => files.iter().find(|f| f.to_lowercase() == executable),
            None => files.iter().find(|f| listed(f)),
        };
        pick.map(|file| join(output, file))
    }

    /// The converted game's library record moves to its new file (`landing`: landing_of), when the ROM scan will know
    /// that file as the same game: in the game's folder or a folder in it.
    async fn carry_over(&self, game: &Game, landing: &str) -> anyhow::Result<()> {
        let rom_path = game.rom_path.as_deref().unwrap_or_default();
        // A folder game (Halo 3/default.xex) moves from beside its folder, the rest from beside their file.
        let base =
            dirname(&rom_game_folder(rom_path, game).unwrap_or_else(|| rom_path.to_string()));
        let rel = relative(&base, landing);
        if rel.is_empty() || rel.starts_with("..") || Path::new(&rel).is_absolute() {
            return Ok(());
        }
        let own = relative(&base, rom_path).split(['\\', '/']).count();
        let normalized = game.external_id.replace('\\', "/");
        let recorded: Vec<&str> = normalized.split('/').collect();
        if recorded.len() < own {
            return Ok(());
        }
        let external_id = recorded[..recorded.len() - own]
            .iter()
            .copied()
            .chain(rel.split(['\\', '/']))
            .collect::<Vec<&str>>()
            .join("/");
        let output = landing;
        let to_id = make_game_id(SourceId::Rom, &external_id, &game.platform_id);
        // The media folder moves only for a record that will move (not onto a game the scan already found).
        if to_id == game.id || self.deps.library.games().iter().any(|g| g.id == to_id) {
            return Ok(());
        }
        let media_url = self.deps.image_cache.move_game(&game.id, &to_id).await?;
        if self
            .deps
            .library
            .rekey_rom(&game.id, &external_id, output, Some(media_url))
            .is_some()
        {
            self.deps.log.info(format!(
                "Convert: {} moved to {}",
                game.title,
                basename(output)
            ));
        }
        Ok(())
    }

    /// Playlists beside the converted disc that named it now name its result (the playlist game keeps working).
    async fn update_playlists(&self, sources: &[String], output: &str) -> anyhow::Result<()> {
        let dir = dirname(output);
        let names: HashMap<String, String> = sources
            .iter()
            .map(|s| (basename(s).to_lowercase(), basename(output)))
            .collect();
        for name in list_names(&dir).await {
            if extname(&name).to_lowercase() != ".m3u" {
                continue;
            }
            let path = join(&dir, &name);
            if sources.iter().any(|s| same_path(s, &path)) {
                continue;
            }
            let Ok(bytes) = tokio::fs::read(&path).await else {
                continue;
            };
            let content = String::from_utf8_lossy(&bytes).into_owned();
            let listed: Vec<String> = m3u_files(&content, Path::new(&dir))
                .into_iter()
                .map(text)
                .collect();
            if !listed
                .iter()
                .any(|p| sources.iter().any(|s| same_path(s, p)))
            {
                continue;
            }
            // `text.split(/(\r?\n)/)`: the lines, each line break kept as it is.
            let mut next = String::with_capacity(content.len());
            let mut rest = content.as_str();
            loop {
                let (line, separator, after) = match rest.find('\n') {
                    Some(at) => {
                        let line_end = if at > 0 && rest.as_bytes()[at - 1] == b'\r' {
                            at - 1
                        } else {
                            at
                        };
                        (
                            &rest[..line_end],
                            &rest[line_end..=at],
                            Some(&rest[at + 1..]),
                        )
                    }
                    None => (rest, "", None),
                };
                match names.get(&js_trim(line).to_lowercase()) {
                    Some(replacement) => next.push_str(replacement),
                    None => next.push_str(line),
                }
                next.push_str(separator);
                match after {
                    Some(after) => rest = after,
                    None => break,
                }
            }
            if next != content {
                tokio::fs::write(&path, &next).await?;
                self.deps
                    .log
                    .info(format!("Convert: {name} now lists {}", basename(output)));
            }
        }
        Ok(())
    }

    /// Send the files of a converted image to the Recycle Bin; the names that could not go.
    async fn recycle(&self, sources: &[String], output: &str) -> Vec<String> {
        let mut kept = Vec::new();
        for source in sources {
            if same_path(source, output) {
                continue;
            }
            if let Err(err) = (self.deps.trash)(Path::new(source)).await {
                self.deps.log.warn(format!(
                    "Convert: {source} could not go to the Recycle Bin: {err}"
                ));
                kept.push(basename(source));
            }
        }
        kept
    }

    async fn run_step(
        &self,
        exe: &Path,
        inputs: &[String],
        target: &str,
        out_dir: &str,
        args: &[String],
        signal: &CancellationToken,
    ) -> anyhow::Result<StepResult> {
        tokio::fs::create_dir_all(out_dir).await?;
        let before: HashSet<String> = list_names(out_dir).await.into_iter().collect();
        let name = basename(inputs.first().map(String::as_str).unwrap_or_default());
        let lines = Arc::new(Mutex::new(StepLines::default()));
        let on_line: OnLine = {
            let lines = lines.clone();
            let log = self.deps.log.clone();
            Arc::new(move |line: &str| {
                log.debug(format!("converter: {line}"));
                let Some(v) = read_verdict(line) else {
                    return;
                };
                let verdict = Verdict {
                    state: v.state,
                    detail: v.detail,
                };
                let mut lines = lines.lock();
                lines.verdicts.insert(v.name.clone(), verdict.clone());
                if v.name == name {
                    if lines.verdict.is_none() {
                        lines.verdict = Some(verdict);
                    }
                } else {
                    lines.others += 1;
                }
            })
        };
        let mut command: Vec<String> = vec!["cli".to_string()];
        command.extend(inputs.iter().cloned());
        command.extend(
            ["--to", target, "-o", out_dir, "--flat", "--no-m3u"]
                .iter()
                .map(|s| s.to_string()),
        );
        command.extend(args.iter().cloned());
        let code = self.run(exe, command, on_line, signal).await?;
        let lines = std::mem::take(&mut *lines.lock());
        Ok(StepResult {
            verdict: lines.verdict,
            others: lines.others,
            code,
            before,
            verdicts: lines.verdicts,
        })
    }

    /// One input through every step; the item is updated as it goes. Resolves to the result, when there is one.
    async fn convert_one(
        self: &Arc<Self>,
        item: &Item,
        direction: &ConvertDirection,
        to: &ConvertFormat,
        args: &[String],
        exe: &Path,
        signal: &CancellationToken,
    ) -> anyhow::Result<Option<String>> {
        match direction.built_in {
            Some(ConvertBuiltIn::Ps4pkg) => return Ok(self.unpack_one(item, signal).await),
            Some(ConvertBuiltIn::Ps5pkg) => return Ok(self.ps5_one(item, signal).await),
            Some(ConvertBuiltIn::Xbox) => {
                // PORT-NOTE: the original passed steps[0] on as it was (`as XboxCommand`); a step that names no
                // helper command is refused here instead of being handed to the helper.
                let command: XboxCommand = direction
                    .steps
                    .first()
                    .map(String::as_str)
                    .unwrap_or_default()
                    .parse()?;
                return Ok(self.xbox_one(item, command, signal).await);
            }
            None => {}
        }
        if direction.god_package == Some(true) {
            return self.god_one(item, direction, to, args, exe, signal).await;
        }
        let path = item.lock().path.clone();
        if to.exts.iter().any(|ext| ext == ".chd") && ps3_disc_encrypted(&path).await {
            settle(
                item,
                ConvertItemState::Failed,
                Some(t("mainConvert.detail.ps3Encrypted")),
            );
            return Ok(None);
        }
        let final_dir = dirname(&path);
        self.steps_one(item, direction, to, args, exe, signal, &final_dir)
            .await
    }

    /// Games on Demand → ISO: each package in the picked folder (one per disc) becomes a disc image beside that
    /// folder. The packages are kept (the direction is unverified).
    async fn god_one(
        self: &Arc<Self>,
        item: &Item,
        direction: &ConvertDirection,
        to: &ConvertFormat,
        args: &[String],
        exe: &Path,
        signal: &CancellationToken,
    ) -> anyhow::Result<Option<String>> {
        let path = item.lock().path.clone();
        let packages = god_packages_in(Path::new(&path), None).await;
        if packages.is_empty() {
            settle(
                item,
                ConvertItemState::Failed,
                Some(t("mainConvert.detail.noGod")),
            );
            return Ok(None);
        }
        if god_games(&packages) > 1 {
            settle(
                item,
                ConvertItemState::Failed,
                Some(t("mainConvert.detail.severalGames")),
            );
            return Ok(None);
        }
        let mut made: Vec<String> = Vec::new();
        let mut first: Option<String> = None;
        for pkg in &packages {
            let disc = new_item(&text(pkg), ConvertItemState::Running);
            let output = self
                .steps_one(&disc, direction, to, args, exe, signal, &dirname(&path))
                .await?;
            let Some(output) = output else {
                let disc = disc.lock().clone();
                let mut it = item.lock();
                it.state = disc.state;
                it.detail = if made.is_empty() {
                    disc.detail
                } else {
                    Some(t_main(
                        "mainConvert.detail.made",
                        Some(&translate_vars! {
                            "detail" => disc
                                .detail
                                .unwrap_or_else(|| t("mainConvert.detail.discNotConverted")),
                            "files" => made.join(", "),
                        }),
                    ))
                };
                return Ok(None);
            };
            if first.is_none() {
                first = Some(output.clone());
            }
            made.push(basename(&output));
        }
        item.lock().detail = Some(format!("→ {}", made.join(", ")));
        Ok(first)
    }

    /// The converter's steps for one input; the last step's result goes to `final_dir`.
    #[allow(clippy::too_many_arguments)]
    async fn steps_one(
        self: &Arc<Self>,
        item: &Item,
        direction: &ConvertDirection,
        to: &ConvertFormat,
        args: &[String],
        exe: &Path,
        signal: &CancellationToken,
        final_dir: &str,
    ) -> anyhow::Result<Option<String>> {
        // `Math.random().toString(36).slice(2, 8)`.
        let suffix: String = {
            use rand::Rng;
            const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
            let mut rng = rand::thread_rng();
            (0..6)
                .map(|_| DIGITS[rng.gen_range(0..DIGITS.len())] as char)
                .collect()
        };
        let work = join(
            &text(&self.deps.work_dir),
            &format!("{}-{suffix}", now_ms()),
        );
        let result = self
            .steps_through(item, direction, to, args, exe, signal, final_dir, &work)
            .await;
        // finally
        let _ = remove_all(&work).await;
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn steps_through(
        self: &Arc<Self>,
        item: &Item,
        direction: &ConvertDirection,
        to: &ConvertFormat,
        args: &[String],
        exe: &Path,
        signal: &CancellationToken,
        final_dir: &str,
        work: &str,
    ) -> anyhow::Result<Option<String>> {
        let mut input = item.lock().path.clone();
        let count = direction.steps.len();
        for (index, step) in direction.steps.iter().enumerate() {
            let last = index == count - 1;
            let out_dir = if last { final_dir } else { work };
            let mut result: Option<StepResult> = None;
            for target in alternatives(step) {
                let step_result = self
                    .run_step(exe, &[input.clone()], target, out_dir, args, signal)
                    .await?;
                let settled = signal.is_cancelled()
                    || !step_result.verdict.as_ref().is_some_and(refused_target);
                result = Some(step_result);
                if settled {
                    break;
                }
            }
            let Some(StepResult {
                verdict,
                others,
                code,
                before,
                ..
            }) = result
            else {
                // A step that names no target: nothing ran (the original failed on its missing result here).
                bail!("the conversion's step names no target");
            };
            if signal.is_cancelled() {
                remove_new(out_dir, &before).await;
                settle(item, ConvertItemState::Stopped, None);
                return Ok(None);
            }
            if verdict.is_none() && others > 0 {
                // A folder that holds other games (or loose images): what was made of them is taken away again.
                remove_new(out_dir, &before).await;
                settle(
                    item,
                    ConvertItemState::Failed,
                    Some(t("mainConvert.detail.notOneGame")),
                );
                return Ok(None);
            }
            let verdict = match verdict {
                Some(verdict) if verdict.state == ConvertItemState::Done => verdict,
                other => {
                    let skipped = other
                        .as_ref()
                        .is_some_and(|v| v.state == ConvertItemState::Skipped);
                    let detail = other
                        .map(|v| v.detail)
                        .filter(|d| !d.is_empty())
                        .unwrap_or_else(|| {
                            if skipped {
                                t("mainConvert.detail.alreadyConverted")
                            } else {
                                t_main(
                                    "mainConvert.detail.converterStopped",
                                    Some(&translate_vars! { "code" => exit_code(code) }),
                                )
                            }
                        });
                    let mut it = item.lock();
                    it.state = if skipped {
                        ConvertItemState::Skipped
                    } else {
                        ConvertItemState::Failed
                    };
                    // `detail = verdict?.detail || …`: always set.
                    it.detail = Some(detail);
                    return Ok(None);
                }
            };
            let made: Vec<String> = list_names(out_dir)
                .await
                .into_iter()
                .filter(|n| !before.contains(n) && !n.ends_with(".part") && !n.ends_with(".tmp"))
                .collect();
            let output = if last {
                primary_output(out_dir, &made, to).await?.map(text)
            } else {
                made.first().map(|name| join(out_dir, name))
            };
            let Some(output) = output else {
                settle(
                    item,
                    ConvertItemState::Failed,
                    Some(t("mainConvert.detail.resultMissing")),
                );
                return Ok(None);
            };
            item.lock().detail = Some(verdict.detail);
            if last {
                return Ok(Some(output));
            }
            input = output;
        }
        Ok(None)
    }

    /// A PS4 package unpacked by PlayOut itself into a game folder of its name next to it (as PS4PKGTool's Full
    /// Extract). A folder already there is left alone (skipped); a stopped or failed unpack leaves nothing.
    async fn unpack_one(
        self: &Arc<Self>,
        item: &Item,
        signal: &CancellationToken,
    ) -> Option<String> {
        let path = item.lock().path.clone();
        let out = join(&dirname(&path), &stem(&path));
        if exists(&out).await {
            settle(
                item,
                ConvertItemState::Skipped,
                Some(t_main(
                    "mainConvert.detail.alreadyUnpacked",
                    Some(&translate_vars! { "file" => basename(&out) }),
                )),
            );
            return None;
        }
        item.lock().progress = Some(0.0);
        let last_emit = Arc::new(Mutex::new(0_i64));
        let on_progress: Arc<dyn Fn(UnpackProgress) + Send + Sync> = {
            let item = item.clone();
            let this = self.clone();
            Arc::new(move |p: UnpackProgress| {
                let done = p.done as f64;
                let total = p.total as f64;
                item.lock().progress = Some(if total != 0.0 { done / total } else { 0.0 });
                let now = now_ms();
                let due = {
                    let mut last = last_emit.lock();
                    if now - *last >= 500 {
                        *last = now;
                        true
                    } else {
                        false
                    }
                };
                if due {
                    this.emit();
                }
            })
        };
        let result = self
            .unpack_ps4(
                &path,
                &out,
                UnpackOptions {
                    signal: Some(signal.clone()),
                    on_progress: Some(on_progress),
                },
            )
            .await;
        // finally
        item.lock().progress = None;
        match result {
            Ok(result) => {
                item.lock().detail = Some(t_main(
                    "mainConvert.detail.doneFiles",
                    Some(&translate_vars! { "file" => basename(&out), "files" => result.files }),
                ));
                self.deps.log.info(format!(
                    "Convert: {} unpacked ({}, {} files)",
                    basename(&path),
                    result.header.content_id,
                    result.files
                ));
                Some(out)
            }
            Err(err) => {
                // The unpacker leaves nothing behind (it writes into a hidden folder it removes); a folder named like
                // the result that appeared meanwhile is not ours to remove.
                if signal.is_cancelled() {
                    settle(item, ConvertItemState::Stopped, None);
                    return None;
                }
                let known = err.downcast_ref::<PkgError>().is_some();
                settle(
                    item,
                    ConvertItemState::Failed,
                    Some(if known {
                        err.to_string()
                    } else {
                        t_main(
                            "mainConvert.detail.couldNotUnpack",
                            Some(&translate_vars! { "error" => err.to_string() }),
                        )
                    }),
                );
                if !known {
                    self.deps
                        .log
                        .warn_with(format!("Convert: {path} not unpacked"), &err);
                }
                None
            }
        }
    }

    /// A PS5 package unpacked by PlayOut's PS5 package helper (PS5PKGTool's extraction) into a game folder of its name
    /// next to it. A folder already there is left alone (skipped). The helper writes into a staging folder beside the
    /// result (`<name>.extracting.<id>`) and moves it into place only when every file is written; a stop kills it, so
    /// the staging folders this run left are removed here (never one that was there before).
    async fn ps5_one(self: &Arc<Self>, item: &Item, signal: &CancellationToken) -> Option<String> {
        let exe = self.deps.ps5_helper.clone().unwrap_or_default();
        if exe.as_os_str().is_empty() || !helper_present(&exe).await {
            settle(
                item,
                ConvertItemState::Failed,
                Some(t("mainConvert.detail.ps5HelperMissing")),
            );
            return None;
        }
        let path = item.lock().path.clone();
        let dir = dirname(&path);
        let out = join(&dir, &stem(&path));
        if exists(&out).await {
            settle(
                item,
                ConvertItemState::Skipped,
                Some(t_main(
                    "mainConvert.detail.alreadyUnpacked",
                    Some(&translate_vars! { "file" => basename(&out) }),
                )),
            );
            return None;
        }
        let prefix = format!("{}.extracting.", basename(&out).to_lowercase());
        let staging = |names: Vec<String>| -> Vec<String> {
            names
                .into_iter()
                .filter(|n| n.to_lowercase().starts_with(&prefix))
                .collect()
        };
        let before: HashSet<String> = staging(list_names(&dir).await).into_iter().collect();
        {
            let mut it = item.lock();
            it.progress = Some(0.0);
            it.detail = Some(t("mainConvert.detail.readingPackage"));
        }
        self.emit();
        let lines = Arc::new(Mutex::new(HelperLines::default()));
        let on_line: OnLine = {
            let lines = lines.clone();
            let item = item.clone();
            let this = self.clone();
            Arc::new(move |line: &str| {
                let Some(parsed) = helper_json(line) else {
                    this.deps.log.debug(format!("ps5pkg: {line}"));
                    return;
                };
                match parsed.get("type").and_then(Value::as_str) {
                    Some("error") => {
                        lines.lock().failure = parsed
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                    }
                    Some("done") => lines.lock().done = Some(parsed),
                    _ => {
                        if parsed.get("phase").and_then(Value::as_str) == Some("reading") {
                            return;
                        }
                        let done = parsed.get("done").and_then(Value::as_f64);
                        let total = parsed.get("total").and_then(Value::as_f64);
                        if let (Some(done), Some(total)) = (done, total) {
                            if total > 0.0 {
                                let mut it = item.lock();
                                it.progress = Some((done / total).min(1.0));
                                it.detail = Some(t("mainConvert.detail.writingFiles"));
                            }
                        }
                        let due = lines.lock().emit_due();
                        if due {
                            this.emit();
                        }
                    }
                }
            })
        };
        let ran = self
            .run_helper(
                &exe,
                vec!["extract".to_string(), path.clone(), out.clone()],
                on_line,
                signal,
            )
            .await;
        // finally
        item.lock().progress = None;
        let (result, mut failure) = {
            let mut lines = lines.lock();
            (lines.done.take(), lines.failure.take())
        };
        let code = match ran {
            Ok(code) => code,
            Err(err) => {
                failure = Some(t_main(
                    "mainConvert.detail.ps5HelperNoStart",
                    Some(&translate_vars! { "error" => err.to_string() }),
                ));
                -1
            }
        };
        // The folder was not there before this run (checked above), and the helper only moves it into place once
        // every file is written: its being there means this run finished, even when a stop came in just after the
        // move (before or after the done line). It is then kept, and the game rescanned.
        if is_directory(&out).await {
            let files = result
                .as_ref()
                .and_then(|r| r.get("files"))
                .and_then(Value::as_f64);
            item.lock().detail = Some(match files {
                Some(files) => t_main(
                    "mainConvert.detail.doneFiles",
                    Some(&translate_vars! { "file" => basename(&out), "files" => files }),
                ),
                None => format!("→ {}", basename(&out)),
            });
            self.deps.log.info(format!(
                "Convert: {} unpacked by the PS5 package helper ({} files)",
                basename(&path),
                files.map_or_else(|| "?".to_string(), |f| f.to_string())
            ));
            return Some(out);
        }
        // Stopped (killed) or failed: the staging folders this run made go. The helper moves its result into place
        // only once every file is written, so there is no half result to remove.
        for name in staging(list_names(&dir).await) {
            if !before.contains(&name) {
                let _ = remove_all(join(&dir, &name)).await;
            }
        }
        if signal.is_cancelled() {
            let mut it = item.lock();
            it.state = ConvertItemState::Stopped;
            it.detail = None;
            return None;
        }
        // `!failure`: an error line without words is told to the log as well.
        let said = failure.as_deref().is_some_and(|f| !f.is_empty());
        {
            let mut it = item.lock();
            it.state = ConvertItemState::Failed;
            it.detail = Some(failure.unwrap_or_else(|| {
                t_main(
                    "mainConvert.detail.ps5HelperStopped",
                    Some(&translate_vars! { "code" => exit_code(code) }),
                )
            }));
        }
        if !said {
            self.deps.log.warn(format!(
                "Convert: {path} not unpacked (PS5 helper exit {})",
                exit_code(code)
            ));
        }
        None
    }

    /// An Xbox / Xbox 360 image (or game folder) through PlayOut's Xbox helper. Its result goes next to the original
    /// under the original's name; a result already there is left alone (skipped). The helper writes under a
    /// `.playout-partial` name and renames only once every file is verified, so exit 0 with its `done` line naming the
    /// result is the one success; a stopped or failed run leaves nothing (its partial names are removed here).
    async fn xbox_one(
        self: &Arc<Self>,
        item: &Item,
        command: XboxCommand,
        signal: &CancellationToken,
    ) -> Option<String> {
        let exe = self.deps.xbox_helper.clone().unwrap_or_default();
        if exe.as_os_str().is_empty() || !helper_present(&exe).await {
            settle(
                item,
                ConvertItemState::Failed,
                Some(t("mainConvert.detail.xboxHelperMissing")),
            );
            return None;
        }
        let path = item.lock().path.clone();
        let folder = is_directory(&path).await;
        // Normalized, as Node's `join` made it: the helper reports its result's full path, compared with this one.
        let out = text(lexical_normalize(helper_output(
            command,
            Path::new(&path),
            Some(folder),
        )));
        if exists(&out).await {
            settle(
                item,
                ConvertItemState::Skipped,
                Some(t_main(
                    "mainConvert.detail.alreadyConvertedThere",
                    Some(&translate_vars! { "file" => basename(&out) }),
                )),
            );
            return None;
        }
        let dir = dirname(&out);
        let before: HashSet<String> = list_names(&dir).await.into_iter().collect();
        item.lock().progress = Some(0.0);
        let lines = Arc::new(Mutex::new(HelperLines::default()));
        let on_line: OnLine = {
            let lines = lines.clone();
            let item = item.clone();
            let this = self.clone();
            Arc::new(move |line: &str| {
                let Some(parsed) = helper_json(line) else {
                    this.deps.log.debug(format!("xbox helper: {line}"));
                    return;
                };
                match parsed.get("type").and_then(Value::as_str) {
                    Some("done") => lines.lock().done = Some(parsed),
                    Some("error") => {
                        lines.lock().failure = parsed
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                    }
                    _ => {
                        // The helper's overall percent across its phases (trim, verify, chd, verify); an older
                        // helper's phase percent as the work, then its check: 80 / 20. Never backwards within the
                        // item.
                        let fraction = |n: f64| -> f64 { n.clamp(0.0, 100.0) / 100.0 };
                        // PORT-NOTE: a progress line without a percent counts as 0 (the original's arithmetic gave
                        // NaN there).
                        let p =
                            fraction(parsed.get("percent").and_then(Value::as_f64).unwrap_or(0.0));
                        let next = match parsed.get("overall").and_then(Value::as_f64) {
                            Some(overall) => fraction(overall),
                            None if parsed.get("phase").and_then(Value::as_str)
                                == Some("verify") =>
                            {
                                0.8 + p * 0.2
                            }
                            None => p * 0.8,
                        };
                        {
                            let mut it = item.lock();
                            it.progress = Some(it.progress.unwrap_or(0.0).max(next));
                        }
                        let due = lines.lock().emit_due();
                        if due {
                            this.emit();
                        }
                    }
                }
            })
        };
        let ran = self
            .run_helper(
                &exe,
                vec![command.as_str().to_string(), path.clone(), out.clone()],
                on_line,
                signal,
            )
            .await;
        // finally
        item.lock().progress = None;
        let (result, mut failure) = {
            let mut lines = lines.lock();
            (lines.done.take(), lines.failure.take())
        };
        let code = match ran {
            Ok(code) => code,
            Err(err) => {
                failure = Some(t_main(
                    "mainConvert.detail.xboxHelperNoStart",
                    Some(&translate_vars! { "error" => err.to_string() }),
                ));
                -1
            }
        };
        // Whatever the helper left unfinished (killed, failed, or a CHD's temporary trimmed source) goes.
        for name in list_names(&dir).await {
            if !before.contains(&name) && name.to_lowercase().contains(PARTIAL_MARKER) {
                let _ = remove_all(join(&dir, &name)).await;
            }
        }
        let reported: Option<String> = result
            .as_ref()
            .and_then(|r| r.get("output"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if signal.is_cancelled() {
            // Stopped: a result this run renamed into place just before the stop goes too (the original is
            // untouched). Only that one: anything else at `out` (put there by someone else meanwhile, which the
            // helper refuses to replace) stays; this run's unfinished files went with the leftovers above.
            if !before.contains(&basename(&out))
                && made_by_this_run(code, reported.as_deref(), &out, result.as_ref()).await
            {
                let _ = remove_all(&out).await;
            }
            settle(item, ConvertItemState::Stopped, None);
            return None;
        }
        let skipped: Option<String> = result
            .as_ref()
            .and_then(|r| r.get("skipped"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let (0, Some(skipped)) = (code, skipped) {
            settle(
                item,
                ConvertItemState::Skipped,
                Some(if skipped == "already optimized" {
                    t("mainConvert.detail.alreadyTrimmed")
                } else {
                    skipped
                }),
            );
            return None;
        }
        let named = reported
            .as_deref()
            .is_some_and(|r| !r.is_empty() && same_path(r, &out));
        if code != 0 || !named || !exists(&out).await {
            settle(
                item,
                ConvertItemState::Failed,
                Some(failure.unwrap_or_else(|| {
                    if code == 0 {
                        t("mainConvert.detail.xboxResultMissing")
                    } else {
                        t_main(
                            "mainConvert.detail.xboxHelperStopped",
                            Some(&translate_vars! { "code" => exit_code(code) }),
                        )
                    }
                })),
            );
            return None;
        }
        let renamed = result
            .as_ref()
            .and_then(|r| r.get("renamed"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        item.lock().detail = Some(t_main(
            "mainConvert.detail.verified",
            Some(&translate_vars! { "file" => basename(&out) }),
        ));
        // Files whose names Windows cannot hold were extracted under other names: the image stays the faithful copy.
        if renamed > 0.0 {
            self.state.lock().keep_original.insert(
                item_key(item),
                t_main(
                    "mainConvert.detail.renamedKept",
                    Some(&translate_vars! { "count" => renamed }),
                ),
            );
        }
        self.deps.log.info(format!(
            "Convert: {} → {} (Xbox helper {})",
            basename(&path),
            basename(&out),
            command.as_str()
        ));
        Some(out)
    }

    /// Why the original stays even though the result was made, or `None` when it may go.
    fn keep_reason(&self, direction: &ConvertDirection, detail: Option<&str>) -> Option<String> {
        if matches!(
            direction.built_in,
            Some(ConvertBuiltIn::Ps4pkg | ConvertBuiltIn::Ps5pkg)
        ) {
            return Some(t("mainConvert.detail.packageKept"));
        }
        if direction.unverified == Some(true) {
            return Some(t("mainConvert.detail.unverifiedKept"));
        }
        if detail.is_some_and(|d| !d.is_empty() && partly_existing(d)) {
            return Some(t("mainConvert.detail.partlyKept"));
        }
        None
    }

    async fn run_each(
        self: &Arc<Self>,
        direction: &ConvertDirection,
        to: &ConvertFormat,
        exe: &Path,
        args: &[String],
        signal: &CancellationToken,
    ) -> usize {
        let mut converted = 0;
        for item in self.items() {
            if signal.is_cancelled() {
                let mut it = item.lock();
                if it.state == ConvertItemState::Queued {
                    it.state = ConvertItemState::Stopped;
                }
                continue;
            }
            item.lock().state = ConvertItemState::Running;
            self.emit();
            let done = self
                .each_one(&item, direction, to, exe, args, signal, &mut converted)
                .await;
            if let Err(err) = done {
                settle(&item, ConvertItemState::Failed, Some(err.to_string()));
            }
            self.emit();
        }
        converted
    }

    /// One item of run_each: converted, then its original recycled and its library record moved.
    #[allow(clippy::too_many_arguments)]
    async fn each_one(
        self: &Arc<Self>,
        item: &Item,
        direction: &ConvertDirection,
        to: &ConvertFormat,
        exe: &Path,
        args: &[String],
        signal: &CancellationToken,
        converted: &mut usize,
    ) -> anyhow::Result<()> {
        let path = item.lock().path.clone();
        let sources: Vec<String> = source_files(Path::new(&path))
            .await?
            .into_iter()
            .map(text)
            .collect();
        let game = self.game_of(&sources);
        let Some(output) = self
            .convert_one(item, direction, to, args, exe, signal)
            .await?
        else {
            return Ok(());
        };
        let detail = {
            let mut it = item.lock();
            it.state = ConvertItemState::Done;
            it.output = Some(output.clone());
            it.detail.clone()
        };
        *converted += 1;
        let kept_original = self
            .state
            .lock()
            .keep_original
            .get(&item_key(item))
            .cloned();
        let keep = kept_original
            .or_else(|| self.keep_reason(direction, detail.as_deref()))
            .or_else(|| in_dev_hdd0(&path).then(|| t("mainConvert.detail.ps3InstalledKept")));
        if let Some(keep) = keep {
            item.lock().detail = Some(
                format!("{} ({keep})", detail.unwrap_or_default())
                    .trim()
                    .to_string(),
            );
            return Ok(());
        }
        let kept = self.recycle(&sources, &output).await;
        if !kept.is_empty() {
            item.lock().detail = Some(
                t_main(
                    "mainConvert.detail.kept",
                    Some(&translate_vars! {
                        "detail" => detail.unwrap_or_default(),
                        "files" => kept.join(", "),
                    }),
                )
                .trim()
                .to_string(),
            );
            return Ok(());
        }
        // A result with the original's extension ("Game (trimmed).nds") takes the original's name now it is free.
        let final_output = if direction.keep_name == Some(true) {
            text(take_name(&output, &path).await)
        } else {
            output.clone()
        };
        if final_output != output {
            let mut it = item.lock();
            it.output = Some(final_output.clone());
            it.detail = Some(format!("→ {}", basename(&final_output)));
        }
        // Where the game's library record goes (the result, or the game file in an extracted folder).
        let game = game.filter(|g| g.rom_path.as_deref().is_some_and(|p| !p.is_empty()));
        let landing = match &game {
            Some(game) => self.landing_of(game, &final_output).await,
            None => None,
        };
        let current = item.lock().output.clone().unwrap_or_else(|| output.clone());
        if let Err(err) = self.update_playlists(&sources, &current).await {
            self.deps
                .log
                .warn(format!("Convert: playlists not updated: {err}"));
        }
        if let (Some(game), Some(landing)) = (&game, &landing) {
            if let Err(err) = self.carry_over(game, landing).await {
                self.deps.log.warn(format!(
                    "Convert: {}'s library record did not move: {err}",
                    game.title
                ));
            }
        }
        Ok(())
    }

    /// Every picked file in one converter run (a game's packages with its updates and extra content, combined). The
    /// converter names its verdicts after the first file of each game; the files it combined into one share it.
    async fn run_together(
        self: &Arc<Self>,
        direction: &ConvertDirection,
        to: &ConvertFormat,
        exe: &Path,
        args: &[String],
        signal: &CancellationToken,
    ) -> anyhow::Result<usize> {
        let items = self.items();
        for item in &items {
            item.lock().state = ConvertItemState::Running;
        }
        self.emit();
        let dirs: IndexSet<String> = items.iter().map(|i| dirname(&i.lock().path)).collect();
        let mut before: Vec<(String, HashSet<String>)> = Vec::new();
        for dir in &dirs {
            before.push((dir.clone(), list_names(dir).await.into_iter().collect()));
        }
        let first_dir = dirs
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("nothing to convert"))?;
        let target = direction
            .steps
            .first()
            .and_then(|step| alternatives(step).first().copied())
            .ok_or_else(|| anyhow!("the conversion's step names no target"))?;
        let inputs: Vec<String> = items.iter().map(|i| i.lock().path.clone()).collect();
        let (code, verdicts) = match self
            .run_step(exe, &inputs, target, &first_dir, args, signal)
            .await
        {
            Ok(step) => (step.code, step.verdicts),
            Err(err) => {
                for item in &items {
                    settle(item, ConvertItemState::Failed, Some(err.to_string()));
                }
                return Ok(0);
            }
        };
        // The result goes next to the first file; its folder's snapshot was taken by run_step.
        if signal.is_cancelled() {
            for (dir, names) in &before {
                remove_new(dir, names).await;
            }
            for item in &items {
                item.lock().state = ConvertItemState::Stopped;
            }
            return Ok(0);
        }
        let clean = code == 0
            && !verdicts.is_empty()
            && verdicts.values().all(|v| v.state == ConvertItemState::Done);
        let first_before = before
            .first()
            .map(|(_, names)| names.clone())
            .unwrap_or_default();
        let made: Vec<String> = list_names(&first_dir)
            .await
            .into_iter()
            .filter(|n| !first_before.contains(n))
            .collect();
        let output = primary_output(&first_dir, &made, to).await?.map(text);
        let mut converted = 0;
        for item in &items {
            let mut it = item.lock();
            match verdicts.get(&basename(&it.path)) {
                Some(own) => {
                    it.state = own.state;
                    it.detail = Some(own.detail.clone());
                }
                None if clean => {
                    it.state = ConvertItemState::Done;
                    it.detail = Some(t("mainConvert.detail.combined"));
                }
                None => {
                    it.state = ConvertItemState::Failed;
                    it.detail = Some(t_main(
                        "mainConvert.detail.notConverted",
                        Some(&translate_vars! { "code" => exit_code(code) }),
                    ));
                }
            }
            if it.state == ConvertItemState::Done {
                converted += 1;
                if let Some(output) = &output {
                    it.output = Some(output.clone());
                }
            }
        }
        // The packages go only when everything was made and checked: one bad update keeps them all.
        let details = verdicts
            .values()
            .map(|v| v.detail.as_str())
            .collect::<Vec<&str>>()
            .join(" ");
        if let (true, Some(output)) = (clean, &output) {
            if self.keep_reason(direction, Some(&details)).is_none() {
                for item in &items {
                    let path = item.lock().path.clone();
                    let sources: Vec<String> = source_files(Path::new(&path))
                        .await?
                        .into_iter()
                        .map(text)
                        .collect();
                    let kept = self.recycle(&sources, output).await;
                    if !kept.is_empty() {
                        let mut it = item.lock();
                        it.detail = Some(
                            t_main(
                                "mainConvert.detail.kept",
                                Some(&translate_vars! {
                                    "detail" => it.detail.clone().unwrap_or_default(),
                                    "files" => kept.join(", "),
                                }),
                            )
                            .trim()
                            .to_string(),
                        );
                    }
                }
            }
        }
        Ok(converted)
    }

    async fn run_all(
        self: &Arc<Self>,
        request: &ConvertRequest,
        exe: &Path,
        args: &[String],
        signal: &CancellationToken,
    ) -> anyhow::Result<()> {
        let formats = self.resolve_direction(&ConvertDirectionRequest::from(request))?;
        let (to, direction) = (formats.to, formats.direction);
        let converted = if direction.together == Some(true) && self.items().len() > 1 {
            self.run_together(direction, to, exe, args, signal).await?
        } else {
            self.run_each(direction, to, exe, args, signal).await
        };
        if converted > 0 {
            if let Err(err) = crate::main_process::caught((self.deps.rescan_roms)()).await {
                self.deps.log.warn(format!("Convert: rescan failed: {err}"));
            }
        }
        Ok(())
    }

    async fn validate(
        &self,
        request: &ConvertRequest,
    ) -> anyhow::Result<(Vec<String>, ConvertTools)> {
        let direction_request = ConvertDirectionRequest::from(request);
        let from = self.resolve_direction(&direction_request)?.from;
        let paths: Vec<String> = request
            .paths
            .iter()
            .cloned()
            .collect::<IndexSet<String>>()
            .into_iter()
            .collect();
        if paths.is_empty() {
            bail!(t("mainConvert.chooseFiles"));
        }
        for path in &paths {
            let folder = is_directory(path).await;
            let wrong = if from.is_folder() {
                !folder
            } else {
                folder || !from.exts.contains(&extname(path).to_lowercase())
            };
            if wrong {
                // The code lets Trim Games tell a refusal about one file from one about the run, in any language.
                let message = if from.is_folder() {
                    t_main(
                        "mainConvert.notFolder",
                        Some(&translate_vars! { "file" => basename(path) }),
                    )
                } else {
                    t_main(
                        "mainConvert.notFormat",
                        Some(&translate_vars! {
                            "file" => basename(path),
                            "format" => from.label.clone(),
                        }),
                    )
                };
                return Err(ConvertError::Path(message).into());
            }
        }
        let (tools, missing) = self.tools_for(&direction_request).await?;
        if let Some(blocking) = missing.iter().find(|m| m.blocking) {
            bail!(t_main(
                "mainConvert.blockingPlace",
                Some(&translate_vars! {
                    "message" => blocking.message.clone(),
                    "place" => blocking.place.clone(),
                }),
            ));
        }
        Ok((paths, tools))
    }

    /// The run itself, from the converter's download to the last item; it ends with the status told once more.
    async fn run_task(
        self: Arc<Self>,
        request: ConvertRequest,
        tools: ConvertTools,
        built_in: Option<ConvertBuiltIn>,
        own: CancellationToken,
    ) {
        let ran: anyhow::Result<()> = crate::main_process::caught(async {
            if built_in.is_some() {
                return self.run_all(&request, Path::new(""), &[], &own).await;
            }
            // Downloaded at first use, and updated when it is older than the conversions need (the Convert tab's
            // status may have read an older one already). An update that could not download leaves the older one for
            // this run only: it is tried again at the next.
            let (mut exe, outdated) = {
                let s = self.state.lock();
                (
                    s.tool.as_ref().map(|tool| tool.exe.clone()),
                    !s.tool
                        .as_ref()
                        .is_some_and(|tool| version_at_least(&tool.version, MIN_CONVERTER_VERSION)),
                )
            };
            if outdated {
                self.state.lock().downloading = Some(ConvertDownloading { fraction: None });
                self.emit();
                let got = self.ensure().await;
                // finally
                self.state.lock().downloading = None;
                let got = got?;
                exe = Some(got.exe.clone());
                let mut s = self.state.lock();
                s.tool = Some(if version_at_least(&got.version, MIN_CONVERTER_VERSION) {
                    got
                } else {
                    s.tool.take().unwrap_or(got)
                });
            }
            if own.is_cancelled() {
                for item in self.items() {
                    item.lock().state = ConvertItemState::Stopped;
                }
                Ok(())
            } else {
                self.run_all(&request, &exe.unwrap_or_default(), &tool_args(&tools), &own)
                    .await
            }
        })
        .await;
        if let Err(err) = ran {
            self.state.lock().error = Some(t_main(
                "mainConvert.couldNotRun",
                Some(&translate_vars! { "error" => err.to_string() }),
            ));
            self.deps.log.error_with("Convert run failed", &err);
            for item in self.items() {
                let mut it = item.lock();
                if matches!(
                    it.state,
                    ConvertItemState::Queued | ConvertItemState::Running
                ) {
                    it.state = ConvertItemState::Failed;
                }
            }
        }
        // finally
        {
            let mut s = self.state.lock();
            s.running = false;
            s.controller = None;
            s.task = None;
        }
        self.emit();
    }
}

/// A path in a PS3 hard drive: RPCS3's own, where what it installed must stay.
fn in_dev_hdd0(path: &str) -> bool {
    path.split(['\\', '/'])
        .any(|part| part.eq_ignore_ascii_case("dev_hdd0"))
}

/// Settings › Convert's runs (see the module's comment).
#[derive(Clone)]
pub struct ConvertService {
    inner: Arc<Inner>,
}

pub fn create_convert_service(deps: ConvertServiceDeps) -> ConvertService {
    ConvertService {
        inner: Arc::new(Inner {
            deps,
            state: Mutex::new(State::default()),
        }),
    }
}

impl ConvertService {
    pub async fn status(&self) -> ConvertStatus {
        let known = self.inner.state.lock().tool.is_some();
        if !known {
            let found = installed_converter(&self.inner.deps.tool_root).await;
            let mut s = self.inner.state.lock();
            if s.tool.is_none() {
                s.tool = found;
            }
        }
        self.inner.snapshot()
    }

    /// What the direction needs that this PC lacks (keys, emulators), each with where it goes.
    pub async fn check(
        &self,
        request: &ConvertDirectionRequest,
    ) -> anyhow::Result<Vec<ConvertMissing>> {
        Ok(self.inner.tools_for(request).await?.1)
    }

    /// The folder a missing key goes in, made when it is not there yet.
    pub async fn place_folder(&self, need: ConvertNeed) -> anyhow::Result<PathBuf> {
        let place = need_place(need, &(self.inner.deps.emulation_dir)());
        let folder = PathBuf::from(dirname(&text(&place)));
        tokio::fs::create_dir_all(&folder).await?;
        Ok(folder)
    }

    /// Start converting (progress on 'convert:progress'); rejects while a run is going or when something blocks it
    /// (with a [`ConvertError`] for a run already going, and for a path that is not of the direction's format).
    ///
    /// The run goes as far as its first wait before this returns, as calling the original's async function did: the
    /// status returned already shows the first item running (or the converter's download).
    pub async fn start(&self, request: ConvertRequest) -> anyhow::Result<ConvertStatus> {
        let inner = &self.inner;
        // Made before the checks are awaited: a stop (or PlayOut closing) arriving meanwhile is not lost.
        let own = CancellationToken::new();
        {
            // Taken before anything is awaited: a second press arriving meanwhile is refused, not run beside this
            // one.
            let mut s = inner.state.lock();
            if s.closed {
                bail!(t("mainConvert.closing"));
            }
            if s.running {
                return Err(ConvertError::Busy(t("mainConvert.alreadyRunning")).into());
            }
            s.running = true;
            s.controller = Some(own.clone());
        }
        let checked = match inner.validate(&request).await {
            Ok(checked) => inner
                .resolve_direction(&ConvertDirectionRequest::from(&request))
                .map(|formats| (checked, formats.direction.built_in)),
            Err(err) => Err(err),
        };
        let ((paths, tools), built_in) = match checked {
            Ok(checked) => checked,
            Err(err) => {
                let mut s = inner.state.lock();
                s.running = false;
                s.controller = None;
                return Err(err);
            }
        };
        let (finished, wait) = tokio::sync::oneshot::channel::<()>();
        let task: Shared<BoxFuture<'static, ()>> = async move {
            let _ = wait.await;
        }
        .boxed()
        .shared();
        let stopped = {
            let mut s = inner.state.lock();
            s.error = None;
            s.keep_original.clear();
            let stopped = own.is_cancelled() || s.closed;
            let state = if stopped {
                ConvertItemState::Stopped
            } else {
                ConvertItemState::Queued
            };
            s.items = paths.iter().map(|path| new_item(path, state)).collect();
            if stopped {
                // Stopped while it was being checked: nothing ran.
                s.running = false;
                s.controller = None;
            } else {
                // Together with the items: a stop() or close() on another thread always finds the run to wait for.
                s.task = Some(task);
            }
            stopped
        };
        inner.emit();
        if stopped {
            return Ok(inner.snapshot());
        }
        let mut run = inner
            .clone()
            .run_task(request, tools, built_in, own)
            .boxed();
        if futures::poll!(run.as_mut()).is_ready() {
            let _ = finished.send(());
        } else {
            tokio::spawn(async move {
                run.await;
                let _ = finished.send(());
            });
        }
        Ok(inner.snapshot())
    }

    /// Stop the run: the file being converted is left as it was, and what was written of its result is removed. The
    /// stop is asked for at once, as this is called; the future resolves once the run has ended and cleaned up (at
    /// once when nothing runs).
    pub fn stop(&self) -> BoxFuture<'static, ()> {
        let task = {
            let s = self.inner.state.lock();
            if let Some(controller) = &s.controller {
                controller.cancel();
            }
            s.task.clone()
        };
        async move {
            if let Some(task) = task {
                task.await;
            }
        }
        .boxed()
    }

    /// PlayOut is closing: what runs stops (as stop()), and no conversion starts any more (start() rejects).
    pub fn close(&self) -> BoxFuture<'static, ()> {
        let task = {
            let mut s = self.inner.state.lock();
            s.closed = true;
            if let Some(controller) = &s.controller {
                controller.cancel();
            }
            s.task.clone()
        };
        async move {
            if let Some(task) = task {
                task.await;
            }
        }
        .boxed()
    }
}
