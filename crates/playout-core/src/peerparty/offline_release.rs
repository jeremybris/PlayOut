//! Offline Mode's own PeerParty (Settings > Library): code-reviewer-x/PeerParty, a fork of MaximumFreak/PeerParty
//! (MIT), used for nothing else. LAN play and split-screen keep the MaximumFreak copy (release.rs). The fork publishes
//! one release, the rolling `nightly` tag its own GitHub Actions rebuild; it is downloaded into
//! `<userData>/PeerPartyOffline` when Offline Mode is first needed, and checked against the release's .sha256 file and
//! GitHub's own SHA-256 of the asset (each one the release gives must match; at least one is needed). Windows gets
//! `peerparty.exe`; Linux `peerparty-linux-x86_64.tar.gz`, whose `peerparty` (the Linux launcher) and `peerparty.exe`
//! (the Windows build it runs inside Proton, looked for beside it) are unpacked side by side and made executable.
//! Since the tag never changes, a newer build is told by the asset's digest; it is looked for at most once a day (and
//! whenever Offline Mode is turned on), never at Play (the player may really be offline) and never while a PeerParty
//! of ours runs (checked again once a download is done, as a Play may have started the copy meanwhile). A failed check
//! keeps the copy there and, once it got as far as the download, waits a day like a good one. Only a generic
//! User-Agent is sent.
//!
//! Port of `src/main/peerparty/offline-release.ts`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::peerparty::{PeerPartyProgress, PeerPartyProgressPhase};
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::Instant;

use super::release::{
    digest_hex, download_to, fetch_checksum, hash_file, is_file, parse_checksum, rename_into_place,
    BusyFn, DownloadToOptions, NowFn, ProgressFn, ReleaseAsset, UPDATE_CHECK_MS, USER_AGENT,
};
use crate::achievements::scan_scheduler::date_parse_ms;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::metadata_cloud::github::{default_fetch, Fetch, FetchRequest, FetchResponse};
use crate::util::fs::{error_code, node_platform, RenameFn};
use crate::util::real_fs::{rm, RmOptions};
use crate::util::tar::{read_tar_gz_entries, ReadTarGzEntriesOptions};

pub const OFFLINE_RELEASE_URL: &str =
    "https://api.github.com/repos/code-reviewer-x/PeerParty/releases/tags/nightly";
pub const OFFLINE_RECORD_NAME: &str = "playout-peerparty-offline.json";
/// The folder the Linux tarball keeps its files in.
pub const OFFLINE_TAR_DIR: &str = "peerparty-linux-x86_64";
pub const OFFLINE_NOTICES: &str = "THIRD-PARTY-NOTICES.md";
/// A Play waiting for a first download asks GitHub this long at most.
const PLAY_LOOKUP_TIMEOUT_MS: u64 = 15_000;
const REFRESH_LOOKUP_TIMEOUT_MS: u64 = 60_000;
/// What `AbortSignal.timeout()` rejects a request with.
const TIMEOUT_MESSAGE: &str = "The operation was aborted due to timeout";

const MZ: &[u8] = b"MZ";
const ELF: &[u8] = &[0x7f, 0x45, 0x4c, 0x46];

/// `fs.rm(path, { force: true })`.
const RM_FORCE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

/// `OfflineAsset.kind`: 'exe': the asset is the program; 'tar': a .tar.gz holding it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OfflineAssetKind {
    #[serde(rename = "exe")]
    Exe,
    #[serde(rename = "tar")]
    Tar,
}

impl OfflineAssetKind {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            OfflineAssetKind::Exe => "exe",
            OfflineAssetKind::Tar => "tar",
        }
    }
}

impl FromStr for OfflineAssetKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "exe" => Ok(OfflineAssetKind::Exe),
            "tar" => Ok(OfflineAssetKind::Tar),
            other => Err(anyhow::anyhow!("not an OfflineAsset kind: {other}")),
        }
    }
}

impl fmt::Display for OfflineAssetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The release asset Offline Mode uses on a system, and the program PlayOut starts from it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OfflineAsset {
    pub name: String,
    pub checksum: String,
    /// 'exe': the asset is the program; 'tar': a .tar.gz holding it.
    pub kind: OfflineAssetKind,
    /// The program's file name in the install folder.
    pub program: String,
}

