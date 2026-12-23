//! PlayOut's own copy of PeerParty (MaximumFreak/PeerParty, MIT): never bundled, but downloaded from the project's
//! newest GitHub release the first time a game is started through it, and checked against the release's checksum file
//! and GitHub's own SHA-256 of the asset before it is used. The newest release is the newest one published that is not
//! a draft and not the rolling `nightly` build; 2.0's betas count (they bring Linux and up to 16 split-screen players).
//! Windows gets `peerparty.exe`, Linux `PeerParty-Linux-SteamOS.AppImage` (made executable once checked). Updates come
//! the same way, at most once a day, and only while no PeerParty runs. Only a generic User-Agent is sent; no user data
//! leaves the PC.

use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::BoxFuture;
use futures::StreamExt;
use indexmap::IndexMap;
use playout_shared::peerparty::{PeerPartyProgress, PeerPartyProgressPhase};
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;

use crate::achievements::scan_scheduler::date_parse_ms;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::metadata_cloud::github::{default_fetch, Fetch, FetchRequest, FetchResponse};
use crate::util::fs::{error_code, node_platform};
use crate::util::real_fs::{rm, RmOptions};

/// The project's releases, newest first (a page is plenty: only the newest usable one is wanted).
pub const RELEASES_URL: &str =
    "https://api.github.com/repos/MaximumFreak/PeerParty/releases?per_page=30";
pub const USER_AGENT: &str = "PlayOut";
/// How long a release check is trusted before the next start looks again.
pub const UPDATE_CHECK_MS: i64 = 24 * 60 * 60_000;
pub const DOWNLOAD_TIMEOUT_MS: u64 = 30 * 60_000;
/// The checksum file is a line or a few: anything larger is not one.
const CHECKSUM_MAX_BYTES: i64 = 4096;
pub const EXE_NAME: &str = "peerparty.exe";
pub const CHECKSUM_NAME: &str = "peerparty.exe.sha256";
/// PeerParty's Linux / SteamOS build (2.0 and later).
pub const APPIMAGE_NAME: &str = "PeerParty-Linux-SteamOS.AppImage";
pub const RECORD_NAME: &str = "playout-peerparty.json";
/// Progress is sent at most this often while downloading.
const PROGRESS_EVERY_MS: i64 = 250;
/// The time limit of a release lookup and of the checksum file's download.
const LOOKUP_TIMEOUT_MS: u64 = 60_000;
/// What `AbortSignal.timeout()` rejects a request with.
const TIMEOUT_MESSAGE: &str = "The operation was aborted due to timeout";

/// `onProgress(progress)`.
pub type ProgressFn = Arc<dyn Fn(PeerPartyProgress) + Send + Sync>;
/// `now()`: the time in epoch milliseconds.
pub type NowFn = Arc<dyn Fn() -> i64 + Send + Sync>;
/// `busy()`: whether a PeerParty of ours runs now.
pub type BusyFn = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// The release asset PeerParty publishes for a system: its file, its checksum file and the header it starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerPartyAsset {
    pub name: String,
    pub checksum: String,
    /// The program's first bytes: MZ for a Windows program, \x7fELF for a Linux one.
    pub magic: Vec<u8>,
    /// Linux: the file must be made executable.
    pub executable: bool,
}

/// `platform`: Node's name of the system (`process.platform`); default: this one.
pub fn peer_party_asset(platform: Option<&str>) -> PeerPartyAsset {
    if platform.unwrap_or_else(|| node_platform()) == "linux" {
        PeerPartyAsset {
            name: APPIMAGE_NAME.to_string(),
            checksum: format!("{APPIMAGE_NAME}.sha256"),
            magic: vec![0x7f, 0x45, 0x4c, 0x46],
            executable: true,
        }
    } else {
        PeerPartyAsset {
            name: EXE_NAME.to_string(),
            checksum: CHECKSUM_NAME.to_string(),
            magic: b"MZ".to_vec(),
            executable: false,
        }
    }
}

