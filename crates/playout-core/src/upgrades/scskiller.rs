//! Shader precompiling through SCSKiller's command line (github.com/BlueHeisenberg/SCSKiller, GPL; PlayOut only drives
//! its exe, docs/research/upgrades/scskiller.md). The portable build is kept unpacked as released (the command line in
//! current\cli finds its tools in ..\native and its data folder beside the .portable marker), its recorder is kept off,
//! and `compile <id>` is streamed into progress lines for the player.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::emulator_setup::sources::digest_hex;
use crate::emulator_setup::types::ResolvedDownload;
use crate::i18n::t_main;
use crate::util::fs::{error_code, path_exists, RenameFn};
use crate::util::paths::resolve;
use crate::util::real_fs::{rm, RmOptions};

const RELEASE_API: &str = "https://api.github.com/repos/BlueHeisenberg/SCSKiller/releases/latest";
const DOWNLOAD_PREFIX: &str = "https://github.com/BlueHeisenberg/SCSKiller/releases/download/";
const SUMS_FILE: &str = "SHA256SUMS-unsigned.txt";
/// The folder (inside the tools folder) holding the unpacked portable build.
pub const SCSKILLER_FOLDER: &str = "SCSKiller";
/// Records which release is unpacked in the SCSKiller folder.
const VERSION_MARKER: &str = ".playout-version";

/// CREATE_NO_WINDOW (`windowsHide: true`).
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A pattern as the original wrote it, with JavaScript's meaning of `\s` / `\S` (a byte order mark counts as a space:
/// Windows programs put one in front of their output; U+0085 does not) and `\d` (ASCII digits only).
fn js_regex(pattern: &str) -> Regex {
    let pattern = pattern
        .replace(r"\s", r"[\s\x{FEFF}--\x{85}]")
        .replace(r"\S", r"[^\s\x{FEFF}--\x{85}]")
        .replace(r"\d", "[0-9]");
    Regex::new(&pattern).expect("static regex")
}

/// JavaScript's `trim()`, which also drops a byte order mark (and keeps U+0085).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}')
}

/// The portable build (the plain SCSKiller.zip refuses to run outside a development setup).
static PORTABLE_ZIP: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"(?i)^SCSKiller-[\d.]+-Portable\.zip$"));
static VERSION_IN_NAME: LazyLock<Regex> = LazyLock::new(|| js_regex(r"[\d.]+\d"));
static CHECKSUM_LINE: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"(?i)^\s*([0-9a-f]{64})\s+\*?(.+?)\s*$"));

/// The newest SCSKiller portable release.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScsKillerRelease {
    /// "1.4.8".
    pub version: String,
    pub zip_url: String,
    /// The release's SHA256SUMS-unsigned.txt, None when the release has none.
    pub sums_url: Option<String>,
    /// "SCSKiller-1.4.8-Portable.zip".
    pub file_name: String,
    /// Size in bytes, when GitHub gives it.
    pub size: Option<u64>,
    /// The zip's SHA-256 from GitHub (the asset digest, else the release notes' checksum list), lower-case hex.
    pub sha256: Option<String>,
}

/// The `<hex>  <name>` line for `file_name` in a sha256sum-style list (case-insensitive name, `*` binary marks too).
pub fn checksum_for(text: &str, file_name: &str) -> Option<String> {
    let want = file_name.to_lowercase();
    let want_in_folder = format!("/{want}");
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let Some(m) = CHECKSUM_LINE.captures(raw) else {
            continue;
        };
        let name = m[2].replace('\\', "/").to_lowercase();
        if name == want || name.ends_with(&want_in_folder) {
            return Some(m[1].to_lowercase());
        }
    }
    None
}

/// `(url) => Promise<unknown>`: a JSON document from the web.
pub type FetchJsonFn = Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<Value>> + Send + Sync>;

/// What [`latest_scs_killer`] needs from outside.
#[derive(Clone)]
pub struct LatestScsKillerDeps {
    pub fetch_json: FetchJsonFn,
}

/// JavaScript's truthiness, for a field of any type.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// The newest SCSKiller portable release from its GitHub, or None when the release has no portable zip.
///
/// PORT-NOTE: the answer is read field by field instead of through sources.rs' `Release`, so one odd entry in the
/// asset list only costs that entry, as in the original.
pub async fn latest_scs_killer(
    deps: LatestScsKillerDeps,
) -> anyhow::Result<Option<ScsKillerRelease>> {
    let release = (deps.fetch_json)(RELEASE_API).await?;
    if truthy(release.get("draft")) {
        return Ok(None);
    }
    let assets: &[Value] = release
        .get("assets")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    let text =
        |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    let Some((zip, name)) = assets.iter().find_map(|asset| {
        let name = text(asset, "name")?;
        PORTABLE_ZIP.is_match(&name).then_some((asset, name))
    }) else {
        return Ok(None);
    };
    let Some(zip_url) =
        text(zip, "browser_download_url").filter(|url| url.starts_with(DOWNLOAD_PREFIX))
    else {
        return Ok(None);
    };
    let sums_url = assets
        .iter()
        .find(|asset| asset.get("name").and_then(Value::as_str) == Some(SUMS_FILE))
        .and_then(|sums| text(sums, "browser_download_url"))
        .filter(|url| url.starts_with(DOWNLOAD_PREFIX));
    let tag = text(&release, "tag_name")
        .filter(|tag| !tag.is_empty())
        .or_else(|| text(&release, "name"))
        .unwrap_or_default();
    let bare_tag = tag.strip_prefix(['v', 'V']).unwrap_or(&tag);
    let version = if !bare_tag.is_empty() {
        bare_tag.to_string()
    } else {
        VERSION_IN_NAME
            .find(&name)
            .map_or_else(|| "latest".to_string(), |m| m.as_str().to_string())
    };
    let sha256 = digest_hex(zip.get("digest").and_then(Value::as_str)).or_else(|| {
        release
            .get("body")
            .and_then(Value::as_str)
            .and_then(|body| checksum_for(body, &name))
    });
    Ok(Some(ScsKillerRelease {
        version,
        zip_url,
        sums_url,
        size: zip
            .get("size")
            .and_then(Value::as_f64)
            .filter(|size| *size > 0.0)
            .map(|size| size as u64),
        sha256,
        file_name: name,
    }))
}

/// The command line's path inside an unpacked portable build.
pub fn scs_killer_exe(root: impl AsRef<Path>) -> PathBuf {
    root.as_ref()
        .join("current")
        .join("cli")
        .join("scskiller.exe")
}