/// `platform`: the system as Node names it ('win32', 'linux'); default: this one.
pub fn offline_asset(platform: Option<&str>) -> OfflineAsset {
    if platform.unwrap_or_else(|| node_platform()) == "linux" {
        OfflineAsset {
            name: "peerparty-linux-x86_64.tar.gz".to_string(),
            checksum: "peerparty-linux-x86_64.tar.gz.sha256".to_string(),
            kind: OfflineAssetKind::Tar,
            program: "peerparty".to_string(),
        }
    } else {
        OfflineAsset {
            name: "peerparty.exe".to_string(),
            checksum: "peerparty.exe.sha256".to_string(),
            kind: OfflineAssetKind::Exe,
            program: "peerparty.exe".to_string(),
        }
    }
}

/// Every program file of an install (Linux: the launcher and the Windows build beside it).
pub fn offline_programs(platform: Option<&str>) -> Vec<String> {
    if platform.unwrap_or_else(|| node_platform()) == "linux" {
        vec!["peerparty".to_string(), "peerparty.exe".to_string()]
    } else {
        vec!["peerparty.exe".to_string()]
    }
}

/// What PlayOut knows about the build it installed (`playout-peerparty-offline.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OfflineInstallRecord {
    pub tag: String,
    /// The release's name ("PeerParty Nightly (111f72c)").
    pub name: String,
    /// The commit in the release's name, else null.
    #[serde(default)]
    pub commit: Option<String>,
    /// The SHA-256 of the downloaded asset (the tarball on Linux): a new nightly build has another.
    pub asset_sha256: String,
    /// The SHA-256 of the program PlayOut starts.
    pub sha256: String,
    pub size: i64,
    /// When GitHub was last asked about the build (ISO time).
    pub checked_at: String,
    pub installed_at: String,
}

static RELEASE_COMMIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\(([0-9a-f]{7,40})\)").expect("valid commit pattern"));

/// The commit a release name carries ("PeerParty Nightly (111f72c)" -> 111f72c), else None.
pub fn release_commit(name: Option<&str>) -> Option<String> {
    RELEASE_COMMIT
        .captures(name.unwrap_or(""))
        .and_then(|m| m.get(1))
        .map(|m| m.as_str().to_lowercase())
}

/// A JSON number as a whole number (0 for anything else).
fn json_int(value: Option<&Value>) -> i64 {
    value
        .and_then(|s| s.as_i64().or_else(|| s.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

pub async fn read_offline_record(dir: impl AsRef<Path>) -> Option<OfflineInstallRecord> {
    let bytes = tokio::fs::read(dir.as_ref().join(OFFLINE_RECORD_NAME))
        .await
        .ok()?;
    let value: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()?;
    // An array has neither hash: only an object with both texts is a record.
    if !value.is_object() {
        return None;
    }
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    let asset_sha256 = text("assetSha256")?;
    let sha256 = text("sha256")?;
    Some(OfflineInstallRecord {
        tag: text("tag").unwrap_or_else(|| "nightly".to_string()),
        name: text("name").unwrap_or_else(|| "PeerParty Nightly".to_string()),
        commit: text("commit"),
        asset_sha256,
        sha256,
        size: if value.get("size").is_some_and(Value::is_number) {
            json_int(value.get("size"))
        } else {
            0
        },
        checked_at: text("checkedAt").unwrap_or_default(),
        installed_at: text("installedAt").unwrap_or_default(),
    })
}

/// `randomBytes(n).toString('hex')`.
fn random_hex(bytes: usize) -> String {
    let random: Vec<u8> = (0..bytes).map(|_| rand::random::<u8>()).collect();
    hex::encode(random)
}

/// `path` with `suffix` added to its name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

async fn write_record(dir: &Path, record: &OfflineInstallRecord) -> anyhow::Result<()> {
    let file = dir.join(OFFLINE_RECORD_NAME);
    let tmp = with_suffix(
        &file,
        &format!(".{}-{}.tmp", std::process::id(), random_hex(4)),
    );
    tokio::fs::write(&tmp, serde_json::to_string_pretty(record)?).await?;
    if let Err(err) = tokio::fs::rename(&tmp, &file).await {
        let _ = rm(&tmp, RM_FORCE).await;
        return Err(err.into());
    }
    Ok(())
}

/// Whether every program file of the build is there. `platform`: default this system's.
pub async fn offline_installed(dir: impl AsRef<Path>, platform: Option<&str>) -> bool {
    let dir = dir.as_ref();
    for file in offline_programs(platform) {
        if !is_file(&dir.join(file)).await {
            return false;
        }
    }
    true
}

#[derive(Clone)]
pub struct OfflineReleaseDeps {
    /// `<userData>/PeerPartyOffline`.
    pub dir: PathBuf,
    /// The system whose build is installed (default: this one), as Node names it ('win32', 'linux').
    pub platform: Option<String>,
    pub log: Logger,
    /// Whether an Offline Mode PeerParty runs now: no update then.
    pub busy: BusyFn,
    pub on_progress: Option<ProgressFn>,
    /// Default: `reqwest`.
    pub fetch: Option<Fetch>,
    pub now: Option<NowFn>,
    /// Tests: the rename that moves the checked files into place (default: the file system's).
    ///
    /// PORT-NOTE: the seam the TypeScript test had by spying on `fs.promises.rename`.
    pub rename: Option<RenameFn>,
}

/// `OfflineEnsureOptions.reason`: 'play': a game is being started (a copy there is used as it is); 'refresh': a
/// background check.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OfflineEnsureReason {
    #[default]
    #[serde(rename = "play")]
    Play,
    #[serde(rename = "refresh")]
    Refresh,
}

impl OfflineEnsureReason {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            OfflineEnsureReason::Play => "play",
            OfflineEnsureReason::Refresh => "refresh",
        }
    }
}

