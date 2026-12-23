//! OptiScaler (github.com/optiscaler/OptiScaler) installed into a PC game so AMD / Intel graphics can use the game's
//! DLSS options (FSR / XeSS behind them). This is PlayOut's own take on the release's setup_windows.bat
//! (docs/research/upgrades/optiscaler.md): the release files are copied next to the game's exe, OptiScaler.dll under a
//! proxy name Windows loads (dxgi.dll unless another mod already uses it), and on AMD / Intel the ini gets the
//! recommended upscalers. Every file added and every game file replaced (kept as `<file>.playout-original`) is listed
//! in `<exeDir>/.playout-optiscaler.json`, so Remove puts the folder back exactly.
//!
//! Port of `src/main/upgrades/optiscaler.ts`.
//!
//! PORT-NOTE: paths are text inside this module (they are compared, stored in the manifest and put together from its
//! entries); the public functions take anything that is a path.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf, MAIN_SEPARATOR, MAIN_SEPARATOR_STR};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::js_num;
use playout_shared::upgrades::{GpuInfoVendor, OptiScalerStateInstalled};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::convert::god::locale_compare;
use crate::i18n::t_main;
use crate::util::fs::path_exists;
use crate::util::paths::{lexical_normalize, resolve};
use crate::util::real_fs::{rm, RmOptions};
use crate::util::text::js_trim;

/// The GitHub API address of OptiScaler's newest stable release.
pub const OPTISCALER_RELEASE_API: &str =
    "https://api.github.com/repos/optiscaler/OptiScaler/releases/latest";

/// Where OptiScaler's release files may be downloaded from (its own GitHub releases).
const RELEASE_DOWNLOAD_PREFIX: &str = "https://github.com/optiscaler/OptiScaler/releases/download/";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

/// The release archive's name ("Optiscaler_0.9.5-final.20261116.7z"; the suffix changes between releases).
static ASSET_PATTERN: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^Optiscaler_.*\.7z$"));

/// The manifest PlayOut writes beside the proxy file.
pub const OPTISCALER_MANIFEST: &str = ".playout-optiscaler.json";

/// Suffix of a game file PlayOut replaced and keeps to put back.
pub const BACKUP_SUFFIX: &str = ".playout-original";

/// File names Windows loads OptiScaler under, best first: dxgi.dll is the most compatible; the others are used when a
/// name is taken by another mod (ReShade, Special K, …). OptiScaler.asi is left out (it needs an ASI loader).
pub const PROXY_NAMES: &[&str] = &[
    "dxgi.dll",
    "winmm.dll",
    "version.dll",
    "dbghelp.dll",
    "d3d12.dll",
    "wininet.dll",
    "winhttp.dll",
];

/// Release files never copied into the game (the setup scripts and the readme).
static SKIPPED_PACKAGE_FILES: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^(setup_windows\.bat|setup_linux\.sh|!!.*\.txt|\.playout-complete)$")
});

/// Release files only AMD / Intel need (NVIDIA's own nvapi and DLSS frame generation are used there).
const NON_NVIDIA_FILES: &[&str] = &[
    "fakenvapi.dll",
    "fakenvapi.ini",
    "dlssg_to_fsr3_amd_is_better.dll",
];

/// Files OptiScaler and its helpers create while the game runs (removed with it unless they were there before).
const RUNTIME_FILES: &[&str] = &[
    "OptiScaler.log",
    "fakenvapi.log",
    "dlssg_to_fsr3.log",
    "DlssOverrides",
];

/// Signs of an OptiScaler someone installed by hand (setup_windows.bat leaves these).
const MANUAL_INSTALL_FILES: &[&str] = &[
    "OptiScaler.ini",
    "OptiScaler.asi",
    "Remove OptiScaler.bat",
    "Remove_OptiScaler.bat",
];

/// Names an older OptiScaler was installed under by hand (checked for OptiScaler's own dll).
const OLD_OPTISCALER_NAMES: &[&str] = &["nvngx.dll", "nvapi64.dll"];

/// Settings files OptiScaler and fakenvapi rewrite themselves, so they are always PlayOut's to remove.
const SETTINGS_FILES: &[&str] = &["optiscaler.ini", "fakenvapi.ini"];

/// Folder inside the game's exe folder where an update keeps the previous install until the new one is in.
const PREVIOUS_DIR: &str = ".playout-optiscaler-previous";

/// Marker written into a fully extracted cached release.
const COMPLETE_MARKER: &str = ".playout-complete";

/// Who must have signed a vendor dll in the release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseDllSigner {
    /// The Authenticode subject.
    pub signer: &'static str,
    /// The company name in the file, when the signer alone does not tell the vendor.
    pub company_name: Option<&'static str>,
}

static FIDELITYFX_DLL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^amd_fidelityfx_.*\.dll$"));
static LIBXESS_DLL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^libxess.*\.dll$"));

/// Who must have signed the vendor dlls in the release (Authenticode subject, and company name when needed).
pub fn release_dll_signer(name: &str) -> Option<ReleaseDllSigner> {
    if FIDELITYFX_DLL.is_match(name) {
        return Some(ReleaseDllSigner {
            signer: "Advanced Micro Devices, Inc.",
            company_name: None,
        });
    }
    if name.eq_ignore_ascii_case("libxell.dll") {
        return Some(ReleaseDllSigner {
            signer: "Microsoft Windows Hardware Compatibility Publisher",
            company_name: Some("Intel Corporation"),
        });
    }
    if LIBXESS_DLL.is_match(name) {
        return Some(ReleaseDllSigner {
            signer: "Intel Corporation",
            company_name: None,
        });
    }
    None
}

/// Cache work (download, extract, clean up) runs one at a time across every game (tokio's lock is first come, first
/// served, as the TypeScript's promise chain was).
static CACHE_QUEUE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Cached release folders an install is copying from right now (their path keys), with how many installs use each.
static PACKAGES_IN_USE: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Marks a cached release as copied from, for as long as this lives.
struct PackageInUse(String);

impl PackageInUse {
    fn new(package_dir: &str) -> Self {
        let key = path_key(package_dir);
        *PACKAGES_IN_USE.lock().entry(key.clone()).or_insert(0) += 1;
        PackageInUse(key)
    }
}

impl Drop for PackageInUse {
    fn drop(&mut self) {
        let mut in_use = PACKAGES_IN_USE.lock();
        if let Some(count) = in_use.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                in_use.remove(&self.0);
            }
        }
    }
}

// --- Paths ---

fn path_text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// A path's key for comparing (Windows paths are not case sensitive).
fn path_key(path: impl AsRef<Path>) -> String {
    let full = path_text(resolve(path));
    if cfg!(windows) {
        full.to_lowercase()
    } else {
        full
    }
}

/// Whether `child` is `parent` or inside it.
pub fn is_inside_dir(parent: impl AsRef<Path>, child: impl AsRef<Path>) -> bool {
    Path::new(&path_key(child)).starts_with(path_key(parent))
}

/// `path.join(dir, name)` for a relative `name` without `..` (a listed file name, or a manifest path that passed
/// is_safe_relative).
///
/// Put together as text: `Path::join` starts over at a part like `C:`, which would leave `dir`.
fn join(dir: &str, name: &str) -> String {
    let mut out = path_text(lexical_normalize(dir));
    for part in name.split(std::path::is_separator) {
        if part.is_empty() || part == "." {
            continue;
        }
        if !out.ends_with(MAIN_SEPARATOR) {
            out.push(MAIN_SEPARATOR);
        }
        out.push_str(part);
    }
    out
}

/// `path.dirname`.
fn dirname(path: &str) -> String {
    Path::new(path)
        .parent()
        .map_or_else(|| path.to_string(), path_text)
}

/// `path.basename`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `path.relative(parent, child)` for a `child` that is `parent` or inside it ("" for the same folder).
fn relative(parent: &str, child: &str) -> String {
    let depth = resolve(parent).components().count();
    resolve(child)
        .components()
        .skip(depth)
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(MAIN_SEPARATOR_STR)
}