/// What PlayOut knows about the copy it installed (`playout-peerparty.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerPartyInstallRecord {
    pub tag: String,
    pub sha256: String,
    pub size: i64,
    /// When GitHub was last asked for the latest release (ISO time).
    pub checked_at: String,
    pub installed_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ReleaseAsset {
    pub name: String,
    #[serde(default)]
    pub browser_download_url: String,
    #[serde(default)]
    pub size: i64,
    /// GitHub's own hash of the asset ("sha256:<hex>"), on releases since mid-2025.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

/// A release of GitHub's list that [`pick_release`] found usable.
///
/// PORT-NOTE: the TS `Release` was the raw JSON object with every field optional. `pick_release` only ever returns
/// one whose `tag_name` is a string and whose `assets` is a list, so both are plain here. An asset without a name
/// (which the TS could only trip over, with a TypeError) is left out of `assets`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Release {
    pub tag_name: String,
    pub assets: Vec<ReleaseAsset>,
    pub draft: Option<bool>,
    pub prerelease: Option<bool>,
    pub published_at: Option<String>,
    pub created_at: Option<String>,
}

/// JavaScript's `\s` (and what `String.prototype.trim` removes).
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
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

/// `String(value ?? '')`.
fn js_string_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(other) => js_string(other),
    }
}

struct Version {
    core: [f64; 3],
    pre: Vec<String>,
}

static VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^v?([0-9]+)(?:\.([0-9]+))?(?:\.([0-9]+))?(?:-([0-9A-Za-z.-]+))?(?:\+.*)?$")
        .expect("static regex")
});

/// A tag's version (`v2.0.0-beta.1` -> [2, 0, 0] + ['beta', '1']), or None when the tag carries none.
fn parse_version(tag: &str) -> Option<Version> {
    let m = VERSION.captures(js_trim(tag))?;
    // As JS Number(): digits beyond what a number holds become Infinity, never an error.
    let number = |index: usize| -> f64 {
        m.get(index)
            .map(|n| n.as_str().parse::<f64>().unwrap_or(f64::INFINITY))
            .unwrap_or(0.0)
    };
    Some(Version {
        core: [number(1), number(2), number(3)],
        pre: m
            .get(4)
            .map(|pre| pre.as_str().split('.').map(str::to_string).collect())
            .unwrap_or_default(),
    })
}

fn compare_parsed(va: &Version, vb: &Version) -> f64 {
    for i in 0..3 {
        if va.core[i] != vb.core[i] {
            return va.core[i] - vb.core[i];
        }
    }
    if va.pre.is_empty() || vb.pre.is_empty() {
        let has = |v: &Version| if v.pre.is_empty() { 0.0 } else { 1.0 };
        return has(vb) - has(va);
    }
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let number = |s: &str| s.parse::<f64>().unwrap_or(f64::INFINITY);
    for i in 0..va.pre.len().max(vb.pre.len()) {
        let Some(x) = va.pre.get(i) else {
            return -1.0;
        };
        let Some(y) = vb.pre.get(i) else {
            return 1.0;
        };
        if x == y {
            continue;
        }
        let nx = all_digits(x);
        let ny = all_digits(y);
        if nx && ny {
            return number(x) - number(y);
        }
        if nx != ny {
            return if nx { -1.0 } else { 1.0 };
        }
        // The identifiers are ASCII, so the order of their bytes is JavaScript's order of their code units.
        return if x < y { -1.0 } else { 1.0 };
    }
    0.0
}

/// Semver order of two tags: negative when `a` is older than `b`, 0 when equal, None when either has no version.
/// A beta comes before its release (2.0.0-beta.1 < 2.0.0) and after every lower version (1.5.9 < 2.0.0-beta.1).
pub fn compare_versions(a: &str, b: &str) -> Option<f64> {
    let va = parse_version(a)?;
    let vb = parse_version(b)?;
    Some(compare_parsed(&va, &vb))
}