impl FromStr for OfflineEnsureReason {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "play" => Ok(OfflineEnsureReason::Play),
            "refresh" => Ok(OfflineEnsureReason::Refresh),
            other => Err(anyhow::anyhow!(
                "not an OfflineEnsureOptions reason: {other}"
            )),
        }
    }
}

impl fmt::Display for OfflineEnsureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfflineEnsureOptions {
    /// 'play': a game is being started (a copy there is used as it is); 'refresh': a background check.
    pub reason: OfflineEnsureReason,
    /// Ask GitHub even when the last check is younger than a day.
    pub force: Option<bool>,
    pub game_id: Option<String>,
}

/// What [`ensure_offline_peer_party`] gives: the program to start and the build's name (None when not known).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredOfflinePeerParty {
    pub exe: PathBuf,
    pub name: Option<String>,
}

/// One asset of the nightly release: the ones with a name, and whether its download address is a text.
struct NightlyAsset {
    asset: ReleaseAsset,
    has_url: bool,
}

struct NightlyRelease {
    tag_name: Option<Value>,
    name: Option<Value>,
    assets: Vec<NightlyAsset>,
}

/// JavaScript's `String(value)` for a JSON value.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `String(value ?? fallback)`.
fn js_string_or(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None | Some(Value::Null) => fallback.to_string(),
        Some(other) => js_string(other),
    }
}

/// JS `String.prototype.trim`: Unicode white space, the line terminators and the byte order mark.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn get_request(url: &str, headers: &[(&str, &str)]) -> FetchRequest {
    FetchRequest {
        url: url.to_string(),
        method: "GET".to_string(),
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect::<IndexMap<String, String>>(),
        body: None,
    }
}

/// `AbortSignal.timeout(ms)` over one step of a request: the step's result, or the timeout's error at `deadline`.
async fn within<T>(
    deadline: Instant,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match tokio::time::timeout_at(deadline, work).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(TIMEOUT_MESSAGE)),
    }
}

async fn fetch_nightly(http: &Fetch, timeout_ms: u64) -> anyhow::Result<NightlyRelease> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut res: FetchResponse = within(
        deadline,
        http(get_request(
            OFFLINE_RELEASE_URL,
            &[
                ("User-Agent", USER_AGENT),
                ("Accept", "application/vnd.github+json"),
            ],
        )),
    )
    .await?;
    if !res.ok() {
        let said = match within(deadline, res.json_body()).await {
            Ok(body) => js_string_or(body.get("message"), ""),
            Err(_) => String::new(),
        };
        let limited = res.status == 429
            || (res.status == 403 && said.to_ascii_lowercase().contains("rate limit"));
        let vars = translate_vars! { "status" => res.status };
        return Err(anyhow::anyhow!(if limited {
            t_main("mainPeerParty.release.rateLimited", Some(&vars))
        } else {
            t_main("mainPeerParty.release.lookupFailed", Some(&vars))
        }));
    }
    let body: Value = within(deadline, res.json_body())
        .await
        .unwrap_or(Value::Null);
    let Some(list) = body
        .as_object()
        .and_then(|release| release.get("assets"))
        .and_then(Value::as_array)
    else {
        return Err(anyhow::anyhow!(t_main(
            "mainPeerParty.release.unreadable",
            None
        )));
    };
    if body.get("draft") == Some(&Value::Bool(true)) {
        return Err(anyhow::anyhow!(t_main(
            "mainPeerParty.offline.release.draft",
            None
        )));
    }
    let assets = list
        .iter()
        .filter_map(|a| {
            let name = a.get("name")?.as_str()?.to_string();
            let url = a.get("browser_download_url").and_then(Value::as_str);
            Some(NightlyAsset {
                has_url: url.is_some(),
                asset: ReleaseAsset {
                    name,
                    browser_download_url: url.unwrap_or_default().to_string(),
                    size: json_int(a.get("size")),
                    digest: a.get("digest").and_then(Value::as_str).map(str::to_string),
                },
            })
        })
        .collect();
    Ok(NightlyRelease {
        tag_name: body.get("tag_name").cloned(),
        name: body.get("name").cloned(),
        assets,
    })
}

