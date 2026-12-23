//! The game page's Upgrade menu (PC games): the service behind upgrade_status / run_upgrade / cancel_upgrade. It puts
//! the six upgrade modules together (docs/research/upgrades/DESIGN.md, MODULE-REPORTS.md): what each upgrade can do
//! for an installed PC game now, and running one action per game at a time with 'upgrades:progress' events.
//!
//! Where things live:
//! - `Upgrades\` beside PlayOut.exe (kept by the installer, build/installer.nsh) holds the downloaded tools and files:
//!   DLLs\ (the vendors' upscaler files), OptiScaler\ (the extracted release), SCSKiller\, DLSS-AiO-Swapper\ and
//!   Tools\ (7-Zip's extractor). When that folder cannot be written, userData\Upgrades is used instead.
//! - userData\upgrades.json keeps the per-game facts: when the shaders were precompiled (or that SCSKiller cannot do
//!   the game), when and with which algorithm the game was compressed, the last folder measure and the last DLL
//!   update; and CompactGUI's per-game savings estimates (refreshed weekly).
//!
//! Speed of upgrade_status: it never downloads a tool. The newest versions (vendor DLLs, OptiScaler) are looked up at
//! most every 12 hours and CompactGUI's database weekly; a lookup gets a couple of seconds and otherwise finishes in
//! the background (the menu shows "not known yet" meanwhile). The GPU is detected once per app run. Measuring a game
//! folder (size, bytes on disk, compression state) can take long on a huge game, so the last measure is kept per game:
//! a measure older than half an hour (or of another folder) is started again in the background and waited for only
//! briefly, so a small game shows fresh numbers at once and a huge one shows the last ones until the next opening. The
//! folder walks (upscaler files, anti-cheat, OptiScaler's manifests) get 3 seconds each and are kept for a few minutes
//! per game; a walk that takes longer shows the last result (anti-cheat "unknown" when there is none).
//!
//! PORT-NOTE: one TypeScript file; the port keeps its parts in submodules: `lookup` (values looked up on the
//! internet), `facts` (upgrades.json), `modules` (the module calls the tests replace), `status` (upgrade_status) and
//! `actions` (run_upgrade).

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use anyhow::anyhow;
use futures::future::{join_all, BoxFuture};
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use playout_shared::types::{Game, PlayOutEvent};
use playout_shared::upgrades::{
    upgrade_of, DllKindSummary, FoundUpscalerDll, GpuInfo, UpgradeAction, UpgradeId,
    UpgradeProgress, UpgradeStatus, UpscalerDllKind, UPGRADES_FOLDER,
};

use super::aio::{AioRelease, SpawnDetached};
use super::compress::{CompactSpawn, CompactSpawnOptions, CompactSpawnResult, FreeSpace};
use super::dlls::{compare_versions, fsr_display_version, is_newer_dll, DllVendor, VendorDll};
use super::optiscaler::OptiScalerRelease;
use super::scskiller::{ScsKillerRelease, SpawnTool};
use crate::emulator_setup::types::ResolvedDownload;
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::services::library_service::LibraryService;
use crate::store::json_store::{JsonStore, JsonStoreOptions};
use crate::system::powershell::ps_quote;
use crate::system::ps_worker::{PsRunOptions, PsRunner};
use crate::util::paths::resolve;
use crate::util::real_fs::{rm, RmOptions};
use crate::util::text::js_trim;

mod actions;
mod facts;
mod lookup;
mod modules;
mod status;

pub use self::modules::{ScannedDll, UpgradeModules, Work};

use self::facts::{normalize_facts, CompactDb, FactsFile, GameFacts, Measure, Savings};
use self::lookup::{race_timeout, start_shared, Lookup, LookupOptions, SharedWork};
use self::status::{WalkCache, WalkGenerations};

/// CompactGUI's community database (per Steam game: how much each algorithm saved).
pub const COMPACT_DATABASE_URL: &str =
    "https://raw.githubusercontent.com/IridiumIO/CompactGUI/database/database.json";

/// The newest versions (vendor DLLs, OptiScaler, SCSKiller, DLSS AiO Swapper) are looked up again after this long.
const RELEASE_MAX_AGE_MS: i64 = 12 * 60 * 60_000;
/// CompactGUI's database is fetched again after this long.
const DATABASE_MAX_AGE_MS: i64 = 7 * 24 * 60 * 60_000;
/// A lookup that failed is not tried again for this long (no hammering while offline).
const LOOKUP_RETRY_MS: i64 = 10 * 60_000;
/// How long upgrade_status waits for a lookup before answering without it (it goes on in the background).
const STATUS_LOOKUP_WAIT_MS: u64 = 2500;
/// A game folder's measure is started again when older than this.
const MEASURE_MAX_AGE_MS: i64 = 30 * 60_000;
/// How long upgrade_status waits for a folder measure before showing the last one.
const STATUS_MEASURE_WAIT_MS: u64 = 1500;
/// A folder measure (PowerShell walking every file) may take this long on a huge game.
const MEASURE_TIMEOUT_MS: u64 = 20 * 60_000;
/// The GPU script loads the PnP module (about a second, more on a slow PC).
const GPU_TIMEOUT_MS: u64 = 30_000;
/// Quick PowerShell checks (drive, free space, signature).
const QUICK_PS_TIMEOUT_MS: u64 = 20_000;
/// Running progress events are sent at most this often (compression reports every file).
const PROGRESS_THROTTLE_MS: i64 = 200;
/// How long upgrade_status waits for each of its folder walks (upscaler files, anti-cheat, OptiScaler).
const STATUS_SCAN_WAIT_MS: u64 = 3000;
/// A folder walk's result is used again for this long (an action on the game drops it sooner).
const WALK_MAX_AGE_MS: i64 = 5 * 60_000;
/// How long dispose waits for the running actions to stop.
const DISPOSE_WAIT_MS: u64 = 5000;