/// A JSON number as a count of bytes (0 for anything else).
fn json_size(value: Option<&Value>) -> i64 {
    value
        .and_then(|s| s.as_i64().or_else(|| s.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

/// The assets of a release as far as they can be told apart: the ones with a name.
fn assets_of(list: &[Value]) -> Vec<ReleaseAsset> {
    list.iter()
        .filter_map(|a| {
            let name = a.get("name")?.as_str()?.to_string();
            Some(ReleaseAsset {
                name,
                browser_download_url: a
                    .get("browser_download_url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                size: json_size(a.get("size")),
                digest: a.get("digest").and_then(Value::as_str).map(str::to_string),
            })
        })
        .collect()
}

/// The release to install from GitHub's list: the highest version that is neither a draft nor the rolling nightly (a
/// tag or name with "nightly") and, when `asset` is given, that carries that file (a Windows-only 1.x patch is no
/// release for Linux). Prereleases count, so the 2.0 betas are taken, and a 1.x patch published after a 2.0 beta does
/// not win over it: the version decides, the publication date only between tags with no version or the same one.
/// None when none qualifies.
pub fn pick_release(list: &Value, asset: Option<&str>) -> Option<Release> {
    struct Candidate<'a> {
        release: &'a Value,
        tag: &'a str,
        assets: &'a [Value],
        version: Option<Version>,
        when: f64,
    }
    let list = list.as_array()?;
    let when = |r: &Value| -> f64 {
        let text = match r.get("published_at") {
            None | Some(Value::Null) => js_string_or_empty(r.get("created_at")),
            Some(other) => js_string(other),
        };
        date_parse_ms(&text).map(|t| t as f64).unwrap_or(0.0)
    };
    let has_nightly = |text: &str| text.to_ascii_lowercase().contains("nightly");
    let mut usable: Vec<Candidate> = Vec::new();
    for r in list {
        if !r.is_object() {
            continue;
        }
        let Some(tag) = r.get("tag_name").and_then(Value::as_str) else {
            continue;
        };
        let Some(assets) = r.get("assets").and_then(Value::as_array) else {
            continue;
        };
        if r.get("draft") == Some(&Value::Bool(true))
            || has_nightly(tag)
            || has_nightly(&js_string_or_empty(r.get("name")))
        {
            continue;
        }
        if let Some(asset) = asset {
            let wanted = asset.to_lowercase();
            let carries = assets.iter().any(|a| {
                a.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.to_lowercase() == wanted)
            });
            if !carries {
                continue;
            }
        }
        usable.push(Candidate {
            release: r,
            tag,
            assets: assets.as_slice(),
            version: parse_version(tag),
            when: when(r),
        });
    }
    let order = |a: &Candidate, b: &Candidate| -> f64 {
        // A versioned tag ranks above one with none; GitHub lists by creation, so a draft made public later is newer.
        let by_version = match (&a.version, &b.version) {
            (Some(_), None) => return -1.0,
            (None, Some(_)) => return 1.0,
            (Some(va), Some(vb)) => compare_parsed(vb, va),
            (None, None) => 0.0,
        };
        // JS `byVersion || …`: 0 and NaN both fall through to the publication date.
        if by_version != 0.0 && !by_version.is_nan() {
            by_version
        } else {
            b.when - a.when
        }
    };
    // A stable insertion sort (Array.prototype.sort is stable): at most a page of releases, and unlike the standard
    // sort it cannot panic on an order that is not total (the pre-release rule is not, for tags like beta.01).
    for i in 1..usable.len() {
        let mut j = i;
        while j > 0 && order(&usable[j - 1], &usable[j]) > 0.0 {
            usable.swap(j - 1, j);
            j -= 1;
        }
    }
    let first = usable.first()?;
    let text = |key: &str| {
        first
            .release
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    Some(Release {
        tag_name: first.tag.to_string(),
        assets: assets_of(first.assets),
        draft: first.release.get("draft").and_then(Value::as_bool),
        prerelease: first.release.get("prerelease").and_then(Value::as_bool),
        published_at: text("published_at"),
        created_at: text("created_at"),
    })
}

/// What [`parse_checksum`] reads from a checksum file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedChecksum {
    pub sha256: String,
    pub size: Option<i64>,
}

/// The SHA-256 (lowercase hex) for `file` in a checksum file, and its size when the file gives one; None when it has
/// none for `file` or names another file. Both forms PeerParty publishes are read: sha256sum's `<hex>  peerparty.exe`
/// (or `*peerparty.exe`, or the hash alone), and `file …` / `size N` / `sha256 <hex>` lines.
pub fn parse_checksum(text: &str, file: &str) -> Option<ParsedChecksum> {
    let same_file = |listed: &str| -> bool {
        let name = js_trim(listed);
        let name = name.strip_prefix('*').unwrap_or(name);
        let base = name.rsplit(['\\', '/']).next().unwrap_or(name);
        base.to_lowercase() == file.to_lowercase()
    };
    let hex = |value: &str| -> Option<String> {
        let h = match value.get(..7) {
            Some(prefix) if prefix.eq_ignore_ascii_case("sha256:") => &value[7..],
            _ => value,
        };
        (h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())).then(|| h.to_ascii_lowercase())
    };
    let mut sha: Option<String> = None;
    let mut size: Option<i64> = None;
    let mut other = false;
    // Lines end in \n or \r\n; the \r goes with the trim.
    for raw in text.split('\n') {
        let line = js_trim(raw);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (first, rest) = match line.find(is_js_space) {
            Some(at) => (&line[..at], js_trim(&line[at..])),
            None => (line, ""),
        };
        match first.to_lowercase().as_str() {
            "sha256" | "sha256:" => {
                if let Some(h) = hex(rest) {
                    sha = Some(h);
                }
            }
            "size" => {
                if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                    // Number.isSafeInteger: up to 2^53 - 1.
                    if let Ok(n) = rest.parse::<i64>() {
                        if n <= 9_007_199_254_740_991 {
                            size = Some(n);
                        }
                    }
                }
            }
            "file" | "name" => {
                if !same_file(rest) {
                    other = true;
                }
            }
            "version" | "peerparty-release" => {}
            _ => {
                if let Some(h) = hex(first) {
                    if rest.is_empty() || same_file(rest) {
                        sha = Some(h);
                    }
                }
            }
        }
    }
    if other {
        return None;
    }
    Some(ParsedChecksum { sha256: sha?, size })
}