/// [`relative`] with forward slashes.
fn relative_slashes(parent: &str, child: &str) -> String {
    relative(parent, child).replace(MAIN_SEPARATOR, "/")
}

const MAX_DEPTH: usize = 8;
const MAX_ENTRIES: usize = 50_000;
/// Folders that hold installers and redistributables, never the game.
static SKIP_DIRS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^(_commonredist|__installer|redist|redistributables?|directx|vcredist|dotnet|support|\$recycle\.bin)$",
    )
});
/// Exes that are not the game itself.
static NOT_GAME_EXE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)(launch|crash|report|unins|setup|install|redist|prereq|updater|patcher|helper|easyanticheat|battleye|^eac|be_service|cefprocess|webhelper|dxsetup|vc_?redist|dotnet|benchmark|config|settings)",
    )
});
/// Unreal's real game exe ("Sandfall-Win64-Shipping.exe").
static UNREAL_SHIPPING: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)-(Win64|WinGDK)-Shipping\.exe$"));

// --- File operations ---

/// One entry of [`OptiScalerIo::readdir`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OptiScalerDirEntry {
    pub name: String,
    pub is_directory: bool,
    pub is_link: bool,
}

/// What [`OptiScalerIo::stat`] answers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OptiScalerStat {
    pub size: u64,
    pub is_directory: bool,
}

/// The file operations the install, scan and removal use (tests may fake them).
///
/// Every method does the real thing by default ([`NodeOptiScalerIo`] is just that), so a fake writes only the ones it
/// changes: the TypeScript's `{ ...nodeOptiScalerIo, copyFile: ... }`.
#[async_trait]
pub trait OptiScalerIo: Send + Sync {
    /// Entries of a folder; links (symbolic links, junctions) are reported so they can be skipped.
    async fn readdir(&self, dir: &str) -> io::Result<Vec<OptiScalerDirEntry>> {
        Ok(read_dirents(Path::new(dir))
            .await?
            .into_iter()
            .map(|(name, kind)| OptiScalerDirEntry {
                name,
                is_directory: kind.is_dir(),
                is_link: kind.is_symlink(),
            })
            .collect())
    }

    /// Size and kind of a path (a link is not followed), None when it does not exist.
    async fn stat(&self, path: &str) -> Option<OptiScalerStat> {
        let s = tokio::fs::symlink_metadata(path).await.ok()?;
        Some(OptiScalerStat {
            size: s.len(),
            is_directory: s.is_dir(),
        })
    }

    async fn read_file(&self, path: &str) -> io::Result<Vec<u8>> {
        tokio::fs::read(path).await
    }

    async fn write_file(&self, path: &str, data: &[u8]) -> io::Result<()> {
        tokio::fs::write(path, data).await
    }

    /// Copies a file; fails when the destination exists.
    async fn copy_file(&self, from: &str, to: &str) -> io::Result<()> {
        let (from, to) = (PathBuf::from(from), PathBuf::from(to));
        blocking(move || copy_new(&from, &to)).await
    }

    async fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        tokio::fs::rename(from, to).await
    }

    /// Deletes a file; a missing file is not an error.
    async fn unlink(&self, path: &str) -> io::Result<()> {
        rm(path, RM_FILE).await
    }

    /// Deletes a file or folder with everything in it; missing is not an error.
    async fn remove_tree(&self, path: &str) -> io::Result<()> {
        rm(path, RM_TREE).await
    }

    async fn mkdir(&self, path: &str) -> io::Result<()> {
        tokio::fs::create_dir_all(path).await
    }

    /// Deletes a folder only when it is empty; never fails.
    async fn rmdir_if_empty(&self, path: &str) {
        let _ = tokio::fs::remove_dir(path).await;
    }

    /// The SHA-256 of a file's content (lower-case hex).
    async fn sha256(&self, path: &str) -> io::Result<String> {
        let path = PathBuf::from(path);
        blocking(move || {
            let mut hash = Sha256::new();
            each_chunk(&mut std::fs::File::open(&path)?, |chunk| {
                hash.update(chunk);
                Ok(())
            })?;
            Ok(hex::encode(hash.finalize()))
        })
        .await
    }
}

/// The real file operations (TS `nodeOptiScalerIo`).
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeOptiScalerIo;

impl OptiScalerIo for NodeOptiScalerIo {}

/// The real file operations (TS `nodeOptiScalerIo`).
pub static NODE_OPTI_SCALER_IO: NodeOptiScalerIo = NodeOptiScalerIo;

fn io_or_real(io: Option<&dyn OptiScalerIo>) -> &dyn OptiScalerIo {
    io.unwrap_or(&NODE_OPTI_SCALER_IO)
}

const RM_FILE: RmOptions = RmOptions {
    recursive: false,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

const RM_TREE: RmOptions = RmOptions {
    recursive: true,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    crate::main_process::spawn_blocking(work)
        .await
        .unwrap_or_else(|join| Err(io::Error::other(join.to_string())))
}

fn each_chunk(
    from: &mut impl io::Read,
    mut each: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut chunk = vec![0u8; 1024 * 1024];
    loop {
        match from.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => each(&chunk[..n])?,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

/// `fs.copyFile(from, to, COPYFILE_EXCL)`: the content, the modification time and the permissions (on Windows the
/// read-only flag). The new file is written through the handle that created it, so nothing can take its place between
/// the check and the copy; a copy that fails part way is deleted.
fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let meta = source.metadata()?;
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let copied = each_chunk(&mut source, |chunk| {
        io::Write::write_all(&mut target, chunk)
    })
    .and_then(|()| match meta.modified() {
        Ok(modified) => target.set_modified(modified),
        Err(_) => Ok(()),
    });
    drop(target);
    let copied = copied.and_then(|()| std::fs::set_permissions(to, meta.permissions()));
    if copied.is_err() {
        let _ = std::fs::remove_file(to);
    }
    copied
}

/// `fs.readdir(dir, { withFileTypes: true })`: names and kinds (a link is a link, never what it points to).
async fn read_dirents(dir: &Path) -> io::Result<Vec<(String, std::fs::FileType)>> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    let mut out = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let kind = entry.file_type().await?;
        out.push((entry.file_name().to_string_lossy().into_owned(), kind));
    }
    Ok(out)
}

// --- Releases ---

/// A downloadable OptiScaler release.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OptiScalerRelease {
    /// "0.9.5"
    pub version: String,
    pub url: String,
    pub size: u64,
    /// From GitHub's asset digest, when it gives one.
    pub sha256: Option<String>,
    pub file_name: String,
}

/// The `tool` of a manifest: only OptiScaler's.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum OptiScalerManifestTool {
    #[default]
    OptiScaler,
}

/// Size and SHA-256 of a file PlayOut wrote.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OptiScalerWrittenFile {
    #[serde(serialize_with = "js_num::serialize")]
    pub size: f64,
    pub sha256: String,
}

/// What PlayOut wrote into a game folder (the manifest), paths relative to that folder with forward slashes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OptiScalerManifest {
    pub tool: OptiScalerManifestTool,
    pub version: String,
    /// The file name OptiScaler.dll was copied as ("dxgi.dll").
    pub as_name: String,
    pub gpu_vendor: GpuInfoVendor,
    /// Files that did not exist before (deleted on removal).
    pub added: Vec<String>,
    /// Game files replaced; each original is kept as `<file>.playout-original` and put back on removal.
    pub replaced: Vec<String>,
    /// Game files left alone because a `.playout-original` of them already existed (another upgrade's backup).
    pub kept: Vec<String>,
    /// Folders created (deleted on removal when empty).
    pub dirs: Vec<String>,
    /// Files OptiScaler may create while running that were not there before (deleted on removal).
    pub runtime: Vec<String>,
    /// Size and SHA-256 of every file PlayOut wrote, by path. On removal a file that no longer matches (a game update
    /// or a file check put the game's own copy there) is left alone. Missing in manifests from before this was
    /// recorded.
    pub files: IndexMap<String, OptiScalerWrittenFile>,
}