/// `dirname(path)`.
fn dirname(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => path.to_path_buf(),
    }
}

/// SCSKiller's data folder for a portable build's command line (`<root>\data`, beside the .portable marker).
pub fn scs_killer_data_dir(exe: impl AsRef<Path>) -> PathBuf {
    resolve(dirname(exe.as_ref()).join("..").join("..")).join("data")
}

/// The name of the folder an earlier SCSKiller install is moved to while an update swaps folders.
const OLD_SUFFIX: &str = ".old";

/// `<path><suffix>`: a suffix on the whole file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// `fs.rm(path, { recursive: true, force: true })`.
async fn remove(path: &Path) -> io::Result<()> {
    rm(
        path,
        RmOptions {
            recursive: true,
            force: true,
            ..RmOptions::default()
        },
    )
    .await
}

fn real_rename() -> RenameFn {
    Arc::new(|from: &Path, to: &Path| {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        async move { tokio::fs::rename(from, to).await }.boxed()
    })
}

/// Renames a folder, trying again for a moment while Windows still holds it (antivirus scanning a folder that was just
/// moved, a closing program); a lasting lock still fails.
async fn rename_retry(rename: &RenameFn, from: &Path, to: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match rename(from, to).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                if attempt >= 5 || !matches!(error_code(&err), "EPERM" | "EBUSY" | "EACCES") {
                    return Err(err);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        attempt += 1;
    }
}

/// Finishes or undoes a folder swap an earlier ensure_scs_killer left half done (PlayOut closed, a lock that outlived a
/// rollback): with no install folder the moved-away install goes back; with both, a data folder still in the old one is
/// moved into the install, then the old folder goes. Never deletes a folder that still holds SCSKiller's data.
async fn recover_swap(rename: &RenameFn, root: &Path, old: &Path) -> io::Result<()> {
    if !path_exists(old).await {
        return Ok(());
    }
    if !path_exists(root).await {
        return rename_retry(rename, old, root).await;
    }
    if path_exists(old.join("data")).await {
        if path_exists(root.join("data")).await {
            return Ok(()); // Both have data: keep both, nothing is deleted.
        }
        rename_retry(rename, &old.join("data"), &root.join("data")).await?;
    }
    let _ = remove(old).await;
    Ok(())
}