/// What the menu shows for anti-cheat when the folder could not be checked (so the ban warning still shows).
pub fn anti_cheat_unknown() -> String {
    t_main("mainUpgrades.antiCheatUnknown", None)
}

// --- What the service needs ---

/// The library, as far as the upgrades need it (TS `deps.library`).
pub trait UpgradesLibrary: Send + Sync {
    fn get_game(&self, id: &str) -> Option<Game>;
}

impl UpgradesLibrary for LibraryService {
    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }
}

/// The clock: milliseconds since 1970.
pub type Now = Arc<dyn Fn() -> i64 + Send + Sync>;
/// `fetchJson(url)`.
pub type FetchJsonFn = Arc<dyn Fn(&str) -> Work<Value> + Send + Sync>;
/// `fetchText(url)`.
pub type FetchTextFn = Arc<dyn Fn(&str) -> Work<String> + Send + Sync>;
/// `verifySigner(path, expectedSigner, companyName?)`.
pub type VerifySignerFn =
    Arc<dyn Fn(&Path, &str, Option<&str>) -> BoxFuture<'static, bool> + Send + Sync>;

/// `UpgradesServiceDeps.paths`.
#[derive(Debug, Clone)]
pub struct UpgradesServiceDepsPaths {
    /// `<folder of PlayOut.exe>\Upgrades` (UPGRADES_FOLDER).
    pub upgrades_dir: PathBuf,
    /// Used when `upgrades_dir` cannot be written (PlayOut in a protected folder): userData\Upgrades.
    pub fallback_upgrades_dir: Option<PathBuf>,
    /// userData\upgrades.json: the per-game facts.
    pub facts_file: PathBuf,
}

/// `UpgradesServiceDeps.http`: HTTPS through the emulator setup's helpers (User-Agent, retries, https only, size and
/// SHA-256 checks).
#[derive(Clone)]
pub struct UpgradesServiceDepsHttp {
    pub fetch_json: FetchJsonFn,
    pub fetch_text: FetchTextFn,
    /// Downloads `d` into `dir` as `<dir>/<d.file_name>` (checked against d.size and d.sha256); returns its path. The
    /// token stops it (the player stopped the upgrade).
    #[allow(clippy::type_complexity)]
    pub download: Arc<
        dyn Fn(ResolvedDownload, &Path, Option<CancellationToken>) -> Work<PathBuf> + Send + Sync,
    >,
}

/// `UpgradesServiceDeps.archive`: unpacks a zip or 7z archive (extract_archive with 7-Zip's extractor).
#[derive(Clone)]
pub struct UpgradesServiceDepsArchive {
    /// Unpacks `file` into `dest_dir`; 7-Zip's extractor is kept in `tools_dir`: `(file, dest_dir, tools_dir)`.
    #[allow(clippy::type_complexity)]
    pub extract: Arc<dyn Fn(&Path, &Path, &Path) -> Work<()> + Send + Sync>,
}

/// What the upgrades service needs from the app.
#[derive(Clone)]
pub struct UpgradesServiceDeps {
    pub library: Arc<dyn UpgradesLibrary>,
    /// The game is running now (upgrades are refused meanwhile).
    pub is_game_running: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub events: EventBus,
    pub log: Logger,
    pub paths: UpgradesServiceDepsPaths,
    pub http: UpgradesServiceDepsHttp,
    /// Quick PowerShell scripts (GPU, drive, free space, signatures).
    pub powershell: Arc<dyn PsRunner>,
    /// Folder measures (they can take minutes); default `powershell`. The app passes a small pool (ps_pool), so the
    /// quick checks stay quick and one game's measure never waits behind another's.
    pub measure_powershell: Option<Arc<dyn PsRunner>>,
    pub archive: UpgradesServiceDepsArchive,
    /// SCSKiller's command line (scskiller spawn_tool).
    pub spawn_tool: SpawnTool,
    /// DLSS AiO Swapper's start (aio spawn_detached).
    pub spawn_detached: SpawnDetached,
    /// compact.exe with its output streamed and a kill on abort (spawn_compact).
    pub spawn_compact: CompactSpawn,
    /// True when the file carries a valid Authenticode signature by the expected signer (verify_signer).
    pub verify_signer: VerifySignerFn,
    /// Whether a program (by its file name, "x.exe") is running; lets DLSS AiO Swapper's library be updated.
    pub is_process_running: Option<Arc<dyn Fn(&str) -> BoxFuture<'static, bool> + Send + Sync>>,
    /// SHA-256 of a file (lower-case hex); default: streamed.
    pub sha256_file: Option<Arc<dyn Fn(&Path) -> Work<String> + Send + Sync>>,
    /// Free bytes on a folder's drive; default: a PowerShell DriveInfo query.
    pub free_space: Option<FreeSpace>,
    pub now: Option<Now>,
    /// Tests: module functions to replace (`UpgradeModules { scan_dlls: .., ..Default::default() }`).
    pub modules: Option<UpgradeModules>,
    /// Tests: how long upgrade_status waits for a lookup / a measure / a folder walk.
    pub lookup_wait_ms: Option<u64>,
    pub measure_wait_ms: Option<u64>,
    pub scan_wait_ms: Option<u64>,
}