/// Fetches a JSON document: `(url) => Promise<unknown>`.
pub type FetchJsonFn = Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<Value>> + Send + Sync>;

/// What latest_opti_scaler needs from outside.
#[derive(Clone)]
pub struct LatestOptiScalerDeps {
    pub fetch_json: FetchJsonFn,
}

static NIGHTLY: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)nightly"));
static VERSION: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9A-Za-z_.-]+$"));
static NOT_VERSION_CHAR: LazyLock<Regex> = LazyLock::new(|| re(r"[^0-9A-Za-z_.-]"));
static SHA256_DIGEST: LazyLock<Regex> = LazyLock::new(|| re(r"^sha256:([0-9a-f]{64})$"));
static SHA256_HEX: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9a-f]{64}$"));

/// The newest stable OptiScaler release and its .7z archive, from its GitHub releases. None when the answer has no
/// usable archive (or is a nightly / prerelease). Network errors are returned.
pub async fn latest_opti_scaler(
    deps: &LatestOptiScalerDeps,
) -> anyhow::Result<Option<OptiScalerRelease>> {
    let release = (deps.fetch_json)(OPTISCALER_RELEASE_API).await?;
    Ok(read_release(&release))
}

fn read_release(release: &Value) -> Option<OptiScalerRelease> {
    let release = release.as_object()?;
    let set = |key: &str| release.get(key) == Some(&Value::Bool(true));
    if set("draft") || set("prerelease") {
        return None;
    }
    let tag = js_trim(release.get("tag_name").and_then(Value::as_str)?);
    if tag.is_empty() || NIGHTLY.is_match(tag) {
        return None;
    }
    let version = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    if !VERSION.is_match(version) {
        return None;
    }
    let (asset, name, url) = release.get("assets")?.as_array()?.iter().find_map(|a| {
        let name = a.get("name")?.as_str()?;
        let url = a.get("browser_download_url")?.as_str()?;
        (ASSET_PATTERN.is_match(name) && url.starts_with(RELEASE_DOWNLOAD_PREFIX))
            .then_some((a, name, url))
    })?;
    let digest = asset
        .get("digest")
        .and_then(Value::as_str)
        .map(|d| js_trim(d).to_lowercase())
        .unwrap_or_default();
    Some(OptiScalerRelease {
        version: version.to_string(),
        url: url.to_string(),
        size: asset
            .get("size")
            .and_then(Value::as_f64)
            .filter(|size| *size > 0.0)
            .map_or(0, |size| size as u64),
        sha256: SHA256_DIGEST.captures(&digest).map(|m| m[1].to_string()),
        file_name: name.to_string(),
    })
}

/// The folder a cached release is extracted to.
fn cached_release_dir(cache_dir: &Path, version: &str) -> PathBuf {
    cache_dir.join(format!(
        "OptiScaler-{}",
        NOT_VERSION_CHAR.replace_all(version, "_")
    ))
}

/// The file [`EnsureOptiScalerDeps::download`] is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptiScalerDownload {
    pub url: String,
    pub file_name: String,
    /// 0 when not known.
    pub size: u64,
    pub sha256: Option<String>,
}

/// `(file, dir)`: downloads a file into `dir`; returns the saved path.
pub type OptiScalerDownloadFn = Arc<
    dyn Fn(OptiScalerDownload, &Path) -> BoxFuture<'static, anyhow::Result<PathBuf>> + Send + Sync,
>;
/// `(archive, dest_dir)`.
pub type Extract7zFn =
    Arc<dyn Fn(&Path, &Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// `(path, expected_signer, company_name)`.
pub type VerifySignerFn = Arc<
    dyn Fn(&Path, &str, Option<&str>) -> BoxFuture<'static, anyhow::Result<bool>> + Send + Sync,
>;

/// What ensure_opti_scaler needs from outside.
#[derive(Clone)]
pub struct EnsureOptiScalerDeps {
    /// Downloads a file into `dir`, checking its size and sha256 (when given); returns the saved path.
    pub download: OptiScalerDownloadFn,
    pub extract7z: Extract7zFn,
    /// True when the file's Authenticode signature is valid and signed by `expected_signer` (and `company_name`), the
    /// same check the vendor dll swap uses. When left out, the AMD / Intel dlls in the release are not
    /// signer-checked.
    pub verify_signer: Option<VerifySignerFn>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnsureOptiScalerOptions {
    /// Take a release GitHub gives no sha256 for (after the user agreed to a warning).
    pub allow_unverified: bool,
}

/// The release's files, downloaded (checked against its size and sha256 by `deps.download`) and extracted into
/// `<cache_dir>/OptiScaler-<version>`, reused when already there. A release GitHub gives no sha256 for is refused
/// unless `options.allow_unverified` is set (after the user agreed to a warning). The AMD and Intel dlls in it must
/// pass `deps.verify_signer` before the release is kept. Older cached versions are deleted, except one an install is
/// copying from. Calls run one at a time. Returns the folder holding OptiScaler.dll.
pub async fn ensure_opti_scaler(
    release: &OptiScalerRelease,
    cache_dir: impl AsRef<Path>,
    deps: &EnsureOptiScalerDeps,
    options: Option<EnsureOptiScalerOptions>,
) -> anyhow::Result<PathBuf> {
    let _turn = CACHE_QUEUE.lock().await;
    ensure_now(
        release,
        cache_dir.as_ref(),
        deps,
        options.unwrap_or_default(),
    )
    .await
}

async fn ensure_now(
    release: &OptiScalerRelease,
    cache_dir: &Path,
    deps: &EnsureOptiScalerDeps,
    options: EnsureOptiScalerOptions,
) -> anyhow::Result<PathBuf> {
    if !release.url.starts_with(RELEASE_DOWNLOAD_PREFIX) {
        anyhow::bail!(t_main("mainUpgrades.opti.onlyGithub", None));
    }
    let dir = cached_release_dir(cache_dir, &release.version);
    if path_exists(dir.join(COMPLETE_MARKER)).await && path_exists(dir.join("OptiScaler.dll")).await
    {
        return Ok(dir);
    }
    let sha256 = release.sha256.clone().filter(|sha| !sha.is_empty());
    if sha256.is_none() && !options.allow_unverified {
        anyhow::bail!(t_main("mainUpgrades.opti.noChecksum", None));
    }
    tokio::fs::create_dir_all(cache_dir).await?;
    let staging = PathBuf::from(format!("{}.part", path_text(&dir)));
    rm(&staging, RM_TREE).await?;
    let archive = (deps.download)(
        OptiScalerDownload {
            url: release.url.clone(),
            file_name: release.file_name.clone(),
            size: release.size,
            sha256,
        },
        cache_dir,
    )
    .await?;
    let unpacked = unpack_release(release, &archive, &staging, &dir, deps).await;
    // Whatever happened, neither the staging folder nor the archive stays.
    rm(&staging, RM_TREE).await?;
    rm(&archive, RM_FILE).await?;
    unpacked?;
    // Older cached releases are no longer needed (games keep their own copies), unless an install is copying from
    // one. Cache work runs one at a time, so a leftover ".part" folder is from a run that was cut short.
    for (name, kind) in read_dirents(cache_dir).await? {
        let path = cache_dir.join(&name);
        let key = path_key(&path);
        if kind.is_dir()
            && name.to_lowercase().starts_with("optiscaler-")
            && key != path_key(&dir)
            && !PACKAGES_IN_USE.lock().contains_key(&key)
        {
            rm(&path, RM_TREE).await?;
        }
    }
    Ok(dir)
}

/// Extracts the archive into `staging`, checks the release and moves it to `dir`.
async fn unpack_release(
    release: &OptiScalerRelease,
    archive: &Path,
    staging: &Path,
    dir: &Path,
    deps: &EnsureOptiScalerDeps,
) -> anyhow::Result<()> {
    (deps.extract7z)(archive, staging).await?;
    let mut root = staging.to_path_buf();
    if !path_exists(root.join("OptiScaler.dll")).await {
        // A release wrapped in one folder: use it.
        if let [(only, kind)] = read_dirents(staging).await?.as_slice() {
            if kind.is_dir() && path_exists(staging.join(only).join("OptiScaler.dll")).await {
                root = staging.join(only);
            }
        }
    }
    if path_exists(root.join("OptiScaler.sln")).await {
        anyhow::bail!(t_main("mainUpgrades.opti.sourceCode", None));
    }
    if !path_exists(root.join("OptiScaler.dll")).await {
        anyhow::bail!(t_main("mainUpgrades.opti.noDll", None));
    }
    if !path_exists(root.join("OptiScaler.ini")).await {
        anyhow::bail!(t_main("mainUpgrades.opti.noIni", None));
    }
    if let Some(verify_signer) = &deps.verify_signer {
        for (name, kind) in read_dirents(&root).await? {
            let Some(pin) = release_dll_signer(&name).filter(|_| kind.is_file()) else {
                continue;
            };
            if !verify_signer(&root.join(&name), pin.signer, pin.company_name).await? {
                anyhow::bail!(t_main(
                    "mainUpgrades.opti.notSigned",
                    Some(&translate_vars! { "file" => name.as_str(), "signer" => pin.signer })
                ));
            }
        }
    }
    tokio::fs::write(root.join(COMPLETE_MARKER), &release.version).await?;
    rm(dir, RM_TREE).await?;
    tokio::fs::rename(&root, dir).await?;
    Ok(())
}

// --- Finding the game's program ---

/// Whether a path is inside a Microsoft Store WindowsApps folder (Windows does not let programs change those).
pub fn is_protected_path(path: impl AsRef<Path>) -> bool {
    path_text(path)
        .split(['\\', '/'])
        .any(|part| part.eq_ignore_ascii_case("WindowsApps"))
}

/// A file [`walk`] came across.
struct WalkedFile {
    path: String,
    name: String,
    /// 0: in the folder the walk started from.
    depth: usize,
}

/// Every file under `root`, breadth first (shallowest first), never following links, skipping WindowsApps, capped at
/// depth `max_depth` and a number of entries. `enter_dir` can skip a folder.
///
/// PORT-NOTE: the TypeScript called a visitor for each file; the files are collected here (the cap keeps the list
/// small) and the callers go through them in the same order.
async fn walk(
    root: &str,
    io: &dyn OptiScalerIo,
    enter_dir: impl Fn(&str) -> bool + Send,
    max_depth: usize,
) -> Vec<WalkedFile> {
    let mut files = Vec::new();
    let mut queue = vec![root.to_string()];
    let mut seen = 0usize;
    for depth in 0..=max_depth {
        if queue.is_empty() {
            break;
        }
        let mut next = Vec::new();
        for dir in &queue {
            let Ok(mut entries) = io.readdir(dir).await else {
                continue;
            };
            entries.sort_by(|a, b| locale_compare(&a.name, &b.name));
            for e in entries {
                seen += 1;
                if seen > MAX_ENTRIES {
                    return files;
                }
                if e.is_link {
                    continue;
                }
                let path = join(dir, &e.name);
                if !e.is_directory {
                    files.push(WalkedFile {
                        path,
                        name: e.name,
                        depth,
                    });
                } else if !e.name.eq_ignore_ascii_case("WindowsApps") && enter_dir(&e.name) {
                    next.push(path);
                }
            }
        }
        queue = next;
    }
    files
}

static WIN64_SHIPPING: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)-Win64-Shipping\.exe$"));
static IN_BINARIES: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)[\\/]Binaries[\\/](Win64|WinGDK)$"));