/// What [`ensure_scs_killer`] needs from outside.
#[derive(Clone)]
pub struct EnsureScsKillerDeps {
    /// Downloads a file into a folder; answers the file's path.
    #[allow(clippy::type_complexity)]
    pub download: Arc<
        dyn Fn(ResolvedDownload, &Path) -> BoxFuture<'static, anyhow::Result<PathBuf>>
            + Send
            + Sync,
    >,
    pub fetch_text: Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>,
    /// Unpacks a zip into a folder.
    pub extract_zip:
        Arc<dyn Fn(&Path, &Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    /// A file's SHA-256 as hex.
    pub sha256: Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>,
}

/// The ensure_scs_killer calls, one after the other.
static ENSURE_QUEUE: LazyLock<Arc<tokio::sync::Mutex<()>>> =
    LazyLock::new(|| Arc::new(tokio::sync::Mutex::new(())));

/// The path of SCSKiller's command line, downloading and unpacking `release` into `<tools_dir>\SCSKiller` first when
/// that version is not there yet. The zip's SHA-256 must match the GitHub checksum (asset digest / release notes) and
/// SHA256SUMS-unsigned.txt when that lists the zip (it normally lists only SCSKiller.zip; when it cannot be fetched the
/// GitHub checksum is used alone); with neither checksum, nothing is downloaded. The zip is unpacked as released (cli
/// needs ..\native, the data folder sits beside .portable). On an update the old install is first renamed away (which
/// fails cleanly while SCSKiller runs), the new one put in its place and SCSKiller's data folder moved over; any failure
/// puts the old install back, and the data folder is never deleted. Calls run one at a time (two games precompiling at
/// once share the staging folders), so a later call finds the version the earlier one put in and downloads nothing.
pub async fn ensure_scs_killer(
    release: &ScsKillerRelease,
    tools_dir: impl AsRef<Path>,
    deps: EnsureScsKillerDeps,
) -> anyhow::Result<PathBuf> {
    ensure_scs_killer_with(release, tools_dir.as_ref(), deps, real_rename()).await
}

/// [`ensure_scs_killer`] with its own folder rename (the seam the TypeScript tests had by spying on `fs.rename`).
pub(crate) async fn ensure_scs_killer_with(
    release: &ScsKillerRelease,
    tools_dir: &Path,
    deps: EnsureScsKillerDeps,
    rename: RenameFn,
) -> anyhow::Result<PathBuf> {
    let turn = ENSURE_QUEUE.clone().lock_owned().await;
    let (release, tools_dir) = (release.clone(), tools_dir.to_path_buf());
    // A task of its own: as a JS promise, a swap that began runs to its end even when the caller stops waiting.
    let work = crate::main_process::spawn_awaited(async move {
        let _turn = turn;
        ensure_now(&release, &tools_dir, &deps, &rename).await
    });
    match work.await {
        Ok(result) => result,
        Err(err) => Err(err.into()),
    }
}

/// ensure_scs_killer's work, for one call at a time.
async fn ensure_now(
    release: &ScsKillerRelease,
    tools_dir: &Path,
    deps: &EnsureScsKillerDeps,
    rename: &RenameFn,
) -> anyhow::Result<PathBuf> {
    let root = tools_dir.join(SCSKILLER_FOLDER);
    let old = with_suffix(&root, OLD_SUFFIX);
    let exe = scs_killer_exe(&root);
    recover_swap(rename, &root, &old).await?;
    let marker = tokio::fs::read(root.join(VERSION_MARKER))
        .await
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    if js_trim(&marker) == release.version && path_exists(&exe).await {
        return Ok(exe);
    }

    if !release.zip_url.starts_with(DOWNLOAD_PREFIX) {
        return Err(anyhow!(
            "SCSKiller: refusing a download from outside its GitHub: {}",
            release.zip_url
        ));
    }
    let github = release
        .sha256
        .as_deref()
        .map(str::to_lowercase)
        .filter(|sha| !sha.is_empty());
    let mut sums: Option<String> = None;
    if let Some(sums_url) = release.sums_url.as_deref().filter(|url| !url.is_empty()) {
        match (deps.fetch_text)(sums_url).await {
            Ok(text) => sums = Some(text),
            // The list normally names only SCSKiller.zip, so the GitHub checksum is enough when there is one.
            Err(err) => {
                if github.is_none() {
                    return Err(err);
                }
            }
        }
    }
    let listed = sums
        .as_deref()
        .and_then(|sums| checksum_for(sums, &release.file_name));
    if let (Some(listed), Some(github)) = (&listed, &github) {
        if listed != github {
            return Err(anyhow!(
                "SCSKiller {}: the published checksums of {} disagree",
                release.version,
                release.file_name
            ));
        }
    }
    let Some(expected) = listed.or(github) else {
        return Err(anyhow!(
            "SCSKiller {}: no checksum is published for {}",
            release.version,
            release.file_name
        ));
    };

    let staging = tools_dir.join(format!("{SCSKILLER_FOLDER}.download"));
    let unpacked = tools_dir.join(format!("{SCSKILLER_FOLDER}.new"));
    remove(&staging).await?;
    remove(&unpacked).await?;
    let work = async {
        let zip = (deps.download)(
            ResolvedDownload {
                version: release.version.clone(),
                url: release.zip_url.clone(),
                file_name: release.file_name.clone(),
                sha256: Some(expected.clone()),
                size: release.size,
            },
            &staging,
        )
        .await?;
        let actual = (deps.sha256)(&zip).await?.to_lowercase();
        if actual != expected {
            return Err(anyhow!(
                "SCSKiller {}: {} failed its checksum check",
                release.version,
                release.file_name
            ));
        }
        (deps.extract_zip)(&zip, &unpacked).await?;
        if !path_exists(scs_killer_exe(&unpacked)).await
            || !path_exists(unpacked.join("current").join("native")).await
        {
            return Err(anyhow!(
                "SCSKiller {}: the download is not the portable build expected",
                release.version
            ));
        }
        swap_in(rename, &unpacked, &root, &old, &release.version).await?;
        tokio::fs::write(root.join(VERSION_MARKER), &release.version).await?;
        Ok(exe)
    };
    let result = work.await;
    // Neither folder ever holds SCSKiller's data here: it is only moved between the old and the new install.
    let _ = remove(&staging).await;
    let _ = remove(&unpacked).await;
    result
}

/// Puts the unpacked build in place of the install at `root`, keeping SCSKiller's own state (its settings with the
/// recorder off, scan caches, per-game compile records): root -> old, unpacked -> root, old\data -> root\data, then old
/// is removed. A failure puts the old install back where it can; the data folder is only ever renamed, never deleted.
async fn swap_in(
    rename: &RenameFn,
    unpacked: &Path,
    root: &Path,
    old: &Path,
    version: &str,
) -> anyhow::Result<()> {
    let busy = |err: io::Error| {
        anyhow!(t_main(
            "mainUpgrades.shaders.installBusy",
            Some(&translate_vars! { "version" => version, "error" => err.to_string() }),
        ))
    };
    let had_root = path_exists(root).await;
    if had_root {
        rename_retry(rename, root, old).await.map_err(busy)?;
    }
    if let Err(err) = rename_retry(rename, unpacked, root).await {
        if had_root {
            let _ = rename_retry(rename, old, root).await;
        }
        return Err(busy(err));
    }
    if !had_root {
        return Ok(());
    }
    let old_data = old.join("data");
    if path_exists(&old_data).await {
        let root_data = root.join("data");
        let moved = async {
            remove(&root_data).await?;
            rename_retry(rename, &old_data, &root_data).await
        };
        if let Err(err) = moved.await {
            // Undo: the new build goes back to the staging folder and the old install (data and all) returns.
            let undone = async {
                rename_retry(rename, root, unpacked).await?;
                rename_retry(rename, old, root).await
            };
            if undone.await.is_err() {
                return Err(anyhow!(t_main(
                    "mainUpgrades.shaders.installFailedKept",
                    Some(
                        &translate_vars! { "version" => version, "folder" => old.to_string_lossy() }
                    ),
                )));
            }
            return Err(busy(err));
        }
    }
    let _ = remove(old).await;
    Ok(())
}

/// The file operations disable_recorder uses (tests pass fakes; the default is the real file system).
#[async_trait]
pub trait RecorderSettingsIo: Send + Sync {
    /// The file's text, None when it cannot be read.
    async fn read_file(&self, path: &Path) -> anyhow::Result<Option<String>>;
    async fn write_file(&self, path: &Path, text: &str) -> anyhow::Result<()>;
}

/// The real file system.
struct RealSettingsIo;

#[async_trait]
impl RecorderSettingsIo for RealSettingsIo {
    async fn read_file(&self, path: &Path) -> anyhow::Result<Option<String>> {
        Ok(tokio::fs::read(path)
            .await
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }

    async fn write_file(&self, path: &Path, text: &str) -> anyhow::Result<()> {
        let part = with_suffix(path, ".playout-tmp");
        tokio::fs::write(&part, text).await?;
        tokio::fs::rename(&part, path).await?;
        Ok(())
    }
}

/// Turns off SCSKiller's "Record in all compatible games" switch (RecordAllGames false, WelcomeSeen true) in
/// `<state_dir>\settings.json`, so its recorder never goes into games even if its app is opened. The command line never
/// installs recorders itself. The file is patched in place (its other fields kept); a missing or unreadable file is left
/// alone. `state_dir` defaults to the installed build's folder (%LOCALAPPDATA%\SCSKiller); PlayOut's portable copy keeps
/// its state in scs_killer_data_dir(exe). `io` defaults to the real file system.
pub async fn disable_recorder(
    state_dir: Option<&Path>,
    io: Option<&dyn RecorderSettingsIo>,
) -> anyhow::Result<()> {
    let state_dir = match state_dir {
        Some(dir) => dir.to_path_buf(),
        None => {
            PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("SCSKiller")
        }
    };
    let io = io.unwrap_or(&RealSettingsIo);
    let file = state_dir.join("settings.json");
    let Some(text) = io.read_file(&file).await? else {
        return Ok(());
    };
    let Ok(Value::Object(mut settings)) =
        serde_json::from_str::<Value>(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
    else {
        return Ok(());
    };
    if settings.get("RecordAllGames") == Some(&Value::Bool(false))
        && settings.get("WelcomeSeen") == Some(&Value::Bool(true))
    {
        return Ok(());
    }
    settings.insert("RecordAllGames".to_string(), Value::Bool(false));
    settings.insert("WelcomeSeen".to_string(), Value::Bool(true));
    io.write_file(&file, &serde_json::to_string_pretty(&settings)?)
        .await
}

/// Which of a program's output streams a line came from.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolStream {
    #[serde(rename = "stdout")]
    Stdout,
    #[serde(rename = "stderr")]
    Stderr,
}

impl ToolStream {
    pub fn as_str(&self) -> &'static str {
        match self {
            ToolStream::Stdout => "stdout",
            ToolStream::Stderr => "stderr",
        }
    }
}

impl std::str::FromStr for ToolStream {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "stdout" => Ok(ToolStream::Stdout),
            "stderr" => Ok(ToolStream::Stderr),
            other => Err(anyhow!("unknown stream {other}")),
        }
    }
}