/// An error every caller sharing one download gets (the TS callers shared one rejected promise).
#[derive(Debug, Clone)]
struct SharedError(Arc<anyhow::Error>);

impl fmt::Display for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for SharedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

type EnsureWork = Shared<BoxFuture<'static, Result<EnsuredOfflinePeerParty, SharedError>>>;

/// One download or check at a time for each install folder; a later call shares the running one.
static IN_FLIGHT: LazyLock<Mutex<HashMap<PathBuf, (u64, EnsureWork)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_WORK_ID: AtomicU64 = AtomicU64::new(1);

/// The TS `finally`: once the work is over (or failed badly), the next call for its folder starts anew, unless another
/// one already took the folder's place.
struct InFlightEntry {
    dir: PathBuf,
    id: u64,
}

impl Drop for InFlightEntry {
    fn drop(&mut self) {
        let mut in_flight = IN_FLIGHT.lock();
        if in_flight
            .get(&self.dir)
            .is_some_and(|(running, _)| *running == self.id)
        {
            in_flight.remove(&self.dir);
        }
    }
}

/// Offline Mode's PeerParty program, downloaded or updated first when needed (see the module comment). Errors when
/// there is no copy and none could be downloaded and checked; a failure with a copy there keeps the copy.
pub async fn ensure_offline_peer_party(
    deps: &OfflineReleaseDeps,
    options: OfflineEnsureOptions,
) -> anyhow::Result<EnsuredOfflinePeerParty> {
    let platform = deps
        .platform
        .clone()
        .unwrap_or_else(|| node_platform().to_string());
    let kind = offline_asset(Some(&platform));
    let exe = deps.dir.join(&kind.program);
    // Play never asks GitHub when a copy is there.
    if options.reason == OfflineEnsureReason::Play
        && offline_installed(&deps.dir, Some(&platform)).await
    {
        return Ok(EnsuredOfflinePeerParty {
            exe,
            name: read_offline_record(&deps.dir).await.map(|r| r.name),
        });
    }
    let work = {
        let mut in_flight = IN_FLIGHT.lock();
        match in_flight.get(&deps.dir) {
            Some((_, running)) => running.clone(),
            None => {
                let id = NEXT_WORK_ID.fetch_add(1, Ordering::Relaxed);
                let owned = deps.clone();
                let key = deps.dir.clone();
                // A task of its own: like the TS promise, it runs to its end whether or not anyone still waits for it.
                let task = crate::main_process::spawn_awaited(async move {
                    let _entry = InFlightEntry { dir: key, id };
                    ensure_now(&owned, options, &platform)
                        .await
                        .map_err(|err| SharedError(Arc::new(err)))
                });
                let work: EnsureWork = async move {
                    match task.await {
                        Ok(result) => result,
                        Err(err) => Err(SharedError(Arc::new(anyhow::Error::new(err)))),
                    }
                }
                .boxed()
                .shared();
                in_flight.insert(deps.dir.clone(), (id, work.clone()));
                work
            }
        }
    };
    work.await.map_err(anyhow::Error::new)
}

/// A time in epoch milliseconds as `new Date(ms).toISOString()` writes it.
fn iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

fn progress(
    game_id: &Option<String>,
    phase: PeerPartyProgressPhase,
    message: &str,
) -> PeerPartyProgress {
    PeerPartyProgress {
        game_id: game_id.clone(),
        mode: None,
        phase,
        percent: None,
        bytes_done: None,
        bytes_total: None,
        message: Some(message.to_string()),
    }
}

/// An unpacked (or downloaded) file waiting to be moved into place. `dest` None: not in this build (the notices).
struct Staged {
    part: PathBuf,
    dest: Option<PathBuf>,
    sha: String,
}

/// The program PlayOut starts, once checked.
struct ProgramHash {
    sha: String,
    size: i64,
}

/// How the download and install went.
enum Installed {
    /// The build is in place: the asset's hash and the program's.
    Done { sha: String, program: ProgramHash },
    /// PeerParty started meanwhile: the copy there is kept.
    Kept,
}

