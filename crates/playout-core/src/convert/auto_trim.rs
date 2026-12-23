//! Trim Games (Settings › Convert): every ROM game new to the library is converted to its smaller format through
//! Settings › Convert's runs, one direction at a time. PS2 ISO → CHD, Xbox and Xbox 360 full dumps → XISO (PlayOut's
//! Xbox helper), PlayStation CUE/BIN → CHD, PSP ISO → CSO, PS3 disc folder → ISO, Wii and GameCube ISO → RVZ. The
//! convert service verifies each result before the original goes to the Recycle Bin and moves the game's library
//! record to the new file.

use std::collections::{HashMap, HashSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use playout_shared::convert::{
    ConvertDirectionRequest, ConvertMissing, ConvertRequest, ConvertStatus,
};
use playout_shared::translate_vars;
use playout_shared::types::{Game, PlayOutEvent, SourceId, TrimSkippedPayload, TrimStartedPayload};

use super::convert_service::{ConvertError, ConvertService};
use super::sources::{m3u_files, source_files};
use super::xbox_helper::{
    xbox_image_info, HelperRun, XboxImageInfo, XboxImageRejected, PARTIAL_MARKER,
};
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::main_process::catch_panic_async;
use crate::services::held_files::is_held_dir_name;
use crate::services::library_service::LibraryService;
use crate::store::library_store::LibraryStore;
use crate::util::fs::{error_code, list_dir, stat_safe, SleepFn, StatsExt};
use crate::util::paths::lexical_normalize;

/// One game's conversion: the Convert direction (forward) and the files it takes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrimPlan {
    pub platform_id: String,
    pub pair_id: String,
    pub paths: Vec<String>,
}

/// A plan, a reason the game stays as it is (logged), or a reason to look again later (the Xbox helper failed on the
/// image for a passing reason: an I/O error). `plan_trim` answers `None` when there is nothing to trim (already
/// small).
#[derive(Debug, Clone, PartialEq)]
pub enum TrimPlanResult {
    Plan(TrimPlan),
    Skip { skip: String },
    Retry { retry: String },
}

/// The Convert direction per ROM system.
pub static TRIM_PAIRS: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        ("ps2", "ps2-iso-chd"),
        ("xbox", "xbox-iso-xiso"),
        ("xbox360", "x360-iso-xiso"),
        ("psx", "psx-cue-chd"),
        ("psp", "psp-iso-cso"),
        ("ps3", "ps3-folder-iso"),
        ("wii", "wii-iso-rvz"),
        ("gc", "gc-iso-rvz"),
    ])
});

/// XDVDFS's volume descriptor: at 0x10000 of a trimmed XISO (a full dump has it after its video partition).
const XDVDFS_MAGIC: &[u8] = b"MICROSOFT*XBOX*MEDIA";
const XDVDFS_OFFSET: u64 = 0x10000;

// --- Node's `path` functions on the text of a path (game records and Convert requests keep paths as text) ---------

fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// `path.basename(path)`.
fn basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(is_sep);
    let start = trimmed.rfind(is_sep).map_or(0, |i| i + 1);
    let name = &trimmed[start..];
    // "C:name": the drive is no part of the name.
    let bytes = name.as_bytes();
    if cfg!(windows)
        && start == 0
        && bytes.len() >= 2
        && bytes[1] == b':'
        && bytes[0].is_ascii_alphabetic()
    {
        &name[2..]
    } else {
        name
    }
}

/// `path.extname(path)`: from the name's last dot, empty when it has none or only starts with one.
fn extname(path: &str) -> &str {
    let name = basename(path);
    if name == ".." {
        return "";
    }
    match name.rfind('.') {
        Some(at) if at > 0 => &name[at..],
        _ => "",
    }
}

/// `path.dirname(path)`.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if parent.as_os_str().is_empty() => ".".to_string(),
        Some(parent) => parent.to_string_lossy().into_owned(),
        // A root (or nothing): itself.
        None if path.is_empty() => ".".to_string(),
        None => path.to_string(),
    }
}

/// `path.join(dir, name)`: joined and normalized.
fn join(dir: &str, name: &str) -> String {
    lexical_normalize(Path::new(dir).join(name))
        .to_string_lossy()
        .into_owned()
}

fn text_of(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The Xbox image is already a trimmed XISO (named so, or its file system starts at 0x10000).
pub async fn is_xiso(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    if basename(&path.to_string_lossy())
        .to_lowercase()
        .ends_with(".xiso.iso")
    {
        return true;
    }
    let Ok(mut handle) = tokio::fs::File::open(path).await else {
        return false;
    };
    if handle.seek(SeekFrom::Start(XDVDFS_OFFSET)).await.is_err() {
        return false;
    }
    let mut buf = vec![0u8; XDVDFS_MAGIC.len()];
    let mut read = 0;
    while read < buf.len() {
        match handle.read(&mut buf[read..]).await {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(_) => return false,
        }
    }
    read == buf.len() && buf == XDVDFS_MAGIC
}

/// A path inside a PS3 HDD (updates, DLC and PSN games): never a disc.
fn in_ps3_hdd(path: &str) -> bool {
    path.replace('\\', "/")
        .to_lowercase()
        .split('/')
        .any(|s| s == "updates and dlc" || s == "dev_hdd0" || s == "ps3 hdd")
}

/// The Xbox helper ran but failed on the image for a reason that may pass (an I/O error, the file locked): why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct XboxImageFailed {
    pub failed: String,
}

/// What the Xbox helper's `info` says about an image (TS `XboxImageInfo | XboxImageRejected | XboxImageFailed`):
/// `Rejected` when it refused the image, `Failed` when it failed for another reason (looked at again later, never
/// remembered). An [`XboxInfo`] answers `None` when it cannot tell (helper missing or not starting: then the file
/// itself is looked at).
#[derive(Debug, Clone, PartialEq)]
pub enum XboxInfoAnswer {
    Info(XboxImageInfo),
    Rejected(XboxImageRejected),
    Failed(XboxImageFailed),
}

impl From<XboxImageInfo> for XboxInfoAnswer {
    fn from(info: XboxImageInfo) -> Self {
        XboxInfoAnswer::Info(info)
    }
}

impl From<XboxImageRejected> for XboxInfoAnswer {
    fn from(rejected: XboxImageRejected) -> Self {
        XboxInfoAnswer::Rejected(rejected)
    }
}