/// A running command-line tool: its exit code (None when it could not start or was killed), and a tree kill.
#[derive(Clone)]
pub struct ToolProcess {
    /// Resolves once the program ended and its output was handed over. A clone can be awaited again.
    pub exited: Shared<BoxFuture<'static, Option<i32>>>,
    kill_tree: Arc<dyn Fn() + Send + Sync>,
}

impl ToolProcess {
    pub fn new(
        exited: BoxFuture<'static, Option<i32>>,
        kill_tree: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        ToolProcess {
            exited: exited.shared(),
            kill_tree: Arc::new(kill_tree),
        }
    }

    /// Kills the program and every process it started.
    pub fn kill_tree(&self) {
        (self.kill_tree)()
    }
}

/// `(line, stream) => void`: one line of a program's output.
pub type OnToolLine = Arc<dyn Fn(&str, ToolStream) + Send + Sync>;

/// The `{ cwd, onLine }` options of a [`SpawnTool`].
#[derive(Clone)]
pub struct SpawnToolOptions {
    pub cwd: PathBuf,
    pub on_line: OnToolLine,
}

/// Starts a program without a shell and hands over its output line by line.
pub type SpawnTool = Arc<dyn Fn(&Path, &[String], SpawnToolOptions) -> ToolProcess + Send + Sync>;

/// Splits a stream's chunks into lines (CRLF, LF or a bare CR as console progress uses), UTF-8 decoded.
pub struct LineSplitter<F: FnMut(&str)> {
    on_line: F,
    /// The bytes of a character split between two chunks.
    partial: Vec<u8>,
    rest: String,
}

/// A [`LineSplitter`] handing its lines to `on_line`.
pub fn line_splitter<F: FnMut(&str)>(on_line: F) -> LineSplitter<F> {
    LineSplitter {
        on_line,
        partial: Vec::new(),
        rest: String::new(),
    }
}