async fn ensure_now(
    deps: &OfflineReleaseDeps,
    options: OfflineEnsureOptions,
    platform: &str,
) -> anyhow::Result<EnsuredOfflinePeerParty> {
    let dir = deps.dir.as_path();
    let log = &deps.log;
    let http = deps.fetch.clone().unwrap_or_else(default_fetch);
    let now_fn: NowFn = deps
        .now
        .clone()
        .unwrap_or_else(|| Arc::new(|| Utc::now().timestamp_millis()));
    let now = || now_fn();
    let send = |progress: PeerPartyProgress| {
        if let Some(on_progress) = &deps.on_progress {
            on_progress(progress);
        }
    };
    let game_id = options.game_id.clone();
    let kind = offline_asset(Some(platform));
    let exe = dir.join(&kind.program);
    tokio::fs::create_dir_all(dir).await?;
    // Only one download or check runs for the folder (IN_FLIGHT), so every part file there is a leftover.
    sweep_leftovers(dir, log).await;
    let have = offline_installed(dir, Some(platform)).await;
    // Programs there but no record (it could not be written): rebuilt from the files, so the build is not fetched
    // anew.
    let stored = read_offline_record(dir).await;
    let record = match &stored {
        Some(stored) => Some(stored.clone()),
        None if have => rebuild_record(dir, &kind, log).await,
        None => None,
    };
    let kept = || EnsuredOfflinePeerParty {
        exe: exe.clone(),
        name: record.as_ref().map(|r| r.name.clone()),
    };
    // A check that got as far as a download (or knew it would fail) waits a day like a good one (no refetch loop).
    let checked_failed = || async {
        let Some(record) = record.as_ref().filter(|_| have) else {
            return;
        };
        let checked = OfflineInstallRecord {
            checked_at: iso(now()),
            ..record.clone()
        };
        if let Err(err) = write_record(dir, &checked).await {
            log.warn(format!("PeerParty Offline: check time not saved: {err}"));
        }
    };
    if have && options.reason == OfflineEnsureReason::Play {
        return Ok(kept());
    }
    // A check time that does not read as one (JS: NaN) never counts as a recent check.
    let checked_at = record.as_ref().and_then(|r| date_parse_ms(&r.checked_at));
    if have && record.is_some() && options.force != Some(true) {
        if let Some(checked_at) = checked_at {
            if now() - checked_at < UPDATE_CHECK_MS && now() >= checked_at {
                return Ok(kept());
            }
        }
    }

    send(progress(
        &game_id,
        PeerPartyProgressPhase::Checking,
        "Checking PeerParty…",
    ));
    let release = match fetch_nightly(
        &http,
        if options.reason == OfflineEnsureReason::Play {
            PLAY_LOOKUP_TIMEOUT_MS
        } else {
            REFRESH_LOOKUP_TIMEOUT_MS
        },
    )
    .await
    {
        Ok(release) => release,
        Err(err) => {
            if have {
                log.warn(format!(
                    "PeerParty Offline: check failed, using the copy there: {err}"
                ));
                return Ok(kept());
            }
            let message = t_main(
                "mainPeerParty.offline.release.downloadFailed",
                Some(&translate_vars! { "error" => err.to_string() }),
            );
            return Err(err.context(message));
        }
    };
    let tag = js_string_or(release.tag_name.as_ref(), "nightly");
    let name = match release.name.as_ref().and_then(Value::as_str).map(js_trim) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => tag.clone(),
    };
    let stamp = iso(now());
    let named = |file: &str| {
        let file = file.to_lowercase();
        release
            .assets
            .iter()
            .find(|a| a.asset.name.to_lowercase() == file)
    };
    let asset = match named(&kind.name).filter(|a| a.has_url) {
        Some(found) => &found.asset,
        None => {
            if have {
                log.warn(format!(
                    "PeerParty Offline: {name} has no {}; keeping the copy there",
                    kind.name
                ));
                return Ok(kept());
            }
            let no_exe = t_main(
                "mainPeerParty.release.noExe",
                Some(&translate_vars! { "tag" => tag.as_str(), "file" => kind.name.as_str() }),
            );
            return Err(anyhow::anyhow!(t_main(
                "mainPeerParty.offline.release.downloadFailed",
                Some(&translate_vars! { "error" => no_exe }),
            )));
        }
    };
    let checksum_text = fetch_checksum(&http, named(&kind.checksum).map(|a| &a.asset), log).await;
    let checksum = checksum_text
        .as_deref()
        .and_then(|text| parse_checksum(text, &kind.name));
    if checksum_text.is_some() && checksum.is_none() {
        log.warn(format!(
            "PeerParty Offline: {} names no hash for {}",
            kind.checksum, kind.name
        ));
    }
    let digest = digest_hex(asset.digest.as_deref());
    // The .sha256 file and GitHub's digest disagree (a release half re-uploaded): known before any download.
    if let (Some(checksum), Some(digest)) = (&checksum, &digest) {
        if &checksum.sha256 != digest {
            let not_github = t_main(
                "mainPeerParty.release.checksumNotGithub",
                Some(&translate_vars! { "file" => kind.checksum.as_str() }),
            );
            let problem = t_main(
                "mainPeerParty.release.checkFailed",
                Some(&translate_vars! { "problems" => not_github }),
            );
            if have {
                log.warn(format!(
                    "PeerParty Offline: {name}: {problem}; keeping the copy there"
                ));
                checked_failed().await;
                return Ok(kept());
            }
            return Err(anyhow::anyhow!(t_main(
                "mainPeerParty.offline.release.downloadFailed",
                Some(&translate_vars! { "error" => problem }),
            )));
        }
    }
    let Some(new_sha) = digest
        .clone()
        .or_else(|| checksum.as_ref().map(|c| c.sha256.clone()))
    else {
        if have {
            log.warn(format!(
                "PeerParty Offline: {name} cannot be checked (no checksum); keeping the copy there"
            ));
            return Ok(kept());
        }
        return Err(anyhow::anyhow!(t_main(
            "mainPeerParty.release.cannotCheck",
            None
        )));
    };
    // The same build (the nightly tag never changes; its asset's hash does): only the check time is written. The name
    // and commit stay the installed build's: the fork renames the release before it replaces its files.
    if have {
        if let Some(record) = record.as_ref().filter(|r| r.asset_sha256 == new_sha) {
            // A rebuilt record had no name: the release's names the build whose hash it has.
            let same = if stored.is_some() {
                record.clone()
            } else {
                OfflineInstallRecord {
                    name: name.clone(),
                    commit: release_commit(Some(&name)),
                    ..record.clone()
                }
            };
            let checked = OfflineInstallRecord {
                checked_at: stamp.clone(),
                ..same.clone()
            };
            if let Err(err) = write_record(dir, &checked).await {
                log.warn(format!("PeerParty Offline: check time not saved: {err}"));
            }
            return Ok(EnsuredOfflinePeerParty {
                exe,
                name: Some(same.name),
            });
        }
    }
    if have && (deps.busy)().await {
        log.info(format!(
            "PeerParty Offline: a newer {name} is out, but it runs now; the update waits"
        ));
        return Ok(kept());
    }

    let unique = || format!("{}-{}", std::process::id(), random_hex(6));
    let part = dir.join(format!("{}.{}.download", kind.name, unique()));
    // Unpacked files waiting to be moved into place.
    let mut staged: Vec<Staged> = Vec::new();
    let attempt: anyhow::Result<Installed> = async {
        log.info(format!(
            "PeerParty Offline: downloading {name} ({} bytes)",
            asset.size
        ));
        download_to(
            &http,
            asset,
            &part,
            DownloadToOptions {
                game_id: game_id.clone(),
                on_progress: deps.on_progress.clone(),
                now: Some(now_fn.clone()),
                timeout_ms: None,
            },
        )
        .await?;
        send(progress(
            &game_id,
            PeerPartyProgressPhase::Verifying,
            "Checking PeerParty…",
        ));
        let hashed = hash_file(&part, Some(2)).await?;
        let (sha, size) = (hashed.sha, hashed.size);
        let mut problems: Vec<String> = Vec::new();
        if checksum.as_ref().is_some_and(|c| sha != c.sha256) {
            problems.push(t_main(
                "mainPeerParty.release.hashNotChecksum",
                Some(&translate_vars! { "file" => kind.checksum.as_str() }),
            ));
        }
        if digest.as_ref().is_some_and(|d| &sha != d) {
            problems.push(t_main("mainPeerParty.release.hashNotGithub", None));
        }
        if asset.size != 0 && size != asset.size {
            problems.push(t_main(
                "mainPeerParty.release.sizeMismatch",
                Some(&translate_vars! { "size" => size as f64, "expected" => asset.size as f64 }),
            ));
        }
        if let Some(expected) = checksum.as_ref().and_then(|c| c.size) {
            if size != expected {
                problems.push(t_main(
                    "mainPeerParty.release.sizeMismatchChecksum",
                    Some(&translate_vars! { "size" => size as f64, "expected" => expected as f64 }),
                ));
            }
        }
        if kind.kind == OfflineAssetKind::Exe && hashed.head != MZ {
            problems.push(t_main("mainPeerParty.release.notWindows", None));
        }
        if !problems.is_empty() {
            anyhow::bail!(t_main(
                "mainPeerParty.release.checkFailed",
                Some(&translate_vars! { "problems" => problems.join("; ") }),
            ));
        }

        send(progress(
            &game_id,
            PeerPartyProgressPhase::Installing,
            "Installing PeerParty…",
        ));
        let mut program = ProgramHash {
            sha: sha.clone(),
            size,
        };
        if kind.kind == OfflineAssetKind::Exe {
            staged.push(Staged {
                part: part.clone(),
                dest: Some(exe.clone()),
                sha: sha.clone(),
            });
        } else {
            struct TarFile {
                entry: String,
                file: &'static str,
                magic: Option<&'static [u8]>,
                part: PathBuf,
            }
            let files: [(&'static str, Option<&'static [u8]>); 3] = [
                ("peerparty", Some(ELF)),
                ("peerparty.exe", Some(MZ)),
                (OFFLINE_NOTICES, None),
            ];
            let parts: Vec<TarFile> = files
                .into_iter()
                .map(|(file, magic)| TarFile {
                    entry: format!("{OFFLINE_TAR_DIR}/{file}"),
                    file,
                    magic,
                    part: dir.join(format!("{file}.{}.part", unique())),
                })
                .collect();
            // Every staged part is removed below on failure, written or not.
            for p in &parts {
                staged.push(Staged {
                    part: p.part.clone(),
                    dest: Some(dir.join(p.file)),
                    sha: String::new(),
                });
            }
            let wanted: IndexMap<String, PathBuf> = parts
                .iter()
                .map(|p| (p.entry.clone(), p.part.clone()))
                .collect();
            let written = read_tar_gz_entries(
                &part,
                &wanted,
                ReadTarGzEntriesOptions {
                    limits: None,
                    optional: Some(HashSet::from([format!(
                        "{OFFLINE_TAR_DIR}/{OFFLINE_NOTICES}"
                    )])),
                },
            )
            .await?;
            for (i, p) in parts.iter().enumerate() {
                if !written.contains_key(&p.entry) {
                    staged[i].dest = None;
                    continue;
                }
                let h = hash_file(&p.part, Some(4)).await?;
                if let Some(magic) = p.magic {
                    if !h.head.starts_with(magic) {
                        let not_program = t_main(
                            if magic == ELF {
                                "mainPeerParty.release.notLinux"
                            } else {
                                "mainPeerParty.release.notWindows"
                            },
                            None,
                        );
                        anyhow::bail!(t_main(
                            "mainPeerParty.release.checkFailed",
                            Some(&translate_vars! { "problems" => not_program }),
                        ));
                    }
                    make_executable(&p.part).await?;
                }
                staged[i].sha = h.sha.clone();
                if p.file == kind.program {
                    program = ProgramHash {
                        sha: h.sha,
                        size: h.size,
                    };
                }
            }
            rm(&part, RM_FORCE).await?;
        }
        // A game may have started from the copy there while this downloaded: it is never replaced under it.
        if have && (deps.busy)().await {
            log.info(format!(
                "PeerParty Offline: {name} downloaded, but PeerParty runs now; the update waits"
            ));
            for s in staged.iter() {
                let _ = rm(&s.part, RM_FORCE).await;
            }
            staged.clear();
            let _ = rm(&part, RM_FORCE).await;
            return Ok(Installed::Kept);
        }
        install_all(&staged, deps.rename.as_ref()).await?;
        staged.clear();
        Ok(Installed::Done { sha, program })
    }
    .await;
    let (installed_sha, program) = match attempt {
        Ok(Installed::Done { sha, program }) => (sha, program),
        Ok(Installed::Kept) => return Ok(kept()),
        Err(err) => {
            let _ = rm(&part, RM_FORCE).await;
            for s in &staged {
                let _ = rm(&s.part, RM_FORCE).await;
            }
            if have {
                log.warn(format!(
                    "PeerParty Offline: update to {name} failed, keeping the copy there: {err}"
                ));
                checked_failed().await;
                return Ok(kept());
            }
            let message = t_main(
                "mainPeerParty.offline.release.downloadFailed",
                Some(&translate_vars! { "error" => err.to_string() }),
            );
            return Err(err.context(message));
        }
    };
    // The build is in place: a record that cannot be written is only a warning (the next check rebuilds it).
    let written = write_record(
        dir,
        &OfflineInstallRecord {
            tag,
            name: name.clone(),
            commit: release_commit(Some(&name)),
            asset_sha256: installed_sha.clone(),
            sha256: program.sha,
            size: program.size,
            checked_at: stamp.clone(),
            installed_at: stamp,
        },
    )
    .await;
    if let Err(err) = written {
        log.warn(format!(
            "PeerParty Offline: {name} installed, but its record was not saved: {err}"
        ));
    }
    log.info(format!(
        "PeerParty Offline: {name} installed (sha256 {installed_sha})"
    ));
    Ok(EnsuredOfflinePeerParty {
        exe,
        name: Some(name),
    })
}