impl From<XboxImageFailed> for XboxInfoAnswer {
    fn from(failed: XboxImageFailed) -> Self {
        XboxInfoAnswer::Failed(failed)
    }
}

/// The look at an Xbox image (its path, as the game record has it). An `Err` is the TS promise rejecting: taken as
/// no answer.
pub type XboxInfo =
    Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<Option<XboxInfoAnswer>>> + Send + Sync>;

/// Trim Games' look at Xbox images through the helper at `exe`. A helper that does not answer in `timeout_ms`
/// (xbox_image_info's own limit when left out) is a failure: the image is looked at again later, not trimmed blind.
pub fn helper_xbox_info(
    exe: impl AsRef<Path>,
    run: Option<HelperRun>,
    timeout_ms: Option<u64>,
) -> XboxInfo {
    let exe = exe.as_ref().to_path_buf();
    Arc::new(move |path: &str| {
        let exe = exe.clone();
        let run = run.clone();
        let path = PathBuf::from(path);
        async move {
            let failed: Mutex<Option<String>> = Mutex::new(None);
            let on_failed = |message: &str| {
                *failed.lock() = Some(message.to_string());
            };
            let info = xbox_image_info(&exe, &path, run, Some(&on_failed), timeout_ms).await;
            let answer: Option<XboxInfoAnswer> = match info {
                Some(info) => Some(info.into()),
                None => {
                    let failed = failed.lock().take();
                    failed.map(|failed| XboxInfoAnswer::Failed(XboxImageFailed { failed }))
                }
            };
            anyhow::Ok(answer)
        }
        .boxed()
    })
}

/// Look at Xbox images later: the plan is made from the path alone (after the settle checks, it is made again).
pub const XBOX_LATER: &str = "later";

/// `plan_trim`'s second argument (TS `XboxInfo | typeof XBOX_LATER`).
#[derive(Clone)]
pub enum XboxInfoOrLater {
    Info(XboxInfo),
    /// [`XBOX_LATER`].
    Later,
}

impl From<XboxInfo> for XboxInfoOrLater {
    fn from(info: XboxInfo) -> Self {
        XboxInfoOrLater::Info(info)
    }
}

/// An Xbox or Xbox 360 ISO: trimmed unless it is an optimized XISO already.
async fn plan_xbox(
    path: &str,
    platform_id: &str,
    plan: TrimPlan,
    xbox_info: Option<XboxInfoOrLater>,
) -> Option<TrimPlanResult> {
    let xbox_info = match xbox_info {
        Some(XboxInfoOrLater::Later) => return Some(TrimPlanResult::Plan(plan)),
        Some(XboxInfoOrLater::Info(info)) => Some(info),
        None => None,
    };
    let info = match xbox_info {
        Some(look) => look(path).await.unwrap_or(None),
        None => None,
    };
    let info = match info {
        Some(XboxInfoAnswer::Rejected(rejected)) => {
            return Some(TrimPlanResult::Skip {
                skip: format!("{}: {}", basename(path), rejected.rejected),
            })
        }
        Some(XboxInfoAnswer::Failed(failed)) => {
            return Some(TrimPlanResult::Retry {
                retry: format!("{}: {}", basename(path), failed.failed),
            })
        }
        None => {
            return if is_xiso(path).await {
                None
            } else {
                Some(TrimPlanResult::Plan(plan))
            }
        }
        Some(XboxInfoAnswer::Info(info)) => info,
    };
    if info.optimized {
        return None;
    }
    let format = info.format.as_str();
    if format != "redump" && format != "xiso" {
        return Some(TrimPlanResult::Skip {
            skip: t_main(
                "mainConvert.trim.notDiscImage",
                Some(&translate_vars! { "file" => basename(path), "format" => format }),
            ),
        });
    }
    let platform = info.platform.as_deref().filter(|p| !p.is_empty());
    if let Some(platform) = platform {
        if platform != platform_id {
            return Some(TrimPlanResult::Skip {
                skip: t_main(
                    "mainConvert.trim.wrongPlatform",
                    Some(&translate_vars! {
                        "file" => basename(path),
                        "platform" => if platform == "xbox" { "Xbox" } else { "Xbox 360" },
                    }),
                ),
            });
        }
    }
    Some(TrimPlanResult::Plan(plan))
}

/// What Trim Games does with a ROM game: from its system and its file (or folder).
///
/// PORT-NOTE: TS took `Pick<Game, 'source' | 'platformId' | 'romPath'>`; the whole record is taken here.
pub async fn plan_trim(game: &Game, xbox_info: Option<XboxInfoOrLater>) -> Option<TrimPlanResult> {
    if game.source != SourceId::Rom {
        return None;
    }
    let path = game.rom_path.as_deref().filter(|p| !p.is_empty())?;
    // An unfinished conversion of the Xbox helper (removed when PlayOut starts), never a game.
    if path.to_lowercase().contains(PARTIAL_MARKER) {
        return None;
    }
    let platform_id = game.platform_id.as_str();
    let pair_id = *TRIM_PAIRS.get(platform_id)?;
    let ext = extname(path).to_lowercase();
    let plan = |paths: Vec<String>| TrimPlan {
        platform_id: platform_id.to_string(),
        pair_id: pair_id.to_string(),
        paths,
    };
    let planned = |paths: Vec<String>| Some(TrimPlanResult::Plan(plan(paths)));
    match platform_id {
        "ps2" | "psp" => {
            if ext == ".iso" {
                planned(vec![path.to_string()])
            } else {
                None
            }
        }
        "xbox" | "xbox360" => {
            if ext == ".iso" {
                plan_xbox(path, platform_id, plan(vec![path.to_string()]), xbox_info).await
            } else {
                None
            }
        }
        "wii" | "gc" => {
            if ext == ".iso" || ext == ".gcm" {
                planned(vec![path.to_string()])
            } else {
                None
            }
        }
        "ps3" => {
            if in_ps3_hdd(path) {
                return None;
            }
            if !stat_safe(path).await.is_some_and(|s| s.is_dir()) {
                return None;
            }
            // A disc game (JB folder) holds PS3_GAME; a PSN or HDD game (USRDIR at its top) stays a folder.
            if stat_safe(join(path, "PS3_GAME"))
                .await
                .is_some_and(|s| s.is_dir())
            {
                planned(vec![path.to_string()])
            } else {
                None
            }
        }
        "psx" => {
            if ext == ".cue" {
                return planned(vec![path.to_string()]);
            }
            if ext == ".bin" {
                let name = basename(path);
                let stem = &name[..name.len() - extname(path).len()];
                let cue = join(&dirname(path), &format!("{stem}.cue"));
                if stat_safe(&cue).await.is_some_and(|s| s.is_file()) {
                    return planned(vec![cue]);
                }
                return Some(TrimPlanResult::Skip {
                    skip: t_main(
                        "mainConvert.trim.noCue",
                        Some(&translate_vars! { "file" => basename(path) }),
                    ),
                });
            }
            if ext == ".m3u" {
                let text = match tokio::fs::read(path).await {
                    Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    Err(_) => String::new(),
                };
                let mut cues: Vec<String> = Vec::new();
                for disc in m3u_files(&text, Path::new(&dirname(path))) {
                    let disc = text_of(&disc);
                    if extname(&disc).to_lowercase() == ".cue"
                        && stat_safe(&disc).await.is_some_and(|s| s.is_file())
                    {
                        cues.push(disc);
                    }
                }
                // Discs that are CHDs already need nothing; BIN-only discs cannot go.
                return if cues.is_empty() { None } else { planned(cues) };
            }
            None
        }
        _ => None,
    }
}