impl<F: FnMut(&str)> LineSplitter<F> {
    /// Adds the next piece of the stream.
    pub fn push(&mut self, chunk: &[u8]) {
        self.partial.extend_from_slice(chunk);
        let bytes = std::mem::take(&mut self.partial);
        let mut left: &[u8] = &bytes;
        loop {
            match std::str::from_utf8(left) {
                Ok(text) => {
                    self.rest.push_str(text);
                    break;
                }
                Err(err) => {
                    let (good, bad) = left.split_at(err.valid_up_to());
                    self.rest.push_str(&String::from_utf8_lossy(good));
                    match err.error_len() {
                        Some(len) => {
                            self.rest.push('\u{FFFD}');
                            left = &bad[len..];
                        }
                        // The start of a character whose other bytes are in the next chunk.
                        None => {
                            self.partial = bad.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        self.flush();
    }

    /// The stream ended: the last line, when it has no line end, is handed over too.
    pub fn end(&mut self) {
        if !std::mem::take(&mut self.partial).is_empty() {
            self.rest.push('\u{FFFD}');
        }
        self.flush();
        let rest = std::mem::take(&mut self.rest);
        let rest = rest.strip_suffix('\r').unwrap_or(&rest);
        if !rest.is_empty() {
            (self.on_line)(rest);
        }
    }

    fn flush(&mut self) {
        let text = std::mem::take(&mut self.rest);
        let mut start = 0;
        while let Some(found) = text[start..].find(['\r', '\n']) {
            let at = start + found;
            let next = if text[at..].starts_with("\r\n") {
                at + 2
            } else if text[at..].starts_with('\r') && at + 1 == text.len() {
                // A CR at the very end may be the first half of a CRLF split across chunks: it waits for the next
                // chunk.
                break;
            } else {
                at + 1
            };
            (self.on_line)(&text[start..at]);
            start = next;
        }
        self.rest = text[start..].to_string();
    }
}

/// Node's message for a program that cannot be started: `spawn <file> ENOENT` for the errors it reports through the
/// child's 'error' event, `spawn EPERM` for those spawn() throws.
///
/// PORT-NOTE: an error libuv has no name for was `spawn UNKNOWN`; the system's own text is added to it.
fn spawn_error_message(file: &Path, err: &io::Error) -> String {
    match error_code(err) {
        "" | "UNKNOWN" => format!("spawn UNKNOWN: {err}"),
        code @ ("EACCES" | "EAGAIN" | "EMFILE" | "ENFILE" | "ENOENT") => {
            format!("spawn {} {code}", file.display())
        }
        code => format!("spawn {code}"),
    }
}

/// Reads a pipe to its end, line by line; answers the splitter, which may still hold the last line.
fn read_lines<R, F>(stream: Option<R>, mut splitter: LineSplitter<F>) -> JoinHandle<LineSplitter<F>>
where
    R: AsyncRead + Unpin + Send + 'static,
    F: FnMut(&str) + Send + 'static,
{
    crate::main_process::spawn_awaited(async move {
        if let Some(mut stream) = stream {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => splitter.push(&buffer[..n]),
                }
            }
        }
        splitter
    })
}

/// The program's exit code, killing it (not its children) whenever `kill` asks.
async fn wait_for_exit(child: &mut Child, kill: &Notify) -> Option<i32> {
    loop {
        tokio::select! {
            status = child.wait() => return status.ok().and_then(|status| status.code()),
            _ = kill.notified() => {
                let _ = child.start_kill();
            }
        }
    }
}

/// The real SpawnTool: a process without a shell, hidden window, `taskkill /T /F` for the tree kill. Call it inside the
/// tokio runtime.
pub fn spawn_tool(file: &Path, args: &[String], options: SpawnToolOptions) -> ToolProcess {
    let on_line = options.on_line;
    let could_not_start = |message: &str| {
        on_line(message, ToolStream::Stderr);
        ToolProcess::new(futures::future::ready(None).boxed(), || {})
    };
    let runtime = match tokio::runtime::Handle::try_current() {
        Ok(runtime) => runtime,
        Err(err) => return could_not_start(&err.to_string()),
    };
    let mut command = Command::new(file);
    command
        .args(args)
        .current_dir(&options.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return could_not_start(&spawn_error_message(file, &err)),
    };
    crate::util::child_job::end_with_playout(&child);

    let pid = child.id();
    let kill = Arc::new(Notify::new());
    let out_line = on_line.clone();
    let out = read_lines(
        child.stdout.take(),
        line_splitter(move |line: &str| out_line(line, ToolStream::Stdout)),
    );
    let err_line = on_line.clone();
    let errs = read_lines(
        child.stderr.take(),
        line_splitter(move |line: &str| err_line(line, ToolStream::Stderr)),
    );
    let (closed, exited) = oneshot::channel::<Option<i32>>();
    let asked = kill.clone();
    tokio::spawn(async move {
        let code = wait_for_exit(&mut child, &asked).await;
        // Node's 'close': the program exited and both pipes ended (a child of its may hold them open for longer).
        let (out, errs) = (out.await, errs.await);
        if let Ok(mut out) = out {
            out.end();
        }
        if let Ok(mut errs) = errs {
            errs.end();
        }
        let _ = closed.send(code);
        // The handle is kept until here, so Windows gives the process id to no other program before that.
        drop(child);
    });

    let done = exited.map(|code| code.unwrap_or(None)).boxed().shared();
    let ended = done.clone();
    ToolProcess::new(done.boxed(), move || {
        // PORT-NOTE: nothing to kill once the program and its output ended; the original would still have run
        // taskkill on a process id that may by then be another program's.
        if ended.peek().is_some() {
            return;
        }
        if cfg!(windows) {
            if let Some(pid) = pid.filter(|pid| *pid != 0) {
                let _in_runtime = runtime.enter();
                let mut killer = Command::new("taskkill");
                killer
                    .args(["/T", "/F", "/PID", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                #[cfg(windows)]
                killer.creation_flags(CREATE_NO_WINDOW);
                // taskkill that cannot start, or that ends without killing the tree, falls back to killing the program.
                if let Ok(mut killer) = killer.spawn() {
                    let kill = kill.clone();
                    tokio::spawn(async move {
                        if !killer.wait().await.is_ok_and(|status| status.success()) {
                            kill.notify_one();
                        }
                    });
                    return;
                }
            }
        }
        kill.notify_one();
    })
}

/// The game to precompile.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ShaderTarget {
    /// Steam games: the appid (SCSKiller's id is then steam:<appid>).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_app_id: Option<String>,
    pub install_dir: PathBuf,
    pub title: String,
    /// Other games: the game's exe, so SCSKiller can add it by hand (`add <exe> <folder>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<PathBuf>,
}

/// What compile_shaders ends with.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ShaderResult {
    pub ok: bool,
    pub message: String,
    /// SCSKiller cannot precompile this game (or anything on this graphics card).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported: Option<bool>,
}

impl ShaderResult {
    fn success(message: String) -> Self {
        ShaderResult {
            ok: true,
            message,
            unsupported: None,
        }
    }

    fn failed(message: String) -> Self {
        ShaderResult {
            ok: false,
            message,
            unsupported: None,
        }
    }

    fn unsupported(message: String) -> Self {
        ShaderResult {
            ok: false,
            message,
            unsupported: Some(true),
        }
    }

    fn cancelled() -> Self {
        ShaderResult::failed("Cancelled".to_string())
    }
}

/// One parsed `compile` progress line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompileLine {
    pub game_id: String,
    pub stage: String,
    /// Done / total of the stage, when the line has them.
    pub done: Option<u64>,
    pub total: Option<u64>,
    /// Percent of the stage (Planning, Materializing, Merging), when the line has one.
    pub percent: Option<f64>,
    pub failed: Option<u64>,
    /// The text after " - " (an error on Failed, a note on Waiting / Paused).
    pub note: Option<String>,
}

const STAGES: [&str; 12] = [
    "Waiting",
    "Indexing",
    "Planning",
    "Materializing",
    "Warming",
    "Merging",
    "Paused",
    "Done",
    "Failed",
    "Stopped",
    "Saving",
    "Finishing",
];

static COMPILE_LINE: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"^\s*\d{1,2}:\d\d:\d\d\s+(\S+)\s+([A-Za-z]+)(.*)$"));
static COUNTS: LazyLock<Regex> = LazyLock::new(|| js_regex(r"(\d+)/(\d+)"));
static PERCENT: LazyLock<Regex> = LazyLock::new(|| js_regex(r"(\d+(?:[.,]\d+)?)%"));
static FAILED: LazyLock<Regex> = LazyLock::new(|| js_regex(r"\((\d+) failed"));

/// A count of decimal digits (one too long for a u64 is the biggest one).
fn digits(text: &str) -> u64 {
    text.parse().unwrap_or(u64::MAX)
}

/// Parses `HH:mm:ss <gameId> <Stage><details>`; None for any other line.
pub fn parse_compile_line(line: &str) -> Option<CompileLine> {
    let m = COMPILE_LINE.captures(line)?;
    if !STAGES.contains(&&m[2]) {
        return None;
    }
    let rest = m.get(3).map_or("", |rest| rest.as_str());
    let counts = COUNTS.captures(rest);
    Some(CompileLine {
        game_id: m[1].to_string(),
        stage: m[2].to_string(),
        done: counts.as_ref().map(|c| digits(&c[1])),
        total: counts.as_ref().map(|c| digits(&c[2])),
        percent: PERCENT
            .captures(rest)
            .and_then(|p| p[1].replace(',', ".").parse().ok()),
        failed: FAILED.captures(rest).map(|f| digits(&f[1])),
        note: rest
            .split_once(" - ")
            .map(|(_, note)| js_trim(note))
            .filter(|note| !note.is_empty())
            .map(str::to_string),
    })
}

/// Where each stage sits on the whole compile's bar (Warming is the long part).
fn stage_span(stage: &str) -> Option<(f64, f64)> {
    Some(match stage {
        "Indexing" => (0.0, 0.05),
        "Planning" => (0.05, 0.15),
        "Materializing" => (0.15, 0.25),
        "Warming" => (0.25, 0.95),
        "Merging" => (0.95, 0.98),
        "Saving" => (0.98, 0.99),
        "Finishing" => (0.99, 1.0),
        "Done" => (1.0, 1.0),
        _ => return None,
    })
}