/// `fs.chmod(path, 0o755)`. Windows has no such bits (Node only clears the read-only flag there, which a file just
/// written does not have): nothing to do.
async fn make_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).await?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Part files of a download or record write that never finished (PlayOut quit or crashed meanwhile), and old copies.
static LEFTOVER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.[0-9]+-[0-9a-f]+\.(?:download|part|tmp)$|\.old$")
        .expect("valid leftover pattern")
});

async fn sweep_leftovers(dir: &Path, log: &Logger) {
    let mut names: Vec<String> = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    for n in names {
        if !LEFTOVER.is_match(&n) {
            continue;
        }
        // A running program's .old (Windows) cannot go yet: it is tried again next time.
        if rm(dir.join(&n), RM_FORCE).await.is_ok() {
            log.info(format!("PeerParty Offline: removed the leftover {n}"));
        }
    }
}

/// A record for programs there without one (their record could not be written): the program's hash, and on Windows
/// also the asset's (the asset is the program), so the same nightly build is not downloaded again. The Linux tarball's
/// hash is not known from its unpacked files: the next check installs the build again once.
async fn rebuild_record(
    dir: &Path,
    kind: &OfflineAsset,
    log: &Logger,
) -> Option<OfflineInstallRecord> {
    let hashed = hash_file(&dir.join(&kind.program), Some(2)).await.ok()?;
    log.info("PeerParty Offline: no install record; rebuilt from the program there");
    Some(OfflineInstallRecord {
        tag: "nightly".to_string(),
        name: "PeerParty Nightly".to_string(),
        commit: None,
        asset_sha256: if kind.kind == OfflineAssetKind::Exe {
            hashed.sha.clone()
        } else {
            String::new()
        },
        sha256: hashed.sha,
        size: hashed.size,
        checked_at: String::new(),
        installed_at: String::new(),
    })
}