/// Unreal's real game exe (`*-Win64-Shipping.exe`, or WinGDK, the Store build) in a game's folder, never one under the
/// Engine folder: Win64 before WinGDK, then the one in a Binaries folder, then the shallowest. None when there is none
/// or the game is in a protected folder (WindowsApps).
///
/// `io` (only its `readdir` is used): default the real files.
pub async fn pick_shipping_exe(
    install_dir: impl AsRef<Path>,
    io: Option<&dyn OptiScalerIo>,
) -> Option<String> {
    let install_dir = path_text(install_dir);
    if is_protected_path(&install_dir) {
        return None;
    }
    let score = |p: &str| {
        (if WIN64_SHIPPING.is_match(p) { 0 } else { 2 })
            + (if IN_BINARIES.is_match(&dirname(p)) {
                0
            } else {
                1
            })
    };
    walk(
        &install_dir,
        io_or_real(io),
        |name| !SKIP_DIRS.is_match(name) && !name.eq_ignore_ascii_case("Engine"),
        MAX_DEPTH,
    )
    .await
    .into_iter()
    .filter(|f| UNREAL_SHIPPING.is_match(&f.name))
    // The first of equally good ones, as a stable sort gives it.
    .min_by_key(|f| (score(&f.path), f.depth))
    .map(|f| f.path)
}

/// Whether an exe's file name is a launcher, crash reporter, installer or other program that is not the game.
pub fn is_not_game_exe(name: &str) -> bool {
    NOT_GAME_EXE.is_match(name)
}

/// The folder OptiScaler goes into: the folder of Unreal's `*-Win64-Shipping.exe` (or WinGDK, the Store build) under
/// Binaries, never one under the Engine folder; else the folder of the game's known exe (`exe_path`) when it is not a
/// launcher; else the folder of the largest exe near the top of the install folder that is not a launcher, crash
/// reporter or installer. None when there is none or the game is in a protected folder (WindowsApps).
pub async fn pick_exe_dir(
    install_dir: impl AsRef<Path>,
    exe_path: Option<&str>,
    io: Option<&dyn OptiScalerIo>,
) -> Option<String> {
    let install_dir = path_text(install_dir);
    if is_protected_path(&install_dir) {
        return None;
    }
    let io = io_or_real(io);
    if let Some(shipping) = pick_shipping_exe(&install_dir, Some(io)).await {
        return Some(dirname(&shipping));
    }
    // The known exe only counts inside the game's folder (not a shared launcher or runtime folder elsewhere).
    if let Some(exe_path) = exe_path.filter(|p| {
        !p.is_empty()
            && is_inside_dir(&install_dir, p)
            && !is_protected_path(p)
            && !is_not_game_exe(&basename(p))
    }) {
        if is_present_file(exe_path, io).await {
            return Some(dirname(exe_path));
        }
    }
    let mut best: Option<(WalkedFile, u64)> = None;
    for file in walk(&install_dir, io, |name| !SKIP_DIRS.is_match(name), 3).await {
        if !file.name.to_lowercase().ends_with(".exe") || is_not_game_exe(&file.name) {
            continue;
        }
        let size = io.stat(&file.path).await.map_or(0, |s| s.size);
        if best.as_ref().map_or(true, |(b, b_size)| {
            size > *b_size || (size == *b_size && file.depth < b.depth)
        }) {
            best = Some((file, size));
        }
    }
    best.map(|(file, _)| dirname(&file.path))
}

/// Whether a path is there and not a folder (`stat(path)?.isDirectory === false`).
async fn is_present_file(path: &str, io: &dyn OptiScalerIo) -> bool {
    io.stat(path).await.is_some_and(|s| !s.is_directory)
}

/// "OriginalFilename" and its closing zero as UTF-16, as a version information block holds it.
static ORIGINAL_FILENAME_KEY: LazyLock<Vec<u8>> = LazyLock::new(|| {
    "OriginalFilename\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect()
});
/// Finds that key (a dll can be 100 MB; the regex engine's literal search is a fast one).
static ORIGINAL_FILENAME_SEARCH: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    let pattern: String = ORIGINAL_FILENAME_KEY
        .iter()
        .map(|b| format!(r"\x{b:02X}"))
        .collect();
    regex::bytes::Regex::new(&pattern).expect("static regex")
});