/// `n.toLocaleString('en-US')` of a count: thousands separated by commas.
fn count(n: u64) -> String {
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

/// The whole compile's progress (0..1) at a line, or None when the line says nothing about it.
pub fn compile_progress(line: &CompileLine) -> Option<f64> {
    let (start, end) = stage_span(&line.stage)?;
    let within = match (line.percent, line.done, line.total) {
        (Some(percent), _, _) => percent / 100.0,
        (None, Some(done), Some(total)) if total > 0 => done as f64 / total as f64,
        _ => 0.0,
    };
    Some(start + (end - start) * within.clamp(0.0, 1.0))
}

static PAUSED_PREFIX: LazyLock<Regex> = LazyLock::new(|| js_regex(r"(?i)^paused\s*"));

/// A plain-English line for the player.
pub fn compile_message(line: &CompileLine) -> String {
    // Whole sentences per case (with or without the percent, the counts or the failures), never glued pieces.
    let with_percent = |key: &str, key_percent: &str| match line.percent {
        Some(percent) => t_main(
            key_percent,
            // Math.round: halves go up.
            Some(&translate_vars! { "percent" => (percent + 0.5).floor() }),
        ),
        None => t_main(key, None),
    };
    let counted = line.done.zip(line.total);
    let failed = line.failed.filter(|failed| *failed > 0);
    let note = line.note.as_deref().filter(|note| !note.is_empty());
    match line.stage.as_str() {
        "Waiting" => match note {
            Some(note) => t_main(
                "mainUpgrades.compile.waitingWhy",
                Some(&translate_vars! { "note" => note }),
            ),
            None => t_main("mainUpgrades.compile.waiting", None),
        },
        "Indexing" => match counted {
            Some((done, total)) => t_main(
                "mainUpgrades.compile.indexingCount",
                Some(&translate_vars! { "done" => count(done), "total" => count(total) }),
            ),
            None => t_main("mainUpgrades.compile.indexing", None),
        },
        "Planning" => with_percent(
            "mainUpgrades.compile.planning",
            "mainUpgrades.compile.planningPercent",
        ),
        "Materializing" => with_percent(
            "mainUpgrades.compile.preparing",
            "mainUpgrades.compile.preparingPercent",
        ),
        "Warming" => match (counted, failed) {
            (None, _) => t_main("mainUpgrades.compile.compiling", None),
            (Some((done, total)), Some(failed)) => t_main(
                "mainUpgrades.compile.compilingCountFailed",
                Some(&translate_vars! {
                    "done" => count(done),
                    "total" => count(total),
                    "failed" => count(failed),
                }),
            ),
            (Some((done, total)), None) => t_main(
                "mainUpgrades.compile.compilingCount",
                Some(&translate_vars! { "done" => count(done), "total" => count(total) }),
            ),
        },
        "Merging" => with_percent(
            "mainUpgrades.compile.merging",
            "mainUpgrades.compile.mergingPercent",
        ),
        "Saving" => t_main("mainUpgrades.compile.saving", None),
        "Finishing" => t_main("mainUpgrades.compile.finishing", None),
        "Paused" => {
            let why = note.map(|note| PAUSED_PREFIX.replace(note, ""));
            match why.filter(|why| !why.is_empty()) {
                Some(why) => t_main(
                    "mainUpgrades.compile.pausedWhy",
                    Some(&translate_vars! { "why" => why }),
                ),
                None => t_main("mainUpgrades.compile.paused", None),
            }
        }
        "Done" => match (line.done, failed) {
            (None, _) => t_main("mainUpgrades.compile.done", None),
            (Some(done), Some(failed)) => t_main(
                "mainUpgrades.compile.doneCountFailed",
                Some(&translate_vars! { "done" => count(done), "failed" => count(failed) }),
            ),
            (Some(done), None) => t_main(
                "mainUpgrades.compile.doneCount",
                Some(&translate_vars! { "done" => count(done) }),
            ),
        },
        "Failed" => match note {
            Some(note) => t_main(
                "mainUpgrades.compile.failedWhy",
                Some(&translate_vars! { "note" => note }),
            ),
            None => t_main("mainUpgrades.compile.failed", None),
        },
        "Stopped" => t_main("mainUpgrades.compile.stopped", None),
        other => other.to_string(),
    }
}

/// Error texts meaning SCSKiller cannot do this game (or this PC) at all.
static UNSUPPORTED_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    js_regex(
        "(?i)not supported|aren't supported|isn't supported|unsupported|can't reach this game|\
         no shaders it can compile|no game matches|encrypted game files",
    )
});
static ERROR_LINE: LazyLock<Regex> = LazyLock::new(|| js_regex(r"(?i)^\s*error:\s*(.+)$"));
static ANY_ERROR: LazyLock<Regex> = LazyLock::new(|| js_regex(r"(?i)error:"));

struct ErrorText {
    text: String,
    from_error: bool,
}

/// SCSKiller's `error: ...` text without the prefix (`from_error` true), else the last non-empty line, which may be one
/// of its diagnostic log lines and so never decides that a game is unsupported.
fn error_text(lines: &[String]) -> Option<ErrorText> {
    if let Some(m) = lines
        .iter()
        .rev()
        .find_map(|line| ERROR_LINE.captures(line))
    {
        return Some(ErrorText {
            text: js_trim(&m[1]).to_string(),
            from_error: true,
        });
    }
    lines
        .iter()
        .rev()
        .map(|line| js_trim(line))
        .find(|line| !line.is_empty())
        .map(|line| ErrorText {
            text: line.to_string(),
            from_error: false,
        })
}

static GPU_LINE: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^\s*GPU:.*\(([^()]*)\)\s*$"));

/// The `GPU: <name>, driver <v> (<profile>)` line's profile.
pub fn parse_gpu_profile<S: AsRef<str>>(stdout: &[S]) -> Option<String> {
    stdout
        .iter()
        .find_map(|line| GPU_LINE.captures(line.as_ref()))
        .map(|m| js_trim(&m[1]).to_string())
}

/// What `status <id>` says of a game.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameStatus {
    pub install: Option<String>,
    pub status: Option<String>,
    pub reason: Option<String>,
}

static STATUS_LINE: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"^\s+status\s+([A-Za-z]+)(?::\s*(.*))?$"));
static INSTALL_LINE: LazyLock<Regex> = LazyLock::new(|| js_regex(r"^\s+install\s+(.+)$"));