/// Files a fingerprint or an in-use look reads at most per plan file: a huge PS3 folder is not walked to its end.
const WALK_CAP: i64 = 20_000;

/// Every file of a path: itself, or what a folder holds (capped walk, in readdir order).
fn walk_files<'a>(path: &'a Path, budget: &'a mut i64) -> BoxFuture<'a, Vec<PathBuf>> {
    async move {
        let Some(stat) = stat_safe(path).await else {
            return Vec::new();
        };
        if !stat.is_dir() {
            return vec![path.to_path_buf()];
        }
        // A folder that cannot be listed holds nothing to look at.
        let entries = list_dir(path).await;
        let mut out = Vec::new();
        for e in entries {
            let left = *budget;
            *budget -= 1;
            if left <= 0 {
                break;
            }
            // A disc image moved aside while its recompilation is tested (services/held_files) is never trimmed.
            if e.is_directory() && is_held_dir_name(&e.name) {
                continue;
            }
            if e.is_directory() {
                out.extend(walk_files(&e.path, budget).await);
            } else {
                out.push(e.path);
            }
        }
        out
    }
    .boxed()
}

/// Size and modification time of a file, or of everything inside a folder (capped walk).
fn fingerprint_of<'a>(path: &'a Path, budget: &'a mut i64) -> BoxFuture<'a, String> {
    async move {
        let Some(stat) = stat_safe(path).await else {
            return "gone".to_string();
        };
        if !stat.is_dir() {
            return format!("{}:{}", stat.len(), stat.mtime_ms());
        }
        // Unreadable: its own stamp only.
        let entries = list_dir(path).await;
        let mut parts = vec![stat.mtime_ms().to_string()];
        for e in entries {
            let left = *budget;
            *budget -= 1;
            if left <= 0 {
                break;
            }
            parts.push(format!(
                "{}={}",
                e.name,
                fingerprint_of(&e.path, budget).await
            ));
        }
        parts.join("|")
    }
    .boxed()
}

/// Another program has the file open (a copy into the ROM folder still going, an emulator playing it). On Windows an
/// exclusive open fails while any other handle exists; elsewhere a read-write open refused as busy is the sign.
///
/// PORT-NOTE: TS asked libuv for an exclusive open (UV_FS_O_EXLOCK); here Windows is asked directly (share mode 0),
/// which is what libuv turned that flag into.
pub async fn file_in_use(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    if !stat_safe(path).await.is_some_and(|s| s.is_file()) {
        return false;
    }
    let exclusive = cfg!(windows);
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    options.share_mode(0);
    #[cfg(not(windows))]
    options.write(true);
    match options.open(path).await {
        Ok(handle) => {
            drop(handle);
            false
        }
        Err(err) => {
            let code = error_code(&err);
            if exclusive {
                code == "EBUSY" || code == "EPERM" || code == "EACCES"
            } else {
                code == "EBUSY"
            }
        }
    }
}

/// Whether a file is open elsewhere (`AutoTrimDeps::in_use`).
pub type InUseFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, bool> + Send + Sync>;

/// Whether any of these paths (files, or every file of a folder) is open elsewhere.
async fn any_in_use(paths: &[PathBuf], check: &InUseFn) -> bool {
    for p in paths {
        let mut budget = WALK_CAP;
        for f in walk_files(p, &mut budget).await {
            if check(&f).await {
                return true;
            }
        }
    }
    false
}

/// The files a plan converts, as far as they exist (a .cue's BINs, a playlist's discs; a folder itself).
async fn plan_files(plan: &TrimPlan) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in &plan.paths {
        match source_files(Path::new(p)).await {
            Ok(files) => out.extend(files),
            Err(_) => out.push(PathBuf::from(p)),
        }
    }
    out
}

async fn fingerprint_files(files: &[PathBuf]) -> String {
    let mut parts = Vec::with_capacity(files.len());
    for f in files {
        let mut budget = WALK_CAP;
        parts.push(fingerprint_of(f, &mut budget).await);
    }
    parts.join("\n")
}

/// A start() refusal that names one of these paths ("Game.iso is not a PS2 ISO file."): about a game, not the run.
fn about_a_path(message: &str, paths: &[String]) -> bool {
    paths
        .iter()
        .any(|p| message.starts_with(&format!("{} is not ", basename(p))))
}

/// Times a game is put back after start() failed for a reason not its own, before it is skipped.
const MAX_RUN_FAILURES: u32 = 3;

/// Games per Convert run at most: between runs every gate is looked at again (a game started, a file opened, a ROM
/// download began), so switching Trim Games on with a large library does not hold one run for hours.
const MAX_BATCH: usize = 3;

/// Entries the remembered lists (results, host downloads) keep at most: the newest ones.
const MEMORY_CAP: usize = 5000;

/// What Trim Games remembers across restarts (`<userData>\trim-games.json`).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct TrimMemory {
    /// Every Convert result (lower case paths): never trimmed back.
    outputs: Vec<String>,
    /// Games downloaded from a paired PC: their ids, and their files (lower case).
    host_games: Vec<String>,
    host_paths: Vec<String>,
}