/// The OriginalFilename a Windows program file's version information gives ("OptiScaler.dll"), None when it has
/// none. This is how OptiScaler's own renamed dll is told from another mod's dxgi.dll.
pub fn read_original_filename(buf: &[u8]) -> Option<String> {
    let at = ORIGINAL_FILENAME_SEARCH.find(buf)?.start();
    // A version String block: wLength, wValueLength (in characters), wType, then the key.
    if at < 6 {
        return None;
    }
    let u16_at = |i: usize| u16::from_le_bytes([buf[i], buf[i + 1]]);
    let value_chars = usize::from(u16_at(at - 4));
    if value_chars == 0 {
        return None;
    }
    let mut p = at + ORIGINAL_FILENAME_KEY.len();
    if (p - (at - 6)) % 4 != 0 {
        p += 2; // padding to a 32-bit boundary
    }
    let mut end = p;
    let limit = (buf.len() - 1).min(p + value_chars * 2);
    while end < limit && u16_at(end) != 0 {
        end += 2;
    }
    if end <= p {
        return None;
    }
    let units: Vec<u16> = (p..end).step_by(2).map(u16_at).collect();
    Some(String::from_utf16_lossy(&units))
}

/// Whether a dll is OptiScaler under another name.
async fn is_opti_scaler_dll(path: &str, io: &dyn OptiScalerIo) -> bool {
    match io.stat(path).await {
        Some(s) if !s.is_directory && s.size <= 128 * 1024 * 1024 => {}
        _ => return false,
    }
    io.read_file(path)
        .await
        .ok()
        .and_then(|buf| read_original_filename(&buf))
        .is_some_and(|name| name.to_lowercase() == "optiscaler.dll")
}

// --- The ini ---

// `[\s\x{FEFF}]` is JavaScript's `\s`.
static INI_HEADER: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[\s\x{FEFF}]*\[([^\]]+)\][\s\x{FEFF}]*$"));
static INI_ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^([\s\x{FEFF}]*)([^;#=\s\x{FEFF}][^=]*?)([\s\x{FEFF}]*)=([^\n\r\x{2028}\x{2029}]*)$")
});

/// `text.split(/\r?\n/)`.
fn ini_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    let last = lines.len() - 1;
    for line in &mut lines[..last] {
        *line = line.strip_suffix('\r').unwrap_or(line);
    }
    lines
}

fn ini_eol(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// The section a line opens, trimmed and in lower case.
fn ini_section(line: &str) -> Option<String> {
    INI_HEADER
        .captures(line)
        .map(|m| js_trim(&m[1]).to_lowercase())
}

/// `text` (an ini file) with `key` in `[section]` set to `value`, edited in place (comments, order and line endings
/// kept). A missing key is added at the end of its section, a missing section at the end of the file.
pub fn set_ini_value(text: &str, section: &str, key: &str, value: &str) -> String {
    let eol = ini_eol(text);
    let mut lines: Vec<String> = ini_lines(text).into_iter().map(str::to_string).collect();
    let key_line = re(&format!(
        r"(?i)^([\s\x{{FEFF}}]*){}[\s\x{{FEFF}}]*=",
        regex::escape(key)
    ));
    let wanted = section.to_lowercase();
    let mut start: Option<usize> = None;
    let mut end = lines.len();
    for (i, line) in lines.iter().enumerate() {
        let Some(name) = ini_section(line) else {
            continue;
        };
        if start.is_some() {
            end = i;
            break;
        }
        if name == wanted {
            start = Some(i);
        }
    }
    let Some(start) = start else {
        let tail = lines.pop_if(|last| last.is_empty());
        lines.push(format!("[{section}]"));
        lines.push(format!("{key}={value}"));
        lines.extend(tail);
        return lines.join(eol);
    };
    for line in &mut lines[start + 1..end] {
        let indent = key_line.captures(line).map(|m| m[1].to_string());
        if let Some(indent) = indent {
            *line = format!("{indent}{key}={value}");
            return lines.join(eol);
        }
    }
    let mut insert = end;
    while insert > start + 1 && js_trim(&lines[insert - 1]).is_empty() {
        insert -= 1;
    }
    lines.insert(insert, format!("{key}={value}"));
    lines.join(eol)
}

/// One ini setting PlayOut writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IniEdit {
    pub section: &'static str,
    pub key: &'static str,
    pub value: &'static str,
}

/// The ini settings PlayOut writes for a graphics card maker (none for NVIDIA: its defaults are right).
pub fn ini_edits_for(vendor: GpuInfoVendor) -> Vec<IniEdit> {
    let upscaler = |key, value| IniEdit {
        section: "Upscalers",
        key,
        value,
    };
    match vendor {
        // FSR 3.1 (FSR 4 on cards that have it) instead of XeSS / FSR 2.2.
        GpuInfoVendor::Amd => vec![
            upscaler("Dx12Upscaler", "fsr31"),
            upscaler("Dx11Upscaler", "fsr31_12"),
            upscaler("VulkanUpscaler", "fsr31_12"),
        ],
        GpuInfoVendor::Intel => vec![upscaler("Dx12Upscaler", "xess")],
        GpuInfoVendor::Nvidia | GpuInfoVendor::Other => vec![],
    }
}

/// A key of an ini file ([`carry_ini_values`]' `except`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IniKey<'a> {
    pub section: &'a str,
    pub key: &'a str,
}

impl From<IniEdit> for IniKey<'static> {
    fn from(edit: IniEdit) -> Self {
        IniKey {
            section: edit.section,
            key: edit.key,
        }
    }
}