/// `upgradeStatus`'s options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpgradeStatusOptions {
    /// The compression state comes from a measure of the folder now, never from a kept one (Compress games
    /// automatically: a game reinstalled since PlayOut compressed it).
    pub fresh_measure: Option<bool>,
}

// --- Texts and versions ---

/// Bytes as the player reads them ("41.2 GB", "820 MB").
pub fn format_size(bytes: i64) -> String {
    const GB: i128 = 1 << 30;
    const MB: i128 = 1 << 20;
    let bytes = i128::from(bytes);
    if bytes >= GB {
        // `toFixed(1)`: the nearest tenth, a tie going up.
        let tenths = (bytes * 10 + GB / 2) / GB;
        return format!("{}.{} GB", tenths / 10, tenths % 10);
    }
    format!("{} MB", ((bytes + MB / 2).div_euclid(MB)).max(1))
}

fn dll_name(kind: UpscalerDllKind) -> &'static str {
    match kind {
        UpscalerDllKind::Dlss => "DLSS",
        UpscalerDllKind::Dlssg => "DLSS Frame Generation",
        UpscalerDllKind::Dlssd => "DLSS Ray Reconstruction",
        UpscalerDllKind::FsrDx12 => "FSR",
        UpscalerDllKind::FsrVk => "FSR (Vulkan)",
        UpscalerDllKind::Xess => "XeSS",
        UpscalerDllKind::XessDx11 => "XeSS (DirectX 11)",
        UpscalerDllKind::XessFg => "XeSS Frame Generation",
        UpscalerDllKind::Xell => "XeLL",
    }
}

/// A file version as the player knows it: FSR's own version, else without a trailing ".0" ("310.9.16").
pub fn display_version(kind: UpscalerDllKind, version: &str) -> String {
    if matches!(kind, UpscalerDllKind::FsrDx12 | UpscalerDllKind::FsrVk) {
        if let Some(fsr) = fsr_display_version(version) {
            return fsr;
        }
    }
    version.strip_suffix(".0").unwrap_or(version).to_string()
}

/// The newest official file per kind (TS `Partial<Record<UpscalerDllKind, VendorDll>>`).
pub type VendorFiles = IndexMap<UpscalerDllKind, VendorDll>;

/// A found file's version, when it could be read.
fn readable(f: &FoundUpscalerDll) -> Option<&str> {
    f.version.as_deref().filter(|v| !v.is_empty())
}

/// True when a found file can take the newest official one (DLSS 1 files and unreadable versions cannot).
fn can_update(f: &FoundUpscalerDll, newest: Option<&VendorDll>) -> bool {
    let (Some(version), Some(newest)) = (readable(f), newest) else {
        return false;
    };
    if f.kind == UpscalerDllKind::Dlss && compare_versions(version, "2.0") < 0 {
        return false;
    }
    is_newer_dll(f.kind, version, &newest.version)
}

/// The DLL row's summary per kind found (in the order found): the game's version (the oldest file that can be updated,
/// else the oldest readable one), the newest official one, both as the player knows them, and whether a file can take
/// it. Only `own` files (the game's, not OptiScaler's) count as updatable.
pub fn dll_kind_summaries<F, O>(found: &[F], own: &[O], newest: &VendorFiles) -> Vec<DllKindSummary>
where
    F: Borrow<FoundUpscalerDll>,
    O: Borrow<FoundUpscalerDll>,
{
    fn oldest<'a>(files: impl Iterator<Item = &'a FoundUpscalerDll>) -> Option<&'a str> {
        // `min_by` keeps the first of equal versions, as a stable sort's first element is.
        files
            .filter_map(readable)
            .min_by(|a, b| compare_versions(a, b).cmp(&0))
    }
    let found = || found.iter().map(Borrow::borrow);
    let kinds: IndexSet<UpscalerDllKind> = found().map(|f| f.kind).collect();
    kinds
        .into_iter()
        .map(|kind| {
            let file = newest.get(&kind);
            let updatable: Vec<&FoundUpscalerDll> = own
                .iter()
                .map(Borrow::borrow)
                .filter(|f: &&FoundUpscalerDll| f.kind == kind && can_update(f, file))
                .collect();
            let version = oldest(updatable.iter().copied())
                .or_else(|| oldest(found().filter(|f| f.kind == kind)));
            DllKindSummary {
                kind,
                version: version.map(|v| display_version(kind, v)),
                latest: file.map(|f| display_version(kind, &f.version)),
                updatable: !updatable.is_empty(),
            }
        })
        .collect()
}