/// GitHub's "sha256:<hex>" asset digest as lowercase hex, else None.
pub fn digest_hex(digest: Option<&str>) -> Option<String> {
    let digest = digest?;
    let prefix = digest.get(..7)?;
    let hex = &digest[7..];
    (prefix.eq_ignore_ascii_case("sha256:")
        && hex.len() == 64
        && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| hex.to_ascii_lowercase())
}

#[derive(Clone)]
pub struct ReleaseDeps {
    /// `<userData>\PeerParty`.
    pub dir: PathBuf,
    /// The system whose build is installed (default: this one), as Node names it ('win32', 'linux').
    pub platform: Option<String>,
    pub log: Logger,
    /// Whether a PeerParty of ours runs now (a session, or a process with our exe's path): no update then.
    pub busy: BusyFn,
    pub on_progress: Option<ProgressFn>,
    /// Default: `reqwest`.
    pub fetch: Option<Fetch>,
    pub now: Option<NowFn>,
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn progress(game_id: &Option<String>, phase: PeerPartyProgressPhase) -> PeerPartyProgress {
    PeerPartyProgress {
        game_id: game_id.clone(),
        mode: None,
        phase,
        percent: None,
        bytes_done: None,
        bytes_total: None,
        message: None,
    }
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

/// `fs.rm(path, { force: true })`.
const RM_FORCE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

/// Moves the checked download onto peerparty.exe. Windows refuses a rename onto a file another rename is replacing at
/// the same moment (EPERM / EBUSY / EACCES): tried again a few times, and when peerparty.exe meanwhile is a file with
/// this very hash (another download of the same release won), that one is kept and this download dropped.
pub async fn rename_into_place(part: &Path, exe: &Path, sha: &str) -> anyhow::Result<()> {
    let mut attempt: u64 = 0;
    loop {
        let err = match tokio::fs::rename(part, exe).await {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        let code = error_code(&err);
        if code != "EPERM" && code != "EBUSY" && code != "EACCES" {
            return Err(err.into());
        }
        let there = hash_file(exe, None).await.ok();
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

pub async fn read_install_record(dir: &Path) -> Option<PeerPartyInstallRecord> {
    let bytes = tokio::fs::read(dir.join(RECORD_NAME)).await.ok()?;
    let value: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()?;
    // An array has no `tag` either: only an object with both texts is a record.
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    let tag = text("tag")?;
    let sha256 = text("sha256")?;
    Some(PeerPartyInstallRecord {
        tag,
        sha256,
        size: json_size(value.get("size")),
        checked_at: text("checkedAt").unwrap_or_default(),
        installed_at: text("installedAt").unwrap_or_default(),
    })
}

async fn write_record(dir: &Path, record: &PeerPartyInstallRecord) -> anyhow::Result<()> {
    tokio::fs::write(dir.join(RECORD_NAME), serde_json::to_string_pretty(record)?).await?;
    Ok(())
}

pub async fn is_file(path: &Path) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(meta) => meta.is_file() && meta.len() > 0,
        Err(_) => false,
    }
}

/// What [`hash_file`] reads from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHash {
    pub sha: String,
    pub size: i64,
    pub head: Vec<u8>,
}

/// The SHA-256 (lowercase hex), size and first `head_bytes` bytes (default 2) of a file on disk.
pub async fn hash_file(path: &Path, head_bytes: Option<usize>) -> anyhow::Result<FileHash> {
    let head_bytes = head_bytes.unwrap_or(2);
    let path = path.to_path_buf();
    crate::main_process::spawn_blocking(move || -> anyhow::Result<FileHash> {
        let mut file = std::fs::File::open(&path)?;
        let mut hash = Sha256::new();
        let mut size: i64 = 0;
        let mut head: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let read = match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => read,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            };
            let data = &chunk[..read];
            hash.update(data);
            if head.len() < head_bytes {
                let take = (head_bytes - head.len()).min(read);
                head.extend_from_slice(&data[..take]);
            }
            size += read as i64;
        }
        Ok(FileHash {
            sha: hex::encode(hash.finalize()),
            size,
            head,
        })
    })
    .await?
}