/// `new_text` (a new release's ini) with the values the user had in `old_text` (the previous ini) carried over, for
/// every key the new ini still has in the same section. Comments, order, new keys and line endings of `new_text` are
/// kept; keys the new release dropped are not brought back. Keys in `except` keep the new release's value.
pub fn carry_ini_values(new_text: &str, old_text: &str, except: &[IniKey<'_>]) -> String {
    let skipped: HashSet<(String, String)> = except
        .iter()
        .map(|e| (e.section.to_lowercase(), e.key.to_lowercase()))
        .collect();
    let mut old: HashMap<(String, String), String> = HashMap::new();
    let mut section = String::new();
    for line in ini_lines(old_text) {
        if let Some(name) = ini_section(line) {
            section = name;
        } else if let Some(m) = INI_ENTRY.captures(line) {
            let id = (section.clone(), m[2].to_lowercase());
            if !skipped.contains(&id) {
                old.insert(id, m[4].to_string());
            }
        }
    }
    section.clear();
    ini_lines(new_text)
        .into_iter()
        .map(|line| {
            if let Some(name) = ini_section(line) {
                section = name;
                return line.to_string();
            }
            let Some(m) = INI_ENTRY.captures(line) else {
                return line.to_string();
            };
            match old.get(&(section.clone(), m[2].to_lowercase())) {
                Some(value) if *value != m[4] => format!("{}{}{}={value}", &m[1], &m[2], &m[3]),
                _ => line.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(ini_eol(new_text))
}

// --- The manifest ---

/// Every file under `dir`, relative with forward slashes (never following links).
async fn list_files(dir: &str, io: &dyn OptiScalerIo) -> Vec<String> {
    walk(dir, io, |_| true, MAX_DEPTH)
        .await
        .into_iter()
        .map(|f| relative_slashes(dir, &f.path))
        .collect()
}

/// A manifest path as a real path inside `exe_dir`.
fn in_dir(exe_dir: &str, rel: &str) -> String {
    join(exe_dir, rel)
}

/// Reads and checks a manifest; None when missing or not PlayOut's.
async fn read_manifest(path: &str, io: &dyn OptiScalerIo) -> Option<OptiScalerManifest> {
    let data = io.read_file(path).await.ok()?;
    parse_manifest(&serde_json::from_str(&String::from_utf8_lossy(&data)).ok()?)
}

fn parse_manifest(m: &Value) -> Option<OptiScalerManifest> {
    let text = |key: &str| m.get(key).and_then(Value::as_str);
    let list = |key: &str| -> Vec<String> {
        m.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| is_safe_relative(s))
            .map(str::to_string)
            .collect()
    };
    if text("tool") != Some("OptiScaler") {
        return None;
    }
    let (as_name, version) = (text("asName")?, text("version")?);
    let files = m
        .get("files")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(rel, f)| {
            let size = f.get("size")?.as_f64()?;
            let sha256 = f.get("sha256")?.as_str()?;
            (is_safe_relative(rel) && SHA256_HEX.is_match(sha256)).then(|| {
                (
                    rel.clone(),
                    OptiScalerWrittenFile {
                        size,
                        sha256: sha256.to_string(),
                    },
                )
            })
        })
        .collect();
    Some(OptiScalerManifest {
        tool: OptiScalerManifestTool::OptiScaler,
        version: version.to_string(),
        as_name: as_name.to_string(),
        // A maker this version does not know has no ini edits, as "other" has none.
        gpu_vendor: text("gpuVendor")
            .and_then(|v| v.parse().ok())
            .unwrap_or(GpuInfoVendor::Other),
        added: list("added"),
        replaced: list("replaced"),
        kept: list("kept"),
        dirs: list("dirs"),
        runtime: list("runtime"),
        files,
    })
}

/// `JSON.stringify(m, null, 2)`, written to `path`.
async fn write_manifest(
    path: &str,
    m: &OptiScalerManifest,
    io: &dyn OptiScalerIo,
) -> anyhow::Result<()> {
    io.write_file(path, serde_json::to_string_pretty(m)?.as_bytes())
        .await?;
    Ok(())
}

/// A manifest path that stays inside its folder.
fn is_safe_relative(rel: &str) -> bool {
    let bytes = rel.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    // An empty text, a leading or a doubled slash give an empty part.
    !drive && !rel.split(['\\', '/']).any(|p| p == ".." || p.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrittenState {
    Ours,
    Missing,
    Changed,
}

/// Whether a file PlayOut wrote is still the one it wrote: Ours, Missing, or Changed when something else (a game
/// update, a file check in the store's app) has put another file there since. The settings files OptiScaler rewrites
/// itself, and files from manifests without sizes and hashes, count as Ours.
async fn written_state(
    exe_dir: &str,
    m: &OptiScalerManifest,
    rel: &str,
    io: &dyn OptiScalerIo,
) -> io::Result<WrittenState> {
    let path = in_dir(exe_dir, rel);
    let Some(s) = io.stat(&path).await else {
        return Ok(WrittenState::Missing);
    };
    if s.is_directory {
        return Ok(WrittenState::Changed);
    }
    let Some(written) = m.files.get(rel) else {
        return Ok(WrittenState::Ours);
    };
    if SETTINGS_FILES.iter().any(|f| rel.eq_ignore_ascii_case(f)) {
        return Ok(WrittenState::Ours);
    }
    if s.size as f64 != written.size {
        return Ok(WrittenState::Changed);
    }
    Ok(if io.sha256(&path).await? == written.sha256 {
        WrittenState::Ours
    } else {
        WrittenState::Changed
    })
}

/// Puts a folder back as the manifest says it was (tolerates a half-done install). A file that changed since PlayOut
/// wrote it is left as it is (for a replaced one, the out-of-date backup is deleted); those are returned.
async fn undo(
    exe_dir: &str,
    m: &OptiScalerManifest,
    io: &dyn OptiScalerIo,
) -> io::Result<Vec<String>> {
    let mut changed = Vec::new();
    for rel in m.added.iter().rev() {
        match written_state(exe_dir, m, rel, io).await? {
            WrittenState::Ours => io.unlink(&in_dir(exe_dir, rel)).await?,
            WrittenState::Changed => changed.push(rel.clone()),
            WrittenState::Missing => {}
        }
    }
    for rel in &m.replaced {
        let original = in_dir(exe_dir, rel);
        let backup = format!("{original}{BACKUP_SUFFIX}");
        // Only when the backup is there: otherwise the file in place is still the game's own.
        if io.stat(&backup).await.is_none() {
            continue;
        }
        if written_state(exe_dir, m, rel, io).await? == WrittenState::Changed {
            // The game has a newer copy of its own there now: keep it; the backup is out of date.
            changed.push(rel.clone());
            io.unlink(&backup).await?;
        } else {
            io.unlink(&original).await?;
            io.rename(&backup, &original).await?;
        }
    }
    for rel in &m.runtime {
        io.remove_tree(&in_dir(exe_dir, rel)).await?;
    }
    let mut dirs: Vec<&String> = m.dirs.iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.split('/').count()));
    for rel in dirs {
        io.rmdir_if_empty(&in_dir(exe_dir, rel)).await;
    }
    io.unlink(&join(exe_dir, OPTISCALER_MANIFEST)).await?;
    Ok(changed)
}

// --- Updating an earlier install ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldKind {
    Added,
    Replaced,
}

/// What was done to a file of the earlier install: an added file moved into PREVIOUS_DIR, or a replaced game file put
/// back from its backup (`moved` when OptiScaler's copy of it went into PREVIOUS_DIR).
struct HeldFile {
    rel: String,
    kind: HeldKind,
    moved: bool,
}

/// An earlier PlayOut install set aside during an update, so it can be put back when the update fails.
struct PreviousInstall {
    manifest: OptiScalerManifest,
    /// The manifest file as it was.
    manifest_data: Vec<u8>,
    held: Vec<HeldFile>,
    /// The user's OptiScaler.ini, None when there was none.
    ini: Option<String>,
}

async fn move_aside(exe_dir: &str, hold: &str, rel: &str, io: &dyn OptiScalerIo) -> io::Result<()> {
    let to = in_dir(hold, rel);
    io.mkdir(&dirname(&to)).await?;
    io.rename(&in_dir(exe_dir, rel), &to).await
}

/// Takes an earlier PlayOut install out of the way without losing it: its files go into PREVIOUS_DIR and the game
/// files it replaced are put back. Files that changed since it wrote them stay (they are the game's now).
async fn set_aside(
    exe_dir: &str,
    prev: &mut PreviousInstall,
    io: &dyn OptiScalerIo,
) -> io::Result<()> {
    let PreviousInstall {
        manifest: m,
        held,
        ini,
        ..
    } = prev;
    let hold = join(exe_dir, PREVIOUS_DIR);
    io.remove_tree(&hold).await?;
    if let Some(rel) = m
        .added
        .iter()
        .find(|r| r.eq_ignore_ascii_case("optiscaler.ini"))
    {
        let path = in_dir(exe_dir, rel);
        if is_present_file(&path, io).await {
            *ini = Some(String::from_utf8_lossy(&io.read_file(&path).await?).into_owned());
        }
    }
    for rel in &m.added {
        if written_state(exe_dir, m, rel, io).await? == WrittenState::Ours {
            move_aside(exe_dir, &hold, rel, io).await?;
            held.push(HeldFile {
                rel: rel.clone(),
                kind: HeldKind::Added,
                moved: true,
            });
        }
    }
    for rel in &m.replaced {
        let original = in_dir(exe_dir, rel);
        let backup = format!("{original}{BACKUP_SUFFIX}");
        if io.stat(&backup).await.is_none() {
            continue;
        }
        let state = written_state(exe_dir, m, rel, io).await?;
        if state == WrittenState::Changed {
            io.unlink(&backup).await?;
            continue;
        }
        let moved = state == WrittenState::Ours;
        if moved {
            move_aside(exe_dir, &hold, rel, io).await?;
        }
        held.push(HeldFile {
            rel: rel.clone(),
            kind: HeldKind::Replaced,
            moved,
        });
        io.rename(&backup, &original).await?;
    }
    Ok(())
}

/// Puts back an install set_aside took out of the way.
async fn restore_previous(
    exe_dir: &str,
    prev: &PreviousInstall,
    io: &dyn OptiScalerIo,
) -> io::Result<()> {
    let hold = join(exe_dir, PREVIOUS_DIR);
    for h in prev.held.iter().rev() {
        let path = in_dir(exe_dir, &h.rel);
        let backup = format!("{path}{BACKUP_SUFFIX}");
        if h.kind == HeldKind::Replaced
            && io.stat(&path).await.is_some()
            && io.stat(&backup).await.is_none()
        {
            io.rename(&path, &backup).await?;
        }
        if h.moved {
            io.mkdir(&dirname(&path)).await?;
            io.rename(&in_dir(&hold, &h.rel), &path).await?;
        }
    }
    io.write_file(&join(exe_dir, OPTISCALER_MANIFEST), &prev.manifest_data)
        .await?;
    io.remove_tree(&hold).await
}

/// Adds `more` to a list, leaving out names it already has (not case sensitive).
fn add_more<'a>(list: &mut Vec<String>, more: impl IntoIterator<Item = &'a str>) {
    for s in more {
        if !list.iter().any(|o| o.to_lowercase() == s.to_lowercase()) {
            list.push(s.to_string());
        }
    }
}