/// `fs.rename`, through the tests' seam when there is one.
async fn rename_file(rename: Option<&RenameFn>, from: &Path, to: &Path) -> std::io::Result<()> {
    match rename {
        Some(rename) => rename(from, to).await,
        None => tokio::fs::rename(from, to).await,
    }
}

/// release.rs's `rename_into_place`; with the tests' rename seam, the same steps over that rename.
async fn into_place(
    rename: Option<&RenameFn>,
    part: &Path,
    dest: &Path,
    sha: &str,
) -> anyhow::Result<()> {
    let Some(rename) = rename else {
        return rename_into_place(part, dest, sha).await;
    };
    let mut attempt: u64 = 0;
    loop {
        let err = match rename(part, dest).await {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        let code = error_code(&err);
        if code != "EPERM" && code != "EBUSY" && code != "EACCES" {
            return Err(err.into());
        }
        let there = hash_file(dest, None).await.ok();
        if there.is_some_and(|h| h.sha == sha) {
            let _ = rm(part, RM_FORCE).await;
            return Ok(());
        }
        if attempt >= 5 {
            return Err(err.into());
        }
        tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await;
        attempt += 1;
    }
}

/// Moves every checked file onto its place: each old file goes to `.old` first, and when any step fails every file
/// already moved is put back, so the install is the old build or the new one, never half of each.
async fn install_all(files: &[Staged], rename: Option<&RenameFn>) -> anyhow::Result<()> {
    /// A file whose place was taken: where it is, and where its old copy went (None: there was none).
    struct Moved {
        dest: PathBuf,
        old: Option<PathBuf>,
    }
    let mut done: Vec<Moved> = Vec::new();
    let moved: anyhow::Result<()> = async {
        for f in files {
            // A file that is not in this build has no place to go to.
            let Some(dest) = f.dest.as_ref() else {
                continue;
            };
            let old = with_suffix(dest, ".old");
            rm(&old, RM_FORCE).await?;
            let had = tokio::fs::metadata(dest).await.is_ok();
            if had {
                rename_file(rename, dest, &old).await?;
            }
            done.push(Moved {
                dest: dest.clone(),
                old: had.then_some(old),
            });
            into_place(rename, &f.part, dest, &f.sha).await?;
        }
        Ok(())
    }
    .await;
    if let Err(err) = moved {
        for d in done.iter().rev() {
            let _ = rm(&d.dest, RM_FORCE).await;
            if let Some(old) = &d.old {
                let _ = rename_file(rename, old, &d.dest).await;
            }
        }
        return Err(err);
    }
    for d in &done {
        if let Some(old) = &d.old {
            let _ = rm(old, RM_FORCE).await;
        }
    }
    Ok(())
}