/// The library as Trim Games reads it (TS `{ games(): Game[] }`).
pub trait AutoTrimLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
}

impl AutoTrimLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }
}

impl AutoTrimLibrary for LibraryStore {
    fn games(&self) -> Vec<Game> {
        LibraryStore::games(self)
    }
}

/// The convert service as Trim Games uses it (TS `Pick<ConvertService, 'start' | 'status' | 'check'>`).
#[async_trait]
pub trait AutoTrimConvert: Send + Sync {
    async fn status(&self) -> anyhow::Result<ConvertStatus>;
    /// What the direction needs that this PC lacks.
    async fn check(&self, request: &ConvertDirectionRequest)
        -> anyhow::Result<Vec<ConvertMissing>>;
    async fn start(&self, request: &ConvertRequest) -> anyhow::Result<ConvertStatus>;
    /// The code a start() refusal carries (TS `err.code`): 'convert-busy' while a run is going, 'convert-path' for a
    /// refusal about one of the request's paths; `None` for an error without one.
    fn refusal_code(&self, _err: &anyhow::Error) -> Option<String> {
        None
    }
}

#[async_trait]
impl AutoTrimConvert for ConvertService {
    async fn status(&self) -> anyhow::Result<ConvertStatus> {
        Ok(ConvertService::status(self).await)
    }

    async fn check(
        &self,
        request: &ConvertDirectionRequest,
    ) -> anyhow::Result<Vec<ConvertMissing>> {
        ConvertService::check(self, request).await
    }

    async fn start(&self, request: &ConvertRequest) -> anyhow::Result<ConvertStatus> {
        ConvertService::start(self, request.clone()).await
    }

    fn refusal_code(&self, err: &anyhow::Error) -> Option<String> {
        err.downcast_ref::<ConvertError>()
            .map(|refusal| refusal.code().to_string())
    }
}

/// Where Trim Games' events go (TS `Pick<EventBus, 'emit'>`).
pub trait AutoTrimEvents: Send + Sync {
    fn emit(&self, event: PlayOutEvent);
}

impl AutoTrimEvents for EventBus {
    fn emit(&self, event: PlayOutEvent) {
        EventBus::emit(self, event)
    }
}

pub struct AutoTrimDeps {
    pub enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    pub library: Arc<dyn AutoTrimLibrary>,
    pub convert: Arc<dyn AutoTrimConvert>,
    /// Why converting has to wait now (a game is running, a ROM is downloading from another PC), or None.
    pub wait_reason: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub events: Arc<dyn AutoTrimEvents>,
    pub log: Logger,
    /// A game's files must stay unchanged (size and time) this long after it was first looked at, and none may be
    /// open elsewhere, before it is converted: a game still being copied in waits (default 2 minutes; tests 0).
    pub settle_ms: Option<i64>,
    /// How often a waiting queue looks again (default 5 s).
    pub poll_ms: Option<u64>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub sleep: Option<SleepFn>,
    /// Tests: whether a file is open elsewhere (default: an exclusive open on Windows).
    pub in_use: Option<InUseFn>,
    /// The Xbox helper's look at an Xbox / Xbox 360 image (already trimmed?); without it the file's header is read.
    pub xbox_info: Option<XboxInfo>,
    /// Where what must never be trimmed is remembered across restarts (Convert's results, host downloads): a small
    /// JSON file. Without it (tests) they are remembered while PlayOut runs.
    pub state_file: Option<PathBuf>,
    /// Games per Convert run at most (default 3).
    pub max_batch: Option<usize>,
}

/// One game of a batch: its plan's paths, and its files as they were when they had settled.
#[derive(Clone)]
struct BatchEntry {
    game: Game,
    paths: Vec<String>,
    files: Vec<PathBuf>,
    fingerprint: String,
    since: i64,
    /// Queued by the switch-on look at the library (not a game new to it).
    from_library: bool,
}

/// A plan without its paths (TS `Omit<TrimPlan, 'paths'>`).
#[derive(Clone)]
struct BatchPlan {
    platform_id: String,
    pair_id: String,
}

struct Batch {
    plan: BatchPlan,
    entries: Vec<BatchEntry>,
}

fn batch_paths(entries: &[BatchEntry]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for path in entries.iter().flat_map(|e| e.paths.iter()) {
        if !out.contains(path) {
            out.push(path.clone());
        }
    }
    out
}

/// What `next_batch` found.
enum NextBatch {
    Batch(Batch),
    /// Games are queued, but none can go yet.
    Wait,
    Nothing,
}

struct Seen {
    fingerprint: String,
    since: i64,
}

#[derive(Default)]
struct State {
    /// Queued game ids, in the order they came.
    pending: Vec<String>,
    /// Games downloaded from a paired PC (ids), and their files (lower case).
    host_downloads: IndexSet<String>,
    host_paths: IndexSet<String>,
    /// What Convert runs made (lower case), Trim's and the user's: never a source again.
    outputs: IndexSet<String>,
    /// Games queued by the switch-on look at the whole library (not new to it).
    sweep: HashSet<String>,
    /// Each queued game's files as last seen, and since when they look like that.
    seen: HashMap<String, Seen>,
    /// Games put back after start() failed for a reason not their own.
    failures: HashMap<String, u32>,
}

type SharedTask = Shared<BoxFuture<'static, ()>>;

/// Run `task` now if a runtime is there to run it on; else it runs when it is first awaited.
fn spawn_shared(task: &SharedTask) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        crate::main_process::spawn_awaited_on(&handle, task.clone());
    }
}

/// The newest `MEMORY_CAP` of a set (sets keep insertion order).
fn newest(set: &IndexSet<String>) -> Vec<String> {
    set.iter()
        .skip(set.len().saturating_sub(MEMORY_CAP))
        .cloned()
        .collect()
}