// --- Installing ---

#[derive(Debug, Clone, PartialEq)]
pub struct InstallOptiScalerOptions {
    pub gpu_vendor: GpuInfoVendor,
    pub version: String,
    /// The game's folder; the exe folder must be inside it when given.
    pub install_dir: Option<PathBuf>,
}

/// Installs OptiScaler from an extracted release (`package_dir`) into `exe_dir`. A previous PlayOut install there is
/// updated: it is set aside first and put back when the update fails, and the user's OptiScaler.ini settings are
/// carried into the new release's ini. OptiScaler.dll is copied as dxgi.dll, or the next free name in PROXY_NAMES when
/// another mod uses it (never overwritten). Game files the release would replace are kept as
/// `<file>.playout-original`. On AMD / Intel the ini gets their upscalers (ini_edits_for; spoofing stays on its "auto",
/// which is on for them) and the fake nvapi and DLSS frame generation files are added; on NVIDIA those are left out and
/// the ini is untouched. Writes the manifest `<exe_dir>/.playout-optiscaler.json` with the size and SHA-256 of every
/// file written; a failure puts the folder back and is returned. `exe_dir` must be inside `options.install_dir` when
/// that is given; `rel_dir` is `exe_dir` relative to it ("" for the same folder, and when it is not given).
///
/// Await it to its end: dropped half-way, nothing puts the folder back (the manifest is there, so Remove can).
pub async fn install_opti_scaler(
    exe_dir: impl AsRef<Path>,
    package_dir: impl AsRef<Path>,
    options: InstallOptiScalerOptions,
    io: Option<&dyn OptiScalerIo>,
) -> anyhow::Result<OptiScalerStateInstalled> {
    let (exe_dir, package_dir) = (path_text(exe_dir), path_text(package_dir));
    if is_protected_path(&exe_dir) {
        anyhow::bail!(t_main("mainUpgrades.opti.protected", None));
    }
    if let Some(install_dir) = &options.install_dir {
        if !is_inside_dir(install_dir, &exe_dir) {
            anyhow::bail!(t_main(
                "mainUpgrades.opti.outsideGame",
                Some(&translate_vars! { "folder" => exe_dir.as_str() })
            ));
        }
    }
    // The cached release is not cleaned up while it is copied from.
    let _in_use = PackageInUse::new(&package_dir);
    let as_name = install_now(&exe_dir, &package_dir, &options, io_or_real(io)).await?;
    Ok(OptiScalerStateInstalled {
        rel_dir: options
            .install_dir
            .as_ref()
            .map(|dir| relative(&path_text(dir), &exe_dir))
            .unwrap_or_default(),
        as_name,
        version: options.version,
    })
}

/// install_opti_scaler's work; returns the name OptiScaler.dll was copied as.
async fn install_now(
    exe_dir: &str,
    package_dir: &str,
    options: &InstallOptiScalerOptions,
    io: &dyn OptiScalerIo,
) -> anyhow::Result<String> {
    if !io.stat(exe_dir).await.is_some_and(|s| s.is_directory) {
        anyhow::bail!(t_main(
            "mainUpgrades.opti.folderMissing",
            Some(&translate_vars! { "folder" => exe_dir })
        ));
    }
    if io
        .stat(&join(package_dir, "OptiScaler.sln"))
        .await
        .is_some()
    {
        anyhow::bail!(t_main("mainUpgrades.opti.sourceCode", None));
    }
    if io
        .stat(&join(package_dir, "OptiScaler.dll"))
        .await
        .is_none()
    {
        anyhow::bail!(t_main("mainUpgrades.opti.noDll", None));
    }

    // An earlier PlayOut install is updated; one made by hand is not touched.
    let manifest_path = join(exe_dir, OPTISCALER_MANIFEST);
    let mut prev: Option<PreviousInstall> = None;
    if io.stat(&manifest_path).await.is_some() {
        let Some(manifest) = read_manifest(&manifest_path, io).await else {
            anyhow::bail!(t_main(
                "mainUpgrades.opti.manifestUnreadable",
                Some(&translate_vars! { "file" => OPTISCALER_MANIFEST, "folder" => exe_dir })
            ));
        };
        prev = Some(PreviousInstall {
            manifest,
            manifest_data: io.read_file(&manifest_path).await?,
            held: Vec::new(),
            ini: None,
        });
    }

    // Filled as soon as files are about to change, so a failure knows what to undo.
    let mut placed: Option<OptiScalerManifest> = None;
    match place_files(exe_dir, package_dir, options, &mut prev, &mut placed, io).await {
        Ok(as_name) => {
            if prev.is_some() {
                io.remove_tree(&join(exe_dir, PREVIOUS_DIR)).await?;
            }
            Ok(as_name)
        }
        Err(err) => {
            if let Some(mut m) = placed {
                // The earlier install's logs and its set-aside files are not this attempt's to delete.
                if let Some(prev) = &prev {
                    m.runtime.retain(|r| {
                        !r.eq_ignore_ascii_case(PREVIOUS_DIR)
                            && !prev
                                .manifest
                                .runtime
                                .iter()
                                .any(|p| p.to_lowercase() == r.to_lowercase())
                    });
                }
                let _ = undo(exe_dir, &m, io).await;
            }
            if let Some(prev) = &prev {
                let _ = restore_previous(exe_dir, prev, io).await;
            }
            Err(err)
        }
    }
}

struct PlannedCopy {
    from: String,
    to: String,
    rel: String,
    replace: bool,
}