// --- Signatures ---

/// Parses a certificate subject ("CN=X, O=\"Y, Inc.\", C=US") into its parts (names upper-cased).
pub fn parse_subject(subject: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    // Every delimiter is ASCII, so the byte positions below always fall between characters.
    let bytes = subject.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while matches!(bytes.get(i), Some(b' ' | b',')) {
            i += 1;
        }
        let Some(eq) = subject[i..].find('=').map(|at| i + at) else {
            break;
        };
        let key = js_trim(&subject[i..eq]).to_uppercase();
        i = eq + 1;
        let value = if bytes.get(i) == Some(&b'"') {
            i += 1;
            let mut value = String::new();
            loop {
                let Some(quote) = subject[i..].find('"').map(|at| i + at) else {
                    value.push_str(&subject[i..]);
                    i = bytes.len();
                    break;
                };
                value.push_str(&subject[i..quote]);
                if bytes.get(quote + 1) == Some(&b'"') {
                    value.push('"');
                    i = quote + 2;
                } else {
                    i = quote + 1;
                    break;
                }
            }
            i = subject[i..].find(',').map_or(bytes.len(), |at| i + at);
            value
        } else {
            let end = subject[i..].find(',').map_or(bytes.len(), |at| i + at);
            let value = js_trim(&subject[i..end]).to_string();
            i = end;
            value
        };
        out.push((key, value));
    }
    out
}

static INC_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\s\x{FEFF},]*(?-u:\b)(?:inc|incorporated)\.?$").expect("static regex")
});
static END_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\s\x{FEFF}.,]+$").expect("static regex"));
static SPACES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\s\x{FEFF}]+").expect("static regex"));

/// An organisation name compared loosely: case, spaces and a trailing ", Inc." do not matter.
fn org_key(name: &str) -> String {
    let lower = js_trim(name).to_lowercase();
    let no_inc = INC_SUFFIX.replace(&lower, "");
    let no_end = END_PUNCTUATION.replace(&no_inc, "");
    SPACES.replace_all(&no_end, " ").into_owned()
}

/// True when a signature check's result ({ status, subject, company }) is a valid signature by `expected_signer` (its
/// certificate's O= or CN=) and, when `company_name` is given, the file's CompanyName is that company. AMD signs as
/// "Advanced Micro Devices" while the pinned name is "Advanced Micro Devices, Inc.", so ", Inc." is ignored.
pub fn signature_matches(
    result: Option<&Value>,
    expected_signer: &str,
    company_name: Option<&str>,
) -> bool {
    let text = |key: &str| result.and_then(|r| r.get(key)).and_then(Value::as_str);
    if text("status") != Some("Valid") {
        return false;
    }
    let Some(subject) = text("subject") else {
        return false;
    };
    let want = org_key(expected_signer);
    let signed = parse_subject(subject)
        .iter()
        .any(|(k, v)| (k == "O" || k == "CN") && org_key(v) == want);
    if !signed {
        return false;
    }
    match company_name {
        None => true,
        Some(company) => text("company").is_some_and(|c| org_key(c) == org_key(company)),
    }
}

/// The PowerShell reading a file's Authenticode signature and CompanyName (the path travels single-quoted).
pub fn signature_script(path: impl AsRef<Path>) -> String {
    let p = ps_quote(&path.as_ref().to_string_lossy());
    [
        format!("$s = Get-AuthenticodeSignature -LiteralPath {p}").as_str(),
        "$company = $null",
        &format!("try {{ $company = (Get-Item -LiteralPath {p}).VersionInfo.CompanyName }} catch {{ }}"),
        "[pscustomobject]@{ status = [string]$s.Status; subject = $(if ($s.SignerCertificate) { $s.SignerCertificate.Subject } else { $null }); company = $company }",
    ]
    .join("\n")
}

/// The real verify_signer: Get-AuthenticodeSignature through `ps`, then signature_matches. Never fails (a failed check
/// is false).
pub async fn verify_signer(
    ps: &dyn PsRunner,
    path: impl AsRef<Path>,
    expected_signer: &str,
    company_name: Option<&str>,
) -> bool {
    let script = signature_script(path);
    match ps.run(&script, timeout(QUICK_PS_TIMEOUT_MS)).await {
        Ok(result) => signature_matches(Some(&result), expected_signer, company_name),
        Err(_) => false,
    }
}

fn timeout(ms: u64) -> Option<PsRunOptions> {
    Some(PsRunOptions {
        timeout_ms: Some(ms),
    })
}

// --- compact.exe ---

/// CREATE_NO_WINDOW (`windowsHide: true`).
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// compact.exe for compress_folder / uncompress_folder: no shell, no window, its output handed over as it arrives
/// (decoded as Latin-1: only the lines are counted), killed when `signal` aborts (code None then).
pub fn spawn_compact(
    file: &str,
    args: &[String],
    options: CompactSpawnOptions,
) -> BoxFuture<'static, anyhow::Result<CompactSpawnResult>> {
    let mut command = tokio::process::Command::new(file);
    command
        .args(args)
        .current_dir(&options.cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    async move {
        Ok(CompactSpawnResult {
            code: run_compact(command, options).await,
        })
    }
    .boxed()
}