/// What was remembered before this start, read into `state`.
async fn load_memory(file: PathBuf, state: Arc<Mutex<State>>, log: Logger) {
    let Ok(bytes) = tokio::fs::read(&file).await else {
        return;
    };
    let text = String::from_utf8_lossy(&bytes);
    let memory: Value = match serde_json::from_str(&text) {
        // TS read a property of null here, which threw.
        Ok(Value::Null) => {
            log.warn(format!(
                "Trim Games: {} could not be read: it holds nothing",
                file.display()
            ));
            return;
        }
        Ok(memory) => memory,
        Err(err) => {
            log.warn(format!(
                "Trim Games: {} could not be read: {err}",
                file.display()
            ));
            return;
        }
    };
    let strings = |list: Option<&Value>| -> Vec<String> {
        list.and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut state = state.lock();
    for v in strings(memory.get("outputs")) {
        state.outputs.insert(v.to_lowercase());
    }
    for v in strings(memory.get("hostPaths")) {
        state.host_paths.insert(v.to_lowercase());
    }
    for id in strings(memory.get("hostGames")) {
        state.host_downloads.insert(id);
    }
}

async fn write_memory(file: &Path, memory: &TrimMemory) -> anyhow::Result<()> {
    if let Some(dir) = file.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut temp = file.as_os_str().to_os_string();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    tokio::fs::write(&temp, serde_json::to_string(memory)?).await?;
    tokio::fs::rename(&temp, file).await?;
    Ok(())
}

struct Inner {
    deps: AutoTrimDeps,
    settle_ms: i64,
    poll_ms: u64,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    sleep: SleepFn,
    in_use: InUseFn,
    max_batch: usize,
    /// The helper's answer per image, for as long as its size and time stay the same.
    cached_xbox_info: Option<XboxInfo>,
    state: Arc<Mutex<State>>,
    disposed: AtomicBool,
    /// A pump is going (TS `pumping`).
    pumping: tokio::sync::watch::Sender<bool>,
    /// What was remembered before this start joins what this run notes meanwhile (nothing is decided before it is
    /// in).
    ready: SharedTask,
    saving: Mutex<SharedTask>,
}

/// PORT-NOTE: the pump runs as a task of the tokio runtime `add` / `check_library` are called on (TS: promises of
/// the one event loop).
pub struct AutoTrimService {
    inner: Arc<Inner>,
}

/// The helper's answers remembered per image (lower case path), newest last.
fn cached_xbox_info(look: XboxInfo) -> XboxInfo {
    let answers: Arc<Mutex<IndexMap<String, (String, XboxInfoAnswer)>>> =
        Arc::new(Mutex::new(IndexMap::new()));
    Arc::new(move |path: &str| {
        let look = look.clone();
        let answers = answers.clone();
        let path = path.to_string();
        async move {
            let Some(stat) = stat_safe(&path).await else {
                return look(&path).await;
            };
            let key = format!("{}:{}", stat.len(), stat.mtime_ms());
            let at = path.to_lowercase();
            let known = answers
                .lock()
                .get(&at)
                .filter(|(known, _)| *known == key)
                .map(|(_, info)| info.clone());
            if let Some(info) = known {
                return Ok(Some(info));
            }
            let info = look(&path).await?;
            // No answer (helper missing) and a failure that may pass (an I/O error) are asked again next time.
            if let Some(answer) = &info {
                if !matches!(answer, XboxInfoAnswer::Failed(_)) {
                    let mut answers = answers.lock();
                    answers.shift_remove(&at);
                    answers.insert(at, (key, answer.clone()));
                    if answers.len() > MEMORY_CAP {
                        answers.shift_remove_index(0);
                    }
                }
            }
            Ok(info)
        }
        .boxed()
    })
}

pub fn create_auto_trim_service(deps: AutoTrimDeps) -> AutoTrimService {
    let settle_ms = deps.settle_ms.unwrap_or(120_000);
    let poll_ms = deps.poll_ms.unwrap_or(5_000);
    let now = deps
        .now
        .clone()
        .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
    let sleep: SleepFn = deps.sleep.clone().unwrap_or_else(|| {
        Arc::new(|ms: u64| tokio::time::sleep(Duration::from_millis(ms)).boxed())
    });
    let in_use: InUseFn = deps.in_use.clone().unwrap_or_else(|| {
        Arc::new(|file: &Path| {
            let file = file.to_path_buf();
            async move { file_in_use(&file).await }.boxed()
        })
    });
    let max_batch = deps.max_batch.unwrap_or(MAX_BATCH).max(1);
    let state = Arc::new(Mutex::new(State::default()));

    let ready: SharedTask = match deps.state_file.clone() {
        // With its panic logged in it: one that left a shared future would break everything saved after it.
        Some(file) => crate::main_process::log_panic(
            deps.log.clone(),
            load_memory(file, state.clone(), deps.log.clone()),
        )
        .boxed()
        .shared(),
        None => futures::future::ready(()).boxed().shared(),
    };
    spawn_shared(&ready);

    let (pumping, _) = tokio::sync::watch::channel(false);
    let inner = Arc::new(Inner {
        cached_xbox_info: deps.xbox_info.clone().map(cached_xbox_info),
        deps,
        settle_ms,
        poll_ms,
        now,
        sleep,
        in_use,
        max_batch,
        state,
        disposed: AtomicBool::new(false),
        pumping,
        ready,
        saving: Mutex::new(futures::future::ready(()).boxed().shared()),
    });
    AutoTrimService { inner }
}

impl Inner {
    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    fn game_by_id(&self, id: &str) -> Option<Game> {
        self.deps.library.games().into_iter().find(|g| g.id == id)
    }

    async fn pause(&self) {
        (self.sleep)(self.poll_ms).await;
    }

    fn save(&self) {
        let Some(file) = self.deps.state_file.clone() else {
            return;
        };
        let ready = self.ready.clone();
        let state = self.state.clone();
        let log = self.deps.log.clone();
        let mut saving = self.saving.lock();
        let previous = saving.clone();
        let write = async move {
            previous.await;
            ready.await;
            let memory = {
                let state = state.lock();
                TrimMemory {
                    outputs: newest(&state.outputs),
                    host_games: newest(&state.host_downloads),
                    host_paths: newest(&state.host_paths),
                }
            };
            if let Err(err) = write_memory(&file, &memory).await {
                log.warn(format!(
                    "Trim Games: what it remembers was not saved: {err}"
                ));
            }
        };
        let next: SharedTask = crate::main_process::log_panic(self.deps.log.clone(), write)
            .boxed()
            .shared();
        *saving = next.clone();
        drop(saving);
        spawn_shared(&next);
    }

    fn note_outputs(&self, status: &ConvertStatus) {
        let mut added = false;
        {
            let mut state = self.state.lock();
            for item in &status.items {
                let Some(out) = item.output.as_deref().filter(|o| !o.is_empty()) else {
                    continue;
                };
                if state.outputs.insert(out.to_lowercase()) {
                    added = true;
                }
            }
        }
        if added {
            self.save();
        }
    }

    /// A game Trim Games must leave as it is: a Convert result, or downloaded from another PC.
    fn keeps_format(&self, game: &Game) -> bool {
        let path = game.rom_path.as_deref().map(str::to_lowercase);
        let state = self.state.lock();
        state.host_downloads.contains(&game.id)
            || path.is_some_and(|path| {
                !path.is_empty()
                    && (state.outputs.contains(&path) || state.host_paths.contains(&path))
            })
    }

    async fn wait_convert_idle(&self) -> anyhow::Result<()> {
        loop {
            if self.disposed() {
                return Ok(());
            }
            let status = self.deps.convert.status().await?;
            self.note_outputs(&status);
            if !status.running {
                return Ok(());
            }
            self.pause().await;
        }
    }

    fn skipped(&self, game: &Game, reason: &str) {
        self.deps.log.info(format!(
            "Trim Games: {} left as it is: {reason}",
            game.title
        ));
        self.deps
            .events
            .emit(PlayOutEvent::TrimSkipped(TrimSkippedPayload {
                title: game.title.clone(),
                reason: reason.to_string(),
                count: None,
            }));
    }

    /// Games left as they are for one reason (a missing key): logged each, one toast for them all.
    fn skipped_all(&self, games: &[&Game], reason: &str) {
        if let [game] = games {
            return self.skipped(game, reason);
        }
        for game in games {
            self.deps.log.info(format!(
                "Trim Games: {} left as it is: {reason}",
                game.title
            ));
        }
        self.deps
            .events
            .emit(PlayOutEvent::TrimSkipped(TrimSkippedPayload {
                title: games
                    .iter()
                    .map(|g| g.title.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                reason: reason.to_string(),
                count: Some(games.len() as i64),
            }));
    }

    /// Games of a batch back at the front of the queue, keeping how long their files have been settled.
    fn requeue(&self, entries: &[BatchEntry]) {
        let mut state = self.state.lock();
        let ids: Vec<String> = entries
            .iter()
            .map(|e| e.game.id.clone())
            .filter(|id| !state.pending.contains(id))
            .collect();
        drop(state.pending.splice(0..0, ids));
        for e in entries {
            if !state.seen.contains_key(&e.game.id) {
                state.seen.insert(
                    e.game.id.clone(),
                    Seen {
                        fingerprint: e.fingerprint.clone(),
                        since: e.since,
                    },
                );
            }
            if e.from_library {
                state.sweep.insert(e.game.id.clone());
            }
        }
    }

    /// The game leaves the queue.
    fn drop_id(&self, id: &str) {
        let mut state = self.state.lock();
        if let Some(at) = state.pending.iter().position(|p| p == id) {
            state.pending.remove(at);
        }
        state.seen.remove(id);
        state.sweep.remove(id);
    }

    /// One more failure of a game that was not its own: how many now. The count is forgotten once it reaches
    /// `MAX_RUN_FAILURES` (the game is skipped then).
    fn count_failure(&self, id: &str) -> u32 {
        let mut state = self.state.lock();
        let n = state.failures.get(id).copied().unwrap_or(0) + 1;
        if n >= MAX_RUN_FAILURES {
            state.failures.remove(id);
        } else {
            state.failures.insert(id.to_string(), n);
        }
        n
    }

    /// The plan when the game can go on; else what its result means is done here (it leaves the queue, or stays to
    /// be looked at again: `unsettled`).
    fn settled(
        &self,
        id: &str,
        game: &Game,
        result: Option<TrimPlanResult>,
        unsettled: &mut bool,
    ) -> Option<TrimPlan> {
        match result {
            None => {
                self.drop_id(id);
                None
            }
            Some(TrimPlanResult::Skip { skip }) => {
                self.deps
                    .log
                    .info(format!("Trim Games: {} skipped: {skip}", game.title));
                self.drop_id(id);
                None
            }
            Some(TrimPlanResult::Retry { retry }) => {
                // The helper could not look at it now (an I/O error): it stays queued, skipped after a few such
                // tries.
                if self.count_failure(id) >= MAX_RUN_FAILURES {
                    self.drop_id(id);
                    self.skipped(game, &retry);
                } else {
                    self.deps.log.info(format!(
                        "Trim Games: {} is looked at again later: {retry}",
                        game.title
                    ));
                    *unsettled = true;
                }
                None
            }
            Some(TrimPlanResult::Plan(plan)) => Some(plan),
        }
    }

    /// The next group of games of one direction that can go now; games that cannot go at all leave the queue.
    async fn next_batch(&self) -> NextBatch {
        let mut batch: Option<Batch> = None;
        let mut unsettled = false;
        let ids: Vec<String> = self.state.lock().pending.clone();
        for id in ids {
            let game = self.game_by_id(&id);
            let partial = game
                .as_ref()
                .and_then(|g| g.rom_path.as_deref())
                .filter(|p| !p.is_empty())
                .is_some_and(|p| basename(p).to_lowercase().contains(PARTIAL_MARKER));
            if partial {
                self.drop_id(&id);
                continue;
            }
            let game = match game {
                Some(game) if game.installed && !self.keeps_format(&game) => game,
                other => {
                    if let Some(game) = other {
                        let from_host = {
                            let state = self.state.lock();
                            state.host_downloads.contains(&id)
                                || state.host_paths.contains(
                                    &game.rom_path.as_deref().unwrap_or("").to_lowercase(),
                                )
                        };
                        if from_host {
                            self.deps.log.info(format!(
                                "Trim Games: {} came from another PC and keeps its format",
                                game.title
                            ));
                        }
                    }
                    self.drop_id(&id);
                    continue;
                }
            };
            if let Some(batch) = &batch {
                if TRIM_PAIRS.get(game.platform_id.as_str()).copied()
                    != Some(batch.plan.pair_id.as_str())
                {
                    continue;
                }
            }
            // An Xbox image is looked at by the helper only once its file has settled (below), not on every poll.
            let xbox = game.platform_id == "xbox" || game.platform_id == "xbox360";
            // PORT-NOTE: TS caught a planTrim that threw (`{ skip: err.message }`); plan_trim cannot fail.
            let first = plan_trim(
                &game,
                if xbox {
                    Some(XboxInfoOrLater::Later)
                } else {
                    self.deps.xbox_info.clone().map(XboxInfoOrLater::Info)
                },
            )
            .await;
            let Some(mut plan) = self.settled(&id, &game, first, &mut unsettled) else {
                continue;
            };
            // A file gone meanwhile (moved or deleted): nothing to convert.
            let mut gone = false;
            for p in &plan.paths {
                if stat_safe(p).await.is_none() {
                    gone = true;
                }
            }
            if gone {
                self.drop_id(&id);
                continue;
            }
            // A file still being copied into the ROM folder (or open elsewhere) waits until it has stopped changing.
            let files = plan_files(&plan).await;
            let fingerprint = fingerprint_files(&files).await;
            let last = {
                let state = self.state.lock();
                state
                    .seen
                    .get(&id)
                    .filter(|last| last.fingerprint == fingerprint)
                    .map(|last| last.since)
            };
            let since = match last {
                Some(since) => since,
                None => (self.now)(),
            };
            self.state.lock().seen.insert(
                id.clone(),
                Seen {
                    fingerprint: fingerprint.clone(),
                    since,
                },
            );
            if (self.now)() - since < self.settle_ms || any_in_use(&files, &self.in_use).await {
                unsettled = true;
                continue;
            }
            if xbox {
                let again = plan_trim(
                    &game,
                    self.cached_xbox_info.clone().map(XboxInfoOrLater::Info),
                )
                .await;
                match self.settled(&id, &game, again, &mut unsettled) {
                    Some(again) => plan = again,
                    None => continue,
                }
            }
            let from_library = self.state.lock().sweep.contains(&id);
            self.drop_id(&id);
            let batch = batch.get_or_insert_with(|| Batch {
                plan: BatchPlan {
                    platform_id: plan.platform_id.clone(),
                    pair_id: plan.pair_id.clone(),
                },
                entries: Vec::new(),
            });
            batch.entries.push(BatchEntry {
                game,
                paths: plan.paths,
                files,
                fingerprint,
                since,
                from_library,
            });
            if batch.entries.len() >= self.max_batch {
                break;
            }
        }
        match batch {
            Some(batch) => NextBatch::Batch(batch),
            None if unsettled => NextBatch::Wait,
            None => NextBatch::Nothing,
        }
    }

    /// The gates again, right before start(): the games that go on, or None when the batch went back to the queue
    /// (or was dropped) and pump should look again.
    async fn gate(&self, batch: &Batch) -> Option<Vec<BatchEntry>> {
        if self.disposed() {
            return None;
        }
        if !(self.deps.enabled)() {
            let mut state = self.state.lock();
            for e in &batch.entries {
                state.seen.remove(&e.game.id);
            }
            return None;
        }
        // Paths gone meanwhile: their games leave the batch.
        let mut present: Vec<BatchEntry> = Vec::new();
        for e in &batch.entries {
            let mut all = true;
            for p in &e.paths {
                if stat_safe(p).await.is_none() {
                    all = false;
                }
            }
            if all {
                present.push(e.clone());
            } else {
                self.deps.log.info(format!(
                    "Trim Games: {} is gone and is not converted",
                    e.game.title
                ));
            }
        }
        if present.is_empty() {
            return None;
        }
        if (self.deps.wait_reason)().is_some_and(|reason| !reason.is_empty()) {
            self.requeue(&present);
            return None;
        }
        for e in &present {
            if fingerprint_files(&e.files).await != e.fingerprint {
                // Changed since it had settled: every game goes back through all the gates.
                self.requeue(&present);
                return None;
            }
        }
        // Opened meanwhile (an emulator started it, a copy over it began): back to the queue until it is closed.
        for e in &present {
            if any_in_use(&e.files, &self.in_use).await {
                self.deps.log.info(format!(
                    "Trim Games: {} is open in another program and waits",
                    e.game.title
                ));
                self.requeue(&present);
                return None;
            }
        }
        Some(present)
    }

    fn run_batch(&self, batch: Batch) -> BoxFuture<'_, anyhow::Result<()>> {
        async move {
            let direction = ConvertDirectionRequest {
                platform_id: batch.plan.platform_id.clone(),
                pair_id: batch.plan.pair_id.clone(),
                reversed: false,
            };
            let missing = match self.deps.convert.check(&direction).await {
                Ok(missing) => missing,
                Err(err) => {
                    self.deps.log.warn(format!(
                        "Trim Games: could not check {}: {err}",
                        batch.plan.pair_id
                    ));
                    Vec::new()
                }
            };
            if let Some(blocking) = missing.iter().find(|m| m.blocking) {
                let games: Vec<&Game> = batch.entries.iter().map(|e| &e.game).collect();
                self.skipped_all(&games, &blocking.message);
                return Ok(());
            }
            loop {
                self.wait_convert_idle().await?;
                let Some(entries) = self.gate(&batch).await else {
                    return Ok(());
                };
                let request = direction.with_paths(batch_paths(&entries));
                // PlayOut began closing while the gates were looked at: nothing starts.
                if self.disposed() {
                    return Ok(());
                }
                let status = match self.deps.convert.start(&request).await {
                    Ok(status) => status,
                    Err(err) => {
                        let message = err.to_string();
                        // Convert's own refusals carry a code (their words follow PlayOut's language); the English
                        // words are the fallback for a refusal without one.
                        let code = self.deps.convert.refusal_code(&err);
                        let code = code.as_deref();
                        // A manual Convert run started meanwhile: wait for it, then look at every gate again.
                        if code == Some("convert-busy")
                            || message.to_lowercase().contains("already running")
                        {
                            self.pause().await;
                            continue;
                        }
                        if code == Some("convert-path") || about_a_path(&message, &request.paths) {
                            if let [only] = entries.as_slice() {
                                self.skipped(&only.game, &message);
                                return Ok(());
                            }
                            // One bad path must not sink the others: each game on its own.
                            for e in entries {
                                self.run_batch(Batch {
                                    plan: batch.plan.clone(),
                                    entries: vec![e],
                                })
                                .await?;
                            }
                            return Ok(());
                        }
                        // Not about one game: back to the queue (skipped after a few such failures).
                        let mut again: Vec<BatchEntry> = Vec::new();
                        for e in entries {
                            if self.count_failure(&e.game.id) >= MAX_RUN_FAILURES {
                                self.skipped(&e.game, &message);
                            } else {
                                again.push(e);
                            }
                        }
                        self.deps.log.warn(format!(
                            "Trim Games: {} could not start: {message}",
                            batch.plan.pair_id
                        ));
                        self.requeue(&again);
                        self.pause().await;
                        return Ok(());
                    }
                };
                {
                    let mut state = self.state.lock();
                    for e in &entries {
                        state.failures.remove(&e.game.id);
                    }
                }
                let titles: Vec<String> = entries.iter().map(|e| e.game.title.clone()).collect();
                self.deps.log.info(format!(
                    "Trim Games: {} for {}",
                    batch.plan.pair_id,
                    titles.join(", ")
                ));
                self.deps
                    .events
                    .emit(PlayOutEvent::TrimStarted(TrimStartedPayload {
                        count: entries.len() as i64,
                        titles,
                        from_library: Some(entries.iter().any(|e| e.from_library)),
                    }));
                self.note_outputs(&status);
                self.wait_convert_idle().await?;
                return Ok(());
            }
        }
        .boxed()
    }

    fn clear_queue(&self) {
        let mut state = self.state.lock();
        state.pending.clear();
        state.seen.clear();
        state.failures.clear();
        state.sweep.clear();
    }

    fn has_pending(&self) -> bool {
        !self.state.lock().pending.is_empty()
    }

    async fn pump(&self) -> anyhow::Result<()> {
        self.ready.clone().await;
        while !self.disposed() && self.has_pending() {
            if !(self.deps.enabled)() {
                self.clear_queue();
                return Ok(());
            }
            let reason = (self.deps.wait_reason)().filter(|reason| !reason.is_empty());
            let current = self.deps.convert.status().await?;
            self.note_outputs(&current);
            if reason.is_some() || current.running {
                self.pause().await;
                continue;
            }
            match self.next_batch().await {
                NextBatch::Wait => self.pause().await,
                NextBatch::Nothing => {}
                NextBatch::Batch(batch) => self.run_batch(batch).await?,
            }
        }
        Ok(())
    }

    /// The pump's end: false when it has to go on, for games queued while the last look ended. Decided under the
    /// queue's lock, so `idle` never sees "not pumping" while such games still wait (in TS nothing could run between
    /// the two), and a game queued right after finds the pump ended and starts a new one.
    fn end_pump(&self) -> bool {
        let wanted = !self.disposed() && (self.deps.enabled)();
        let state = self.state.lock();
        if wanted && !state.pending.is_empty() {
            return false;
        }
        self.pumping.send_replace(false);
        true
    }

    fn kick(self: &Arc<Self>) {
        if self.disposed() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.deps
                .log
                .error("Trim Games failed: no runtime to run on");
            return;
        };
        // Taken only when no pump is going.
        let taken = self.pumping.send_if_modified(|pumping| {
            if *pumping {
                false
            } else {
                *pumping = true;
                true
            }
        });
        if !taken {
            return;
        }
        let this = self.clone();
        runtime.spawn(async move {
            loop {
                match catch_panic_async(this.pump()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => this.deps.log.error_with("Trim Games failed", err),
                    Err(_) => this.deps.log.error("Trim Games failed"),
                }
                if this.end_pump() {
                    break;
                }
                // A look that keeps failing must not hold its thread.
                tokio::task::yield_now().await;
            }
            // Switched on again (with games queued) just as the pump ended.
            if this.has_pending() && !this.disposed() && (this.deps.enabled)() {
                this.kick();
            }
        });
    }

    fn enqueue(self: &Arc<Self>, game_ids: &[String]) {
        if self.disposed() || !(self.deps.enabled)() {
            return;
        }
        let pending = {
            let mut state = self.state.lock();
            for id in game_ids {
                if !state.pending.contains(id) {
                    state.pending.push(id.clone());
                }
            }
            !state.pending.is_empty()
        };
        if pending {
            self.kick();
        }
    }
}