/// The part of install_now that changes the game's folder. What it leaves in `prev` and `placed` is what a failure has
/// to put back.
async fn place_files(
    exe_dir: &str,
    package_dir: &str,
    options: &InstallOptiScalerOptions,
    prev: &mut Option<PreviousInstall>,
    placed: &mut Option<OptiScalerManifest>,
    io: &dyn OptiScalerIo,
) -> anyhow::Result<String> {
    if let Some(prev) = prev.as_mut() {
        set_aside(exe_dir, prev, io).await?;
    }
    let prev = prev.as_ref();

    let by_hand = |name: &str| {
        anyhow::anyhow!(t_main(
            "mainUpgrades.opti.byHand",
            Some(&translate_vars! { "name" => name })
        ))
    };
    for name in MANUAL_INSTALL_FILES {
        if io.stat(&join(exe_dir, name)).await.is_some() {
            return Err(by_hand(name));
        }
    }
    for name in PROXY_NAMES.iter().chain(OLD_OPTISCALER_NAMES) {
        if is_opti_scaler_dll(&join(exe_dir, name), io).await {
            return Err(by_hand(name));
        }
    }

    let mut as_name: Option<&str> = None;
    for name in PROXY_NAMES {
        if io.stat(&join(exe_dir, name)).await.is_none() {
            as_name = Some(name);
            break;
        }
    }
    let Some(as_name) = as_name else {
        anyhow::bail!(t_main(
            "mainUpgrades.opti.namesTaken",
            Some(&translate_vars! { "names" => PROXY_NAMES.join(", ") })
        ));
    };

    let nvidia = options.gpu_vendor == GpuInfoVendor::Nvidia;
    let mut sources = list_files(package_dir, io).await;
    // Only files at the top of the release are left out.
    sources.retain(|rel| {
        rel.contains('/')
            || !(SKIPPED_PACKAGE_FILES.is_match(rel)
                || (nvidia && NON_NVIDIA_FILES.contains(&rel.to_lowercase().as_str())))
    });

    // Plan every change before making any, so the manifest lists all of them.
    let mut plan = OptiScalerManifest {
        tool: OptiScalerManifestTool::OptiScaler,
        version: options.version.clone(),
        as_name: as_name.to_string(),
        gpu_vendor: options.gpu_vendor,
        added: Vec::new(),
        replaced: Vec::new(),
        kept: Vec::new(),
        dirs: Vec::new(),
        runtime: Vec::new(),
        files: IndexMap::new(),
    };
    let mut copies: Vec<PlannedCopy> = Vec::new();
    let mut dir_set: HashSet<String> = HashSet::new();
    for rel in &sources {
        let target = if rel.eq_ignore_ascii_case("optiscaler.dll") {
            as_name
        } else {
            rel.as_str()
        };
        for (slash, _) in target.match_indices('/') {
            let d = &target[..slash];
            if dir_set.insert(d.to_lowercase()) && io.stat(&in_dir(exe_dir, d)).await.is_none() {
                plan.dirs.push(d.to_string());
            }
        }
        let to = in_dir(exe_dir, target);
        let existing = io.stat(&to).await;
        if let Some(existing) = existing {
            if existing.is_directory || io.stat(&format!("{to}{BACKUP_SUFFIX}")).await.is_some() {
                plan.kept.push(target.to_string());
                continue;
            }
            plan.replaced.push(target.to_string());
        } else {
            plan.added.push(target.to_string());
        }
        copies.push(PlannedCopy {
            from: in_dir(package_dir, rel),
            to,
            rel: target.to_string(),
            replace: existing.is_some(),
        });
    }
    for name in RUNTIME_FILES {
        if io.stat(&join(exe_dir, name)).await.is_none() {
            plan.runtime.push(name.to_string());
        }
    }
    if let Some(prev) = prev {
        // Folders and logs of the earlier install still belong to OptiScaler; the set-aside folder goes after a crash.
        add_more(
            &mut plan.dirs,
            prev.manifest.dirs.iter().map(String::as_str),
        );
        add_more(
            &mut plan.runtime,
            prev.manifest
                .runtime
                .iter()
                .map(String::as_str)
                .chain([PREVIOUS_DIR]),
        );
    }

    let manifest_path = join(exe_dir, OPTISCALER_MANIFEST);
    let m = placed.insert(plan);
    write_manifest(&manifest_path, m, io).await?;
    for d in &m.dirs {
        io.mkdir(&in_dir(exe_dir, d)).await?;
    }
    for c in copies {
        if c.replace {
            io.rename(&c.to, &format!("{}{BACKUP_SUFFIX}", c.to))
                .await?;
        }
        io.copy_file(&c.from, &c.to).await?;
        m.files.insert(c.rel, written_file(&c.to, io).await?);
    }

    let ini = join(exe_dir, "OptiScaler.ini");
    if is_present_file(&ini, io).await {
        let fresh = String::from_utf8_lossy(&io.read_file(&ini).await?).into_owned();
        let mut text = fresh.clone();
        let same_vendor = prev.is_some_and(|p| p.manifest.gpu_vendor == options.gpu_vendor);
        let prev_ini = prev.and_then(|p| Some((p, p.ini.as_deref()?)));
        // The user's settings carry over; when the graphics card maker changed, PlayOut's own edits for the old one
        // do not.
        if let Some((prev, prev_ini)) = prev_ini {
            let except: Vec<IniKey<'_>> = if same_vendor {
                Vec::new()
            } else {
                ini_edits_for(prev.manifest.gpu_vendor)
                    .into_iter()
                    .map(IniKey::from)
                    .collect()
            };
            text = carry_ini_values(&text, prev_ini, &except);
        }
        if prev_ini.is_none() || !same_vendor {
            for e in ini_edits_for(options.gpu_vendor) {
                text = set_ini_value(&text, e.section, e.key, e.value);
            }
        }
        if text != fresh {
            io.write_file(&ini, text.as_bytes()).await?;
            m.files
                .insert("OptiScaler.ini".to_string(), written_file(&ini, io).await?);
        }
    }
    write_manifest(&manifest_path, m, io).await?;
    Ok(as_name.to_string())
}

/// The manifest's record of a file just written.
async fn written_file(path: &str, io: &dyn OptiScalerIo) -> io::Result<OptiScalerWrittenFile> {
    Ok(OptiScalerWrittenFile {
        size: io.stat(path).await.map_or(0.0, |s| s.size as f64),
        sha256: io.sha256(path).await?,
    })
}

// --- Finding and removing installs ---

/// Every PlayOut OptiScaler manifest under `install_dir` (shallowest first).
async fn find_manifests(install_dir: &str, io: &dyn OptiScalerIo) -> Vec<String> {
    if is_protected_path(install_dir) {
        return Vec::new();
    }
    walk(install_dir, io, |_| true, MAX_DEPTH)
        .await
        .into_iter()
        .filter(|f| f.name.to_lowercase() == OPTISCALER_MANIFEST)
        .map(|f| f.path)
        .collect()
}

/// The OptiScaler PlayOut installed in a game: the folder (relative to `install_dir`, "" for the same folder), the
/// file name and the version, from its manifest. None when there is none.
pub async fn find_opti_scaler_install(
    install_dir: impl AsRef<Path>,
    io: Option<&dyn OptiScalerIo>,
) -> Option<OptiScalerStateInstalled> {
    let install_dir = path_text(install_dir);
    let io = io_or_real(io);
    for path in find_manifests(&install_dir, io).await {
        if let Some(m) = read_manifest(&path, io).await {
            return Some(OptiScalerStateInstalled {
                rel_dir: relative(&install_dir, &dirname(&path)),
                as_name: m.as_name,
                version: m.version,
            });
        }
    }
    None
}

/// Every game file an OptiScaler PlayOut installed has added or replaced, relative to `install_dir` with forward
/// slashes, from all its manifests in the game. These belong to OptiScaler: the DLL update leaves them alone, so
/// Remove OptiScaler can still take them out (or put the game's own back). Empty when there is no PlayOut install.
pub async fn opti_scaler_files(
    install_dir: impl AsRef<Path>,
    io: Option<&dyn OptiScalerIo>,
) -> Vec<String> {
    let install_dir = path_text(install_dir);
    let io = io_or_real(io);
    let mut out = Vec::new();
    for path in find_manifests(&install_dir, io).await {
        let Some(m) = read_manifest(&path, io).await else {
            continue;
        };
        let dir = dirname(&path);
        for rel in m.added.iter().chain(&m.replaced) {
            out.push(relative_slashes(&install_dir, &in_dir(&dir, rel)));
        }
    }
    out
}

/// Removes every OptiScaler PlayOut installed in a game: the files it added (and the logs OptiScaler wrote) are
/// deleted, the game files it replaced are put back from their `.playout-original` copies, and the folders it made are
/// deleted when empty. Nothing PlayOut did not add is touched: a file the game has replaced since (a game update or a
/// file check) stays, and for a replaced one the out-of-date backup is deleted. Returns those files, relative to
/// `install_dir` with forward slashes (empty when everything went back). Does nothing when there is no PlayOut
/// install.
pub async fn remove_opti_scaler(
    install_dir: impl AsRef<Path>,
    io: Option<&dyn OptiScalerIo>,
) -> anyhow::Result<Vec<String>> {
    let install_dir = path_text(install_dir);
    let io = io_or_real(io);
    let mut left_alone = Vec::new();
    for path in find_manifests(&install_dir, io).await {
        let Some(m) = read_manifest(&path, io).await else {
            continue;
        };
        let dir = dirname(&path);
        for rel in undo(&dir, &m, io).await? {
            left_alone.push(relative_slashes(&install_dir, &in_dir(&dir, &rel)));
        }
    }
    Ok(left_alone)
}