async fn fetch_latest(http: &Fetch, asset: &str) -> anyhow::Result<Release> {
    let deadline = Instant::now() + Duration::from_millis(LOOKUP_TIMEOUT_MS);
    let mut res: FetchResponse = within(
        deadline,
        http(get_request(
            RELEASES_URL,
            &[
                ("User-Agent", USER_AGENT),
                ("Accept", "application/vnd.github+json"),
            ],
        )),
    )
    .await?;
    if !res.ok() {
        let said = match within(deadline, res.json_body()).await {
            Ok(body) => js_string_or_empty(body.get("message")),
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
    let list: Value = within(deadline, res.json_body())
        .await
        .unwrap_or(Value::Null);
    if let Some(release) = pick_release(&list, Some(asset)) {
        return Ok(release);
    }
    // A readable list with no release carrying this system's file says so, not that GitHub's answer was unreadable.
    if let Some(any) = pick_release(&list, None) {
        return Err(anyhow::anyhow!(t_main(
            "mainPeerParty.release.noExe",
            Some(&translate_vars! { "tag" => any.tag_name, "file" => asset }),
        )));
    }
    Err(anyhow::anyhow!(t_main(
        "mainPeerParty.release.unreadable",
        None
    )))
}

/// The checksum asset's text, or None when it is missing, too large or could not be downloaded.
pub async fn fetch_checksum(
    http: &Fetch,
    asset: Option<&ReleaseAsset>,
    log: &Logger,
) -> Option<String> {
    let asset = asset?;
    if asset.size > CHECKSUM_MAX_BYTES {
        log.warn(format!(
            "PeerParty: {} is {} bytes, not a checksum file",
            asset.name, asset.size
        ));
        return None;
    }
    let download = async {
        let deadline = Instant::now() + Duration::from_millis(LOOKUP_TIMEOUT_MS);
        let mut res = within(
            deadline,
            http(get_request(
                &asset.browser_download_url,
                &[("User-Agent", USER_AGENT)],
            )),
        )
        .await?;
        if !res.ok() {
            anyhow::bail!("HTTP {}", res.status);
        }
        let buf = within(deadline, res.bytes()).await?;
        if buf.len() as i64 > CHECKSUM_MAX_BYTES {
            anyhow::bail!("{} bytes", buf.len());
        }
        Ok::<String, anyhow::Error>(String::from_utf8_lossy(&buf).into_owned())
    };
    match download.await {
        Ok(text) => Some(text),
        Err(err) => {
            log.warn(format!(
                "PeerParty: {} could not be downloaded: {err}",
                asset.name
            ));
            None
        }
    }
}

/// The options of [`download_to`].
#[derive(Clone, Default)]
pub struct DownloadToOptions {
    pub game_id: Option<String>,
    pub on_progress: Option<ProgressFn>,
    pub now: Option<NowFn>,
    pub timeout_ms: Option<u64>,
}

/// Downloads a release asset to `part`, with 'downloading' progress at most every PROGRESS_EVERY_MS (and at the end).
/// Errors on an HTTP error or a timeout (DOWNLOAD_TIMEOUT_MS by default). Of `asset`, its `browser_download_url` and
/// `size` are read.
pub async fn download_to(
    http: &Fetch,
    asset: &ReleaseAsset,
    part: &Path,
    options: DownloadToOptions,
) -> anyhow::Result<()> {
    let deadline =
        Instant::now() + Duration::from_millis(options.timeout_ms.unwrap_or(DOWNLOAD_TIMEOUT_MS));
    let now = || options.now.as_ref().map(|f| f()).unwrap_or_else(now_ms);
    let res = within(
        deadline,
        http(get_request(
            &asset.browser_download_url,
            &[("User-Agent", USER_AGENT)],
        )),
    )
    .await?;
    let status = res.status;
    let ok = res.ok();
    // `asset.size || Number(content-length) || 0`.
    let announced = res
        .header("content-length")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite())
        .map(|n| n as i64)
        .unwrap_or(0);
    let total = if asset.size != 0 {
        asset.size
    } else {
        announced
    };
    let mut body = match res.body {
        Some(body) if ok => body,
        _ => anyhow::bail!("HTTP {status}"),
    };
    let copy = async {
        let mut got: i64 = 0;
        let mut sent_at: i64 = 0;
        let mut file = tokio::fs::File::create(part).await?;
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            got += chunk.len() as i64;
            let t = now();
            if t - sent_at >= PROGRESS_EVERY_MS || got == total {
                sent_at = t;
                if let Some(on_progress) = &options.on_progress {
                    on_progress(PeerPartyProgress {
                        bytes_done: Some(got),
                        bytes_total: Some(total),
                        // Math.round: halves go up.
                        percent: (total > 0).then(|| {
                            ((got as f64 / total as f64) * 100.0 + 0.5)
                                .floor()
                                .min(100.0)
                        }),
                        ..progress(&options.game_id, PeerPartyProgressPhase::Downloading)
                    });
                }
            }
            file.write_all(&chunk).await?;
        }
        // The file is closed (and so complete on disk) before it is hashed.
        file.flush().await?;
        drop(file);
        Ok::<(), anyhow::Error>(())
    };
    within(deadline, copy).await
}