async fn run_compact(
    mut command: tokio::process::Command,
    options: CompactSpawnOptions,
) -> Option<i32> {
    let signal = &options.signal;
    if signal.is_cancelled() {
        return None;
    }
    let mut child = command.spawn().ok()?;
    crate::util::child_job::end_with_playout(&child);
    let mut stdout = child.stdout.take();
    // Read to its end so a full pipe never holds compact.exe up; nothing in it is used.
    let mut stderr = child.stderr.take();
    let drain = async {
        if let Some(stderr) = &mut stderr {
            let _ = tokio::io::copy(stderr, &mut tokio::io::sink()).await;
        }
    };
    let read = async {
        let Some(stdout) = &mut stdout else { return };
        let mut chunk = vec![0u8; 16 * 1024];
        while let Ok(n) = stdout.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            // Latin-1: every byte is the character of that number.
            let text: String = chunk[..n].iter().map(|b| char::from(*b)).collect();
            (options.on_stdout)(&text);
        }
    };
    let run = async {
        let wait = async {
            let mut killed = false;
            loop {
                tokio::select! {
                    status = child.wait() => break status.ok().and_then(|s| s.code()),
                    () = signal.cancelled(), if !killed => {
                        killed = true;
                        let _ = child.start_kill();
                    }
                }
            }
        };
        // 'close': the program ended and its output was read.
        tokio::join!(wait, read, drain).0
    };
    let code = run.await;
    if signal.is_cancelled() {
        None
    } else {
        code
    }
}

// --- Files and paths ---

async fn sha256_of_file(file: &Path) -> anyhow::Result<String> {
    let mut file = tokio::fs::File::open(file).await?;
    let mut hash = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut chunk).await?;
        if n == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(&chunk[..n]);
    }
}

async fn is_directory(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|s| s.is_dir())
}

async fn file_exists(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|s| s.is_file())
}

fn same_path(a: &str, b: &str) -> bool {
    let key = |p: &str| resolve(p).to_string_lossy().to_lowercase();
    a == b || key(a) == key(b)
}