impl AutoTrimService {
    /// Games new to the library (ids from a scan): planned and converted when Trim Games is on.
    pub fn add(&self, game_ids: &[String]) {
        self.inner.enqueue(game_ids);
    }

    /// Trim Games was just switched on: every ROM game already in the library is looked at once (the same gates as
    /// a new game). Called only on that switch, never at start-up.
    pub fn check_library(&self) {
        let inner = &self.inner;
        let ids: Vec<String> = inner
            .deps
            .library
            .games()
            .into_iter()
            .filter(|g| {
                g.source == SourceId::Rom
                    && g.installed
                    && g.rom_path.as_deref().is_some_and(|p| !p.is_empty())
                    && TRIM_PAIRS.contains_key(g.platform_id.as_str())
            })
            .map(|g| g.id)
            .collect();
        if !(inner.deps.enabled)() {
            return;
        }
        inner.deps.log.info(format!(
            "Trim Games: checking {} ROM games in the library",
            ids.len()
        ));
        {
            let mut state = inner.state.lock();
            for id in &ids {
                if !state.pending.contains(id) {
                    state.sweep.insert(id.clone());
                }
            }
        }
        inner.enqueue(&ids);
    }

    /// Every Convert run's status (Settings › Convert's own runs too): what they made is never trimmed back.
    pub fn note_convert_status(&self, status: &ConvertStatus) {
        self.inner.note_outputs(status);
    }

    /// A game downloaded from a paired PC: left as it is (the host's file name is how the two PCs know it).
    pub fn mark_host_download(&self, game_id: &str) {
        let inner = &self.inner;
        let path = inner
            .game_by_id(game_id)
            .and_then(|g| g.rom_path)
            .map(|p| p.to_lowercase())
            .filter(|p| !p.is_empty());
        {
            let mut state = inner.state.lock();
            state.host_downloads.insert(game_id.to_string());
            if let Some(path) = path {
                state.host_paths.insert(path);
            }
        }
        inner.save();
    }

    /// Tests: resolves once the queue is empty, nothing runs and what is remembered is saved.
    pub async fn idle(&self) {
        let mut pumping = self.inner.pumping.subscribe();
        // The sender lives as long as `inner`: the wait cannot fail.
        let _ = pumping.wait_for(|pumping| !*pumping).await;
        let saving = self.inner.saving.lock().clone();
        saving.await;
    }

    pub fn dispose(&self) {
        self.inner.disposed.store(true, Ordering::SeqCst);
        self.inner.clear_queue();
    }
}