/// The options of [`ensure_peer_party`].
#[derive(Debug, Clone, Default)]
pub struct EnsurePeerPartyOptions {
    pub force: bool,
    pub game_id: Option<String>,
}

/// What [`ensure_peer_party`] gives: the program to start and the release it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredPeerParty {
    pub exe: PathBuf,
    pub tag: String,
}

/// `fs.chmod(path, 0o755)`: executable on Linux; on Windows Node only clears the read-only mark.
async fn make_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).await
    }
    #[cfg(not(unix))]
    {
        let mut permissions = tokio::fs::metadata(path).await?.permissions();
        if permissions.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            tokio::fs::set_permissions(path, permissions).await?;
        }
        Ok(())
    }
}

/// PlayOut's peerparty.exe, downloaded or updated first when needed. With an exe already there it is used as it is
/// when the last release check is younger than UPDATE_CHECK_MS (`force` checks anyway), when GitHub cannot be reached,
/// or while a PeerParty of ours runs (an update waits for the next start). Errors when there is no exe and none could
/// be downloaded and checked.
pub async fn ensure_peer_party(
    deps: &ReleaseDeps,
    options: EnsurePeerPartyOptions,
) -> anyhow::Result<EnsuredPeerParty> {
    let dir = deps.dir.as_path();
    let log = &deps.log;
    let http = deps.fetch.clone().unwrap_or_else(default_fetch);
    let now = || deps.now.as_ref().map(|f| f()).unwrap_or_else(now_ms);
    let game_id = options.game_id.clone();
    let send = |progress: PeerPartyProgress| {
        if let Some(on_progress) = &deps.on_progress {
            on_progress(progress);
        }
    };
    let kind = peer_party_asset(deps.platform.as_deref());
    let exe = dir.join(&kind.name);
    tokio::fs::create_dir_all(dir).await?;
    let record = read_install_record(dir).await;
    let have = is_file(&exe).await;
    let there = |tag: String| EnsuredPeerParty {
        exe: exe.clone(),
        tag,
    };
    let known_tag = || {
        record
            .as_ref()
            .map(|r| r.tag.clone())
            .unwrap_or_else(|| "unknown".to_string())
    };
    if let Some(record) = &record {
        // An unreadable time (JS: NaN) fails both comparisons, so GitHub is asked.
        if let Some(checked_at) = date_parse_ms(&record.checked_at) {
            if have && !options.force && now() - checked_at < UPDATE_CHECK_MS && now() >= checked_at
            {
                return Ok(there(record.tag.clone()));
            }
        }
    }

    send(PeerPartyProgress {
        message: Some("Checking PeerParty…".to_string()),
        ..progress(&game_id, PeerPartyProgressPhase::Checking)
    });
    let release = match fetch_latest(&http, &kind.name).await {
        Ok(release) => release,
        Err(err) => {
            if have {
                log.warn(format!(
                    "PeerParty: release check failed, using the copy there: {err}"
                ));
                return Ok(there(known_tag()));
            }
            let message = t_main(
                "mainPeerParty.release.downloadFailed",
                Some(&translate_vars! { "error" => err.to_string() }),
            );
            return Err(err.context(message));
        }
    };
    let tag = release.tag_name.clone();
    let stamp = DateTime::<Utc>::from_timestamp_millis(now())
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
        // `new Date(NaN).toISOString()` throws a RangeError.
        .ok_or_else(|| anyhow::anyhow!("Invalid time value"))?;
    // The same release, or one older than the copy there (a newer one was pulled): keep the copy, never go down.
    if let Some(record) = &record {
        if have && (record.tag == tag || compare_versions(&tag, &record.tag).unwrap_or(0.0) < 0.0) {
            if record.tag != tag {
                log.info(format!(
                    "PeerParty: the newest release is {tag}, older than {}; keeping {}",
                    record.tag, record.tag
                ));
            }
            write_record(
                dir,
                &PeerPartyInstallRecord {
                    checked_at: stamp,
                    ..record.clone()
                },
            )
            .await?;
            return Ok(there(record.tag.clone()));
        }
    }
    if have && (deps.busy)().await {
        log.info(format!(
            "PeerParty: {tag} is out, but PeerParty runs now; the update waits for the next start"
        ));
        return Ok(there(known_tag()));
    }

    let named = |file: &str| {
        let wanted = file.to_lowercase();
        release
            .assets
            .iter()
            .find(|a| a.name.to_lowercase() == wanted)
    };
    let Some(asset) = named(&kind.name) else {
        if have {
            return Ok(there(known_tag()));
        }
        return Err(anyhow::anyhow!(t_main(
            "mainPeerParty.release.noExe",
            Some(&translate_vars! { "tag" => tag.clone(), "file" => kind.name.clone() }),
        )));
    };
    let checksum_text = fetch_checksum(&http, named(&kind.checksum), log).await;
    let checksum = checksum_text
        .as_deref()
        .and_then(|text| parse_checksum(text, &kind.name));
    if checksum_text.is_some() && checksum.is_none() {
        log.warn(format!(
            "PeerParty: {} names no hash for {}",
            kind.checksum, kind.name
        ));
    }
    let digest = digest_hex(asset.digest.as_deref());
    if checksum.is_none() && digest.is_none() {
        if have {
            log.warn(format!(
                "PeerParty: {tag} cannot be checked (no checksum); keeping the copy there"
            ));
            return Ok(there(known_tag()));
        }
        return Err(anyhow::anyhow!(t_main(
            "mainPeerParty.release.cannotCheck",
            None
        )));
    }
    if checksum.is_none() {
        log.info(format!(
            "PeerParty: {tag} has no checksum file; checking GitHub's digest alone"
        ));
    }

    // A name of its own for each download, so no other download can write into the file being checked.
    let part = dir.join(format!(
        "{}.{}-{}.download",
        kind.name,
        std::process::id(),
        hex::encode(rand::random::<[u8; 6]>())
    ));
    let old = dir.join(format!("{}.old", kind.name));
    let install = async {
        log.info(format!(
            "PeerParty: downloading {tag} ({} bytes)",
            asset.size
        ));
        download_to(
            &http,
            asset,
            &part,
            DownloadToOptions {
                game_id: game_id.clone(),
                now: deps.now.clone(),
                on_progress: deps.on_progress.clone(),
                timeout_ms: None,
            },
        )
        .await?;

        send(PeerPartyProgress {
            message: Some("Checking PeerParty…".to_string()),
            ..progress(&game_id, PeerPartyProgressPhase::Verifying)
        });
        // The finished file itself is checked, not the bytes as they arrived, so the file installed is the file
        // checked.
        let FileHash { sha, size, head } = hash_file(&part, Some(kind.magic.len())).await?;
        let mut problems: Vec<String> = Vec::new();
        if checksum.as_ref().is_some_and(|c| sha != c.sha256) {
            problems.push(t_main(
                "mainPeerParty.release.hashNotChecksum",
                Some(&translate_vars! { "file" => kind.checksum.clone() }),
            ));
        }
        if digest.as_ref().is_some_and(|d| &sha != d) {
            problems.push(t_main("mainPeerParty.release.hashNotGithub", None));
        }
        if asset.size != 0 && size != asset.size {
            problems.push(t_main(
                "mainPeerParty.release.sizeMismatch",
                Some(&translate_vars! { "size" => size, "expected" => asset.size }),
            ));
        }
        if let Some(expected) = checksum.as_ref().and_then(|c| c.size) {
            if size != expected {
                problems.push(t_main(
                    "mainPeerParty.release.sizeMismatchChecksum",
                    Some(&translate_vars! { "size" => size, "expected" => expected }),
                ));
            }
        }
        if head != kind.magic {
            problems.push(t_main(
                if kind.executable {
                    "mainPeerParty.release.notLinux"
                } else {
                    "mainPeerParty.release.notWindows"
                },
                None,
            ));
        }
        if !problems.is_empty() {
            anyhow::bail!(t_main(
                "mainPeerParty.release.checkFailed",
                Some(&translate_vars! { "problems" => problems.join("; ") }),
            ));
        }

        send(PeerPartyProgress {
            message: Some("Installing PeerParty…".to_string()),
            ..progress(&game_id, PeerPartyProgressPhase::Installing)
        });
        // The AppImage runs itself (it carries its own Proton / Wine handling): it only needs to be executable.
        if kind.executable {
            make_executable(&part).await?;
        }
        rm(&old, RM_FORCE).await?;
        if have {
            tokio::fs::rename(&exe, &old).await?;
        }
        if let Err(err) = rename_into_place(&part, &exe, &sha).await {
            if have {
                let _ = tokio::fs::rename(&old, &exe).await;
            }
            return Err(err);
        }
        let _ = rm(&old, RM_FORCE).await;
        write_record(
            dir,
            &PeerPartyInstallRecord {
                tag: tag.clone(),
                sha256: sha.clone(),
                size,
                checked_at: stamp.clone(),
                installed_at: stamp.clone(),
            },
        )
        .await?;
        log.info(format!("PeerParty: {tag} installed (sha256 {sha})"));
        Ok::<EnsuredPeerParty, anyhow::Error>(there(tag.clone()))
    };
    match install.await {
        Ok(installed) => Ok(installed),
        Err(err) => {
            let _ = rm(&part, RM_FORCE).await;
            if have {
                log.warn(format!(
                    "PeerParty: update to {tag} failed, keeping the copy there: {err}"
                ));
                return Ok(there(known_tag()));
            }
            Err(err)
        }
    }
}