/// A path inside the game compared loosely: either slash, any letter case.
fn rel_key(rel_path: &str) -> String {
    rel_path
        .split(['\\', '/'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect::<Vec<_>>()
        .join("/")
        .to_lowercase()
}

/// A file named by its path inside the game (TS `{ relPath: string }`).
pub trait HasRelPath {
    fn rel_path(&self) -> &str;
}

impl HasRelPath for FoundUpscalerDll {
    fn rel_path(&self) -> &str {
        &self.rel_path
    }
}

impl HasRelPath for ScannedDll {
    fn rel_path(&self) -> &str {
        &self.dll.rel_path
    }
}

/// The found upscaler files that are the game's own, not files an OptiScaler install added or replaced (`theirs`, from
/// opti_scaler_files). The DLL update never touches OptiScaler's files: it would back them up as the game's own, and
/// removing OptiScaler and restoring the DLLs would then leave OptiScaler's files in the game.
pub fn not_opti_scalers<T: HasRelPath + Clone, S: AsRef<str>>(found: &[T], theirs: &[S]) -> Vec<T> {
    let keys: HashSet<String> = theirs.iter().map(|t| rel_key(t.as_ref())).collect();
    found
        .iter()
        .filter(|f| keys.is_empty() || !keys.contains(&rel_key(f.rel_path())))
        .cloned()
        .collect()
}

/// `<exe_dir>\Upgrades`: where the upgrades keep their tools (kept by the installer's update).
pub fn upgrades_dir_beside(exe_dir: impl AsRef<Path>) -> PathBuf {
    exe_dir.as_ref().join(UPGRADES_FOLDER)
}

// --- The service ---

/// The newest vendor files, and whether every vendor answered (a partial answer is asked again soon).
#[derive(Debug, Clone)]
struct VendorLookup {
    files: VendorFiles,
    complete: bool,
}

/// A running action.
struct Job {
    upgrade: UpgradeId,
    controller: CancellationToken,
    /// Cancelled (a token as a flag to wait for) once the action has ended.
    done: CancellationToken,
}

/// The measures of game folders running now, and what makes one outdated.
#[derive(Default)]
struct Measures {
    next: u64,
    running: HashMap<String, (u64, SharedWork<Option<Measure>>)>,
    /// Bumped per game when its folder changed under a compress / uncompress: a measure started before that is
    /// outdated when it ends, so it is not kept.
    generation: HashMap<String, u64>,
}

struct Inner {
    library: Arc<dyn UpgradesLibrary>,
    is_game_running: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    events: EventBus,
    log: Logger,
    paths: UpgradesServiceDepsPaths,
    http: UpgradesServiceDepsHttp,
    powershell: Arc<dyn PsRunner>,
    measure_ps: Arc<dyn PsRunner>,
    archive: UpgradesServiceDepsArchive,
    spawn_tool: SpawnTool,
    spawn_detached: SpawnDetached,
    spawn_compact: CompactSpawn,
    verify_signer: VerifySignerFn,
    is_process_running: Option<Arc<dyn Fn(&str) -> BoxFuture<'static, bool> + Send + Sync>>,
    sha256_file: Arc<dyn Fn(&Path) -> Work<String> + Send + Sync>,
    free_space: FreeSpace,
    now: Now,
    m: UpgradeModules,
    lookup_wait: u64,
    measure_wait: u64,
    scan_wait: u64,

    disposed: AtomicBool,
    /// In the order the actions started.
    jobs: Mutex<IndexMap<String, Job>>,
    measures: Mutex<Measures>,
    store: JsonStore<FactsFile>,
    /// The facts file was read (or could not be: then the facts start empty).
    loaded: OnceCell<()>,
    /// The tools folder: beside PlayOut.exe when it can be written, else under userData.
    dir: OnceCell<PathBuf>,
    /// The graphics card, detected once per app run (a failure is tried again at the next status).
    gpu: Mutex<Option<SharedWork<Option<GpuInfo>>>>,

    vendor_dlls: Lookup<VendorLookup>,
    optiscaler_release: Lookup<Option<OptiScalerRelease>>,
    scs_killer_release: Lookup<Option<ScsKillerRelease>>,
    aio_release: Lookup<Option<AioRelease>>,
    compact_db: OnceCell<Lookup<Savings>>,

    walk_gen: WalkGenerations,
    anti_cheat_walks: WalkCache<super::anticheat::AntiCheatScan>,
    dll_walks: WalkCache<Vec<ScannedDll>>,
    opti_install_walks: WalkCache<Option<playout_shared::upgrades::OptiScalerStateInstalled>>,
    opti_files_walks: WalkCache<Vec<String>>,
}

/// The upgrades service (TS `UpgradesService`).
pub struct UpgradesService {
    inner: Arc<Inner>,
}

/// JavaScript's `Number(value)` of a script's answer, for the values a script can give.
fn js_number(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => match js_trim(s) {
            "" => 0.0,
            s => s.parse().unwrap_or(f64::NAN),
        },
        _ => f64::NAN,
    }
}

/// The default free_space: a PowerShell DriveInfo query.
fn free_space_query(ps: Arc<dyn PsRunner>) -> FreeSpace {
    Arc::new(move |dir: &Path| {
        let ps = ps.clone();
        let script = format!(
            "$d = New-Object System.IO.DriveInfo ([System.IO.Path]::GetPathRoot({}))\n[double]$d.AvailableFreeSpace",
            ps_quote(&dir.to_string_lossy())
        );
        async move {
            let out = ps.run(&script, timeout(QUICK_PS_TIMEOUT_MS)).await?;
            let n = js_number(&out);
            Ok((n.is_finite() && n >= 0.0).then_some(n as i64))
        }
        .boxed()
    })
}

pub fn create_upgrades_service(deps: UpgradesServiceDeps) -> UpgradesService {
    let m = deps.modules.unwrap_or_default();
    let log = deps.log;
    let now: Now = deps
        .now
        .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
    let fetch_json = &deps.http.fetch_json;

    fn release_options<T>(name: &'static str, now: &Now, log: &Logger) -> LookupOptions<T> {
        LookupOptions {
            max_age_ms: RELEASE_MAX_AGE_MS,
            max_age_of: None,
            now: now.clone(),
            log: log.clone(),
            name,
            initial: None,
            on_loaded: None,
        }
    }
    /// A lookup of a release: `latest(fetch_json)`.
    fn release_lookup<T: Clone + Send + Sync + 'static>(
        latest: &Arc<dyn Fn(FetchJsonFn) -> Work<Option<T>> + Send + Sync>,
        fetch_json: &FetchJsonFn,
        options: LookupOptions<Option<T>>,
    ) -> Lookup<Option<T>> {
        let (latest, fetch_json) = (latest.clone(), fetch_json.clone());
        Lookup::new(
            Arc::new(move |_previous| latest(fetch_json.clone())),
            options,
        )
    }

    let vendor_dlls = Lookup::new(
        {
            let (latest, fetch_json, log) = (
                m.latest_vendor_dlls.clone(),
                fetch_json.clone(),
                log.clone(),
            );
            Arc::new(move |previous: Option<VendorLookup>| {
                let failed = Arc::new(AtomicBool::new(false));
                let on_vendor_failed = {
                    let (failed, log) = (failed.clone(), log.clone());
                    Arc::new(move |vendor: DllVendor, err: &anyhow::Error| {
                        failed.store(true, Ordering::SeqCst);
                        log.warn(format!(
                            "vendor DLLs: {vendor} could not be looked up: {err}"
                        ));
                    })
                };
                let work = latest(fetch_json.clone(), on_vendor_failed);
                async move {
                    let files = work.await?;
                    // Every vendor failing (offline) is a failure, not "no files": tried again later.
                    if files.is_empty() {
                        return Err(anyhow!("no vendor could be reached"));
                    }
                    if !failed.load(Ordering::SeqCst) {
                        return Ok(VendorLookup {
                            files,
                            complete: true,
                        });
                    }
                    // Some vendor failed: its files from the last answer stay (when there was one), and the answer is
                    // kept only briefly, so that vendor is asked again soon instead of in 12 hours.
                    let mut merged = previous.map(|p| p.files).unwrap_or_default();
                    merged.extend(files);
                    Ok(VendorLookup {
                        files: merged,
                        complete: false,
                    })
                }
                .boxed()
            })
        },
        LookupOptions {
            max_age_of: Some(|v: &VendorLookup| {
                if v.complete {
                    RELEASE_MAX_AGE_MS
                } else {
                    LOOKUP_RETRY_MS
                }
            }),
            ..release_options("vendor DLLs", &now, &log)
        },
    );
    let optiscaler_release = release_lookup(
        &m.latest_opti_scaler,
        fetch_json,
        release_options("OptiScaler", &now, &log),
    );
    let scs_killer_release = release_lookup(
        &m.latest_scs_killer,
        fetch_json,
        release_options("SCSKiller", &now, &log),
    );
    let aio_release = release_lookup(
        &m.latest_aio_swapper,
        fetch_json,
        release_options("DLSS AiO Swapper", &now, &log),
    );

    let store = JsonStore::new(
        JsonStoreOptions::new(&deps.paths.facts_file, FactsFile::default)
            .normalize(normalize_facts)
            .debounce_ms(500),
    );
    UpgradesService {
        inner: Arc::new(Inner {
            library: deps.library,
            is_game_running: deps.is_game_running,
            events: deps.events,
            log,
            paths: deps.paths,
            http: deps.http,
            measure_ps: deps
                .measure_powershell
                .unwrap_or_else(|| deps.powershell.clone()),
            archive: deps.archive,
            spawn_tool: deps.spawn_tool,
            spawn_detached: deps.spawn_detached,
            spawn_compact: deps.spawn_compact,
            verify_signer: deps.verify_signer,
            is_process_running: deps.is_process_running,
            sha256_file: deps.sha256_file.unwrap_or_else(|| {
                Arc::new(|file: &Path| {
                    let file = file.to_path_buf();
                    async move { sha256_of_file(&file).await }.boxed()
                })
            }),
            free_space: deps
                .free_space
                .unwrap_or_else(|| free_space_query(deps.powershell.clone())),
            powershell: deps.powershell,
            now,
            m,
            lookup_wait: deps.lookup_wait_ms.unwrap_or(STATUS_LOOKUP_WAIT_MS),
            measure_wait: deps.measure_wait_ms.unwrap_or(STATUS_MEASURE_WAIT_MS),
            scan_wait: deps.scan_wait_ms.unwrap_or(STATUS_SCAN_WAIT_MS),
            disposed: AtomicBool::new(false),
            jobs: Mutex::new(IndexMap::new()),
            measures: Mutex::new(Measures::default()),
            store,
            loaded: OnceCell::new(),
            dir: OnceCell::new(),
            gpu: Mutex::new(None),
            vendor_dlls,
            optiscaler_release,
            scs_killer_release,
            aio_release,
            compact_db: OnceCell::new(),
            walk_gen: WalkGenerations::default(),
            anti_cheat_walks: WalkCache::new("anti-cheat"),
            dll_walks: WalkCache::new("upscaler files"),
            opti_install_walks: WalkCache::new("OptiScaler"),
            opti_files_walks: WalkCache::new("OptiScaler's files"),
        }),
    }
}

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    /// `new Date(now()).toISOString()`.
    fn now_iso(&self) -> String {
        chrono::DateTime::from_timestamp_millis(self.now())
            .unwrap_or_default()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    // --- The facts file ---

    /// PORT-NOTE: TS started reading the file when the service was made; here the first one who needs it reads it.
    async fn load_facts(&self) {
        self.loaded
            .get_or_init(|| async {
                if let Err(err) = self.store.load().await {
                    self.log
                        .warn(format!("upgrades.json could not be read: {err}"));
                }
            })
            .await;
    }

    async fn facts_of(&self, game_id: &str) -> GameFacts {
        self.load_facts().await;
        self.store
            .read(|d| d.games.get(game_id).cloned())
            .unwrap_or_default()
    }

    async fn set_facts(&self, game_id: &str, change: impl FnOnce(&mut GameFacts)) {
        self.load_facts().await;
        self.store
            .mutate(|d| change(d.games.entry(game_id.to_string()).or_default()));
    }

    /// The tools folder: beside PlayOut.exe when it can be written, else under userData.
    async fn upgrades_dir(&self) -> anyhow::Result<&Path> {
        let dir = self
            .dir
            .get_or_try_init(|| async {
                let preferred = &self.paths.upgrades_dir;
                let written: std::io::Result<()> = async {
                    tokio::fs::create_dir_all(preferred).await?;
                    let probe =
                        preferred.join(format!(".playout-write-test-{}", std::process::id()));
                    tokio::fs::write(&probe, "").await?;
                    let force = RmOptions {
                        force: true,
                        ..RmOptions::default()
                    };
                    rm(&probe, force).await
                }
                .await;
                let Err(err) = written else {
                    return Ok(preferred.clone());
                };
                let Some(fallback) = &self.paths.fallback_upgrades_dir else {
                    return Err(anyhow::Error::from(err));
                };
                self.log.warn(format!(
                    "{} cannot be written ({err}); using {}",
                    preferred.display(),
                    fallback.display()
                ));
                tokio::fs::create_dir_all(fallback).await?;
                Ok(fallback.clone())
            })
            .await?;
        Ok(dir)
    }

    // --- CompactGUI's database ---

    async fn compact_db(&self) -> &Lookup<Savings> {
        self.compact_db
            .get_or_init(|| async {
                self.load_facts().await;
                let saved = self.store.read(|d| d.compact_db.clone());
                let fetch_text = self.http.fetch_text.clone();
                let store = self.store.clone();
                Lookup::new(
                    Arc::new(move |_previous| {
                        let text = fetch_text(COMPACT_DATABASE_URL);
                        async move { status::savings_of(&text.await?) }.boxed()
                    }),
                    LookupOptions {
                        max_age_ms: DATABASE_MAX_AGE_MS,
                        max_age_of: None,
                        now: self.now.clone(),
                        log: self.log.clone(),
                        name: "CompactGUI's database",
                        initial: saved.map(|db| (db.savings, db.fetched_at)),
                        on_loaded: Some(Arc::new(move |savings: &Savings, at| {
                            store.mutate(|d| {
                                d.compact_db = Some(CompactDb {
                                    fetched_at: at,
                                    savings: savings.clone(),
                                });
                            });
                        })),
                    },
                )
            })
            .await
    }

    // --- Small answers ---

    fn game_of(&self, game_id: &str) -> anyhow::Result<Game> {
        self.library
            .get_game(game_id)
            .ok_or_else(|| anyhow!("Unknown game"))
    }

    fn busy_for(&self, game_id: &str) -> Option<UpgradeId> {
        self.jobs.lock().get(game_id).map(|job| job.upgrade)
    }

    fn emit(&self, p: UpgradeProgress) {
        self.events.emit(PlayOutEvent::UpgradesProgress(p));
    }
}