/// `status <id>`: the game's install folder and status ("Ready") with its reason.
pub fn parse_game_status<S: AsRef<str>>(stdout: &[S]) -> GameStatus {
    let mut found = GameStatus::default();
    for line in stdout {
        let line = line.as_ref();
        if found.status.is_none() {
            if let Some(s) = STATUS_LINE.captures(line) {
                found.status = Some(s[1].to_string());
                found.reason = s
                    .get(2)
                    .map(|reason| js_trim(reason.as_str()))
                    .filter(|reason| !reason.is_empty())
                    .map(str::to_string);
                continue;
            }
        }
        if found.install.is_none() {
            found.install = INSTALL_LINE
                .captures(line)
                .map(|i| js_trim(&i[1]).to_string());
        }
    }
    found
}

/// One row of `scan` / `status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameRow {
    pub status: String,
    pub id: String,
    pub name: String,
}

static ROW_LINE: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"^(\S+)\s+(\S+)\s+(.*?)((?: {2}\[[^\]]*\])*) {2}- (.*)$"));

/// The rows of `scan` / `status`: status name, id and name.
pub fn parse_game_rows<S: AsRef<str>>(stdout: &[S]) -> Vec<GameRow> {
    stdout
        .iter()
        .filter_map(|line| ROW_LINE.captures(line.as_ref()))
        .map(|m| GameRow {
            status: m[1].to_string(),
            id: m[2].to_string(),
            name: js_trim(&m[3]).to_string(),
        })
        .collect()
}

fn same_path(a: &Path, b: &Path) -> bool {
    let key = |path: &Path| {
        resolve(path)
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    key(a) == key(b)
}

static NOT_NAME: LazyLock<Regex> = LazyLock::new(|| js_regex("[^a-z0-9]+"));

fn simple_name(s: &str) -> String {
    let name = s.to_lowercase().replace(['™', '®', '©'], "");
    NOT_NAME.replace_all(&name, " ").trim().to_string()
}

/// How long a cancel waits for the killed process tree to end before returning anyway.
const KILL_WAIT_MS: u64 = 5000;

/// A step of [`compile_shaders`], for the player.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ShaderProgress {
    /// 0..1, None when unknown.
    pub progress: Option<f64>,
    pub message: String,
}

/// `(p) => void`: where [`compile_shaders`] reports its progress.
pub type OnShaderProgress = Arc<dyn Fn(ShaderProgress) + Send + Sync>;

/// What [`compile_shaders`] needs from outside.
#[derive(Clone)]
pub struct CompileShadersDeps {
    pub spawn: SpawnTool,
    /// The file access for SCSKiller's settings.json (default: the real file system).
    pub settings_io: Option<Arc<dyn RecorderSettingsIo>>,
    /// How long a cancel waits for the killed tree to end (default 5 seconds).
    pub kill_wait_ms: Option<u64>,
}

/// How one run of the command line ended.
struct ToolRun {
    code: Option<i32>,
    stdout: Vec<String>,
    stderr: Vec<String>,
    aborted: bool,
}

/// The most lines kept of each stream.
const STDOUT_LINES: usize = 20_000;
const STDERR_LINES: usize = 2000;

/// Runs SCSKiller's command line once, handing each stdout line to `on_stdout`.
async fn run_tool(
    exe: &Path,
    args: &[&str],
    on_stdout: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    signal: &CancellationToken,
    deps: &CompileShadersDeps,
) -> ToolRun {
    if signal.is_cancelled() {
        return ToolRun {
            code: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            aborted: true,
        };
    }
    let stdout: Arc<Mutex<Vec<String>>> = Arc::default();
    let stderr: Arc<Mutex<Vec<String>>> = Arc::default();
    let on_line: OnToolLine = {
        let (stdout, stderr) = (stdout.clone(), stderr.clone());
        Arc::new(move |line: &str, stream: ToolStream| {
            let (lines, most) = match stream {
                ToolStream::Stdout => (&stdout, STDOUT_LINES),
                ToolStream::Stderr => (&stderr, STDERR_LINES),
            };
            {
                let mut lines = lines.lock();
                if lines.len() < most {
                    lines.push(line.to_string());
                }
            }
            if stream == ToolStream::Stdout {
                if let Some(on_stdout) = &on_stdout {
                    on_stdout(line);
                }
            }
        })
    };
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    let proc = (deps.spawn)(
        exe,
        &args,
        SpawnToolOptions {
            cwd: dirname(exe),
            on_line,
        },
    );
    let code = tokio::select! {
        biased;
        code = proc.exited.clone() => code,
        // A cancel kills the tree and stops waiting a little later even if the program (or a child holding its output)
        // lives on.
        _ = signal.cancelled() => {
            proc.kill_tree();
            let wait = Duration::from_millis(deps.kill_wait_ms.unwrap_or(KILL_WAIT_MS));
            tokio::time::timeout(wait, proc.exited.clone()).await.unwrap_or(None)
        }
    };
    let (stdout, stderr) = (stdout.lock().clone(), stderr.lock().clone());
    ToolRun {
        code,
        stdout,
        stderr,
        aborted: signal.is_cancelled(),
    }
}

/// The result for a command that failed; `what` says which step it was.
fn failure(what: &str, run: &ToolRun) -> ShaderResult {
    match error_text(&run.stderr).or_else(|| error_text(&run.stdout)) {
        Some(found) if found.from_error && UNSUPPORTED_TEXT.is_match(&found.text) => {
            ShaderResult::unsupported(found.text)
        }
        found => {
            let text = found.map_or_else(
                || t_main("mainUpgrades.compile.noDetails", None),
                |found| found.text,
            );
            ShaderResult::failed(t_main(
                "mainUpgrades.compile.failure",
                Some(&translate_vars! { "what" => what, "text" => text }),
            ))
        }
    }
}

static ADDED_LINE: LazyLock<Regex> =
    LazyLock::new(|| js_regex(r"(?i)^\s*(?:added|already listed):\s+(\S+)"));
static NOTHING_TO_COMPILE: LazyLock<Regex> = LazyLock::new(|| js_regex("(?i)nothing to compile"));

/// What the lines of a running `compile <id>` said so far.
#[derive(Default)]
struct CompileState {
    progress: f64,
    last: Option<CompileLine>,
    nothing: bool,
}