impl UpgradesService {
    /// The game's Upgrade menu status.
    pub async fn upgrade_status(
        &self,
        game_id: &str,
        opts: Option<UpgradeStatusOptions>,
    ) -> anyhow::Result<UpgradeStatus> {
        let game = self.inner.game_of(game_id)?;
        let fresh_measure = opts.and_then(|o| o.fresh_measure).unwrap_or(false);
        Ok(self.inner.status_of(&game, fresh_measure).await)
    }

    /// Starts an action (progress comes as 'upgrades:progress') and returns the status with it running.
    pub async fn run_upgrade(
        &self,
        game_id: &str,
        action: UpgradeAction,
    ) -> anyhow::Result<UpgradeStatus> {
        let inner = &self.inner;
        if inner.disposed.load(Ordering::SeqCst) {
            return Err(anyhow!(t_main("mainUpgrades.closing", None)));
        }
        let game = inner.game_of(game_id)?;
        let already_running = || anyhow!(t_main("mainUpgrades.alreadyRunning", None));
        if inner.busy_for(game_id).is_some() {
            return Err(already_running());
        }
        if let Some(blocked) = inner.blocked_reason(&game).await {
            return Err(anyhow!(blocked));
        }
        let (controller, done) = (CancellationToken::new(), CancellationToken::new());
        {
            // Looked at and taken in one go: of two callers at once only one starts.
            let mut jobs = inner.jobs.lock();
            if jobs.contains_key(game_id) {
                return Err(already_running());
            }
            jobs.insert(
                game_id.to_string(),
                Job {
                    upgrade: upgrade_of(&action),
                    controller: controller.clone(),
                    done: done.clone(),
                },
            );
        }
        inner.start_job(&game, action, controller, done);
        Ok(inner.status_of(&game, false).await)
    }

    pub async fn cancel_upgrade(&self, game_id: &str) {
        let controller = self
            .inner
            .jobs
            .lock()
            .get(game_id)
            .map(|job| job.controller.clone());
        if let Some(controller) = controller {
            controller.cancel();
        }
    }

    /// The upgrade running for the game now, else None. While one runs it may be rewriting the game's files: Play,
    /// PeerParty and deleting the game are refused meanwhile (upgrade_running_message).
    pub fn busy_for(&self, game_id: &str) -> Option<UpgradeId> {
        self.inner.busy_for(game_id)
    }

    /// Whether an upgrade runs for any game now (Compress games automatically waits meanwhile).
    pub fn any_busy(&self) -> bool {
        !self.inner.jobs.lock().is_empty()
    }

    /// Stops running actions and saves the facts file.
    pub async fn dispose(&self) {
        self.inner.disposed.store(true, Ordering::SeqCst);
        let running: Vec<(CancellationToken, CancellationToken)> = self
            .inner
            .jobs
            .lock()
            .values()
            .map(|job| (job.controller.clone(), job.done.clone()))
            .collect();
        for (controller, _) in &running {
            controller.cancel();
        }
        let ended = join_all(running.iter().map(|(_, done)| done.cancelled())).map(|_| ());
        race_timeout(ended, DISPOSE_WAIT_MS, ()).await;
        self.inner.load_facts().await;
        self.inner.store.flush().await;
    }
}