/// Precompiles one game's shaders with SCSKiller's command line: `scan`, the recorder switched off, the game's id
/// (steam:<appid>; else the scanned game with the same name and install folder, store games included; else, only when
/// no scanned game matches, `add <exe> <folder>` when the exe is known), `status <id>`, then `compile <id>` with its
/// output turned into progress. Games SCSKiller cannot do come back with `unsupported: true` (decided only from its
/// `error:` lines, Failed notes and statuses, never from a plain log line). Aborting `signal` kills the process tree
/// (the driver may lose the compile in flight) and comes back as Cancelled within a few seconds even when the tree
/// lingers. The recorder switch is written through `deps.settings_io` (default: the real file system). Never fails.
pub async fn compile_shaders(
    exe: impl AsRef<Path>,
    target: &ShaderTarget,
    on_progress: OnShaderProgress,
    signal: &CancellationToken,
    deps: CompileShadersDeps,
) -> ShaderResult {
    let exe = exe.as_ref();
    on_progress(ShaderProgress {
        progress: None,
        message: t_main("mainUpgrades.compile.lookingForGame", None),
    });
    let scan = run_tool(exe, &["scan"], None, signal, &deps).await;
    if scan.aborted {
        return ShaderResult::cancelled();
    }
    if scan.code != Some(0) {
        return failure(&t_main("mainUpgrades.compile.couldNotLook", None), &scan);
    }
    if parse_gpu_profile(&scan.stdout)
        .is_some_and(|profile| profile.to_lowercase() == "unsupported")
    {
        return ShaderResult::unsupported(t_main("mainUpgrades.compile.gpuUnsupported", None));
    }
    // The scan creates SCSKiller's settings on a first run; the recorder is switched off before anything compiles.
    if let Err(err) =
        disable_recorder(Some(&scs_killer_data_dir(exe)), deps.settings_io.as_deref()).await
    {
        return ShaderResult::failed(t_main(
            "mainUpgrades.compile.settingsNotSaved",
            Some(&translate_vars! { "error" => err.to_string() }),
        ));
    }

    let mut id: Option<String> = None;
    let app_id = target
        .steam_app_id
        .as_deref()
        .map(js_trim)
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
    if let Some(app_id) = app_id {
        id = Some(format!("steam:{app_id}"));
    } else {
        // A game a store lists (Epic, GOG, Xbox, ...) keeps its store id; `add` is only for games no store lists.
        let want = simple_name(&target.title);
        for row in parse_game_rows(&scan.stdout) {
            if simple_name(&row.name) != want {
                continue;
            }
            let status = run_tool(exe, &["status", &row.id], None, signal, &deps).await;
            if status.aborted {
                return ShaderResult::cancelled();
            }
            let install = parse_game_status(&status.stdout).install;
            if install.is_some_and(|install| {
                !install.is_empty() && same_path(Path::new(&install), &target.install_dir)
            }) {
                id = Some(row.id);
                break;
            }
        }
        let exe_path = target
            .exe_path
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty());
        if let (None, Some(exe_path)) = (&id, exe_path) {
            let args = [
                "add",
                &exe_path.to_string_lossy(),
                &target.install_dir.to_string_lossy(),
            ];
            let added = run_tool(exe, &args, None, signal, &deps).await;
            if added.aborted {
                return ShaderResult::cancelled();
            }
            if added.code != Some(0) {
                return failure(&t_main("mainUpgrades.compile.couldNotAdd", None), &added);
            }
            id = added
                .stdout
                .iter()
                .rev()
                .find_map(|line| ADDED_LINE.captures(line))
                .map(|m| m[1].to_string());
        }
    }
    let Some(id) = id else {
        return ShaderResult::unsupported(t_main("mainUpgrades.compile.notListed", None));
    };

    let status = run_tool(exe, &["status", &id], None, signal, &deps).await;
    if status.aborted {
        return ShaderResult::cancelled();
    }
    if status.code != Some(0) {
        return failure(&t_main("mainUpgrades.compile.couldNotRead", None), &status);
    }
    let GameStatus {
        status: state,
        reason,
        ..
    } = parse_game_status(&status.stdout);
    match state.as_deref() {
        Some("Warmed") => {
            return ShaderResult::success(t_main("mainUpgrades.compile.alreadyDone", None));
        }
        Some("Unsupported" | "NeedsRecording") => {
            return ShaderResult::unsupported(
                reason.unwrap_or_else(|| t_main("mainUpgrades.compile.cannotPrecompile", None)),
            );
        }
        Some("NeedsSteamStart" | "NeedsOfflineSession") => {
            return ShaderResult::failed(
                reason.unwrap_or_else(|| t_main("mainUpgrades.compile.startGameFirst", None)),
            );
        }
        _ => {}
    }

    let seen: Arc<Mutex<CompileState>> = Arc::default();
    on_progress(ShaderProgress {
        progress: Some(0.0),
        message: t_main("mainUpgrades.compile.starting", None),
    });
    let on_stdout: Arc<dyn Fn(&str) + Send + Sync> = {
        let (seen, on_progress) = (seen.clone(), on_progress.clone());
        Arc::new(move |text: &str| {
            if NOTHING_TO_COMPILE.is_match(text) {
                seen.lock().nothing = true;
            }
            let Some(line) = parse_compile_line(text) else {
                return;
            };
            let at = compile_progress(&line);
            let message = compile_message(&line);
            let progress = {
                let mut seen = seen.lock();
                if let Some(at) = at {
                    seen.progress = seen.progress.max(at);
                }
                seen.last = Some(line);
                seen.progress
            };
            on_progress(ShaderProgress {
                progress: (at.is_some() || progress != 0.0).then_some(progress),
                message,
            });
        })
    };
    let compile = run_tool(exe, &["compile", &id], Some(on_stdout), signal, &deps).await;
    if compile.aborted {
        return ShaderResult::cancelled();
    }
    let (end, nothing) = {
        let mut seen = seen.lock();
        (seen.last.take(), seen.nothing)
    };
    if compile.code == Some(0) {
        return ShaderResult::success(match &end {
            None if nothing => t_main("mainUpgrades.compile.nothingLeft", None),
            Some(end) if end.stage == "Done" => compile_message(end),
            _ => t_main("mainUpgrades.compile.done", None),
        });
    }
    if let Some(end) = &end {
        if let ("Failed", Some(note)) = (end.stage.as_str(), &end.note) {
            return if UNSUPPORTED_TEXT.is_match(note) {
                ShaderResult::unsupported(note.clone())
            } else {
                ShaderResult::failed(compile_message(end))
            };
        }
        if end.stage == "Stopped" && !compile.stderr.iter().any(|line| ANY_ERROR.is_match(line)) {
            return ShaderResult::failed(t_main("mainUpgrades.compile.stoppedGameStarted", None));
        }
    }
    failure(&t_main("mainUpgrades.compile.failed", None), &compile)
}
