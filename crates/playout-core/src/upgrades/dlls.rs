//! The DLL update upgrade: finds a game's DLSS / FSR / XeSS files, fetches the newest official ones from NVIDIA,
//! Intel and AMD's own GitHub repositories (docs/research/upgrades/vendor-dlls.md), checks them (size, git blob
//! SHA-1, file version, Authenticode signer) and swaps them in. Every replaced file is kept beside it as
//! `<file>.playout-original`, so Restore puts the game back exactly. Older files are never put over newer ones.
//!
//! Which backups belong to this upgrade is listed in `<install_dir>/.playout-dlls.json` (DLL_MANIFEST), with the
//! SHA-256 of the file PlayOut put in. A backup not listed there belongs to another upgrade (OptiScaler keeps its
//! originals under the same suffix) and is never touched here. A listed backup whose game file no longer matches what
//! PlayOut put in (the game was updated or its files verified since) is outdated: it is dropped, not restored.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use memchr::memmem;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::upgrades::{FoundUpscalerDll, UpscalerDllKind};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use crate::convert::god::locale_compare;
use crate::emulator_setup::types::ResolvedDownload;
use crate::i18n::t_main;
use crate::util::fs::{error_code, list_dir};
use crate::util::google_drive::encode_uri_component;
use crate::util::paths::lexical_normalize;
use crate::util::real_fs::{rm, Dirent, RmOptions};
use crate::util::text::{is_js_whitespace, js_trim};

/// The file name games ship each upscaler file under.
pub const DLL_FILE_NAMES: &[(UpscalerDllKind, &str)] = &[
    (UpscalerDllKind::Dlss, "nvngx_dlss.dll"),
    (UpscalerDllKind::Dlssg, "nvngx_dlssg.dll"),
    (UpscalerDllKind::Dlssd, "nvngx_dlssd.dll"),
    (UpscalerDllKind::FsrDx12, "amd_fidelityfx_dx12.dll"),
    (UpscalerDllKind::FsrVk, "amd_fidelityfx_vk.dll"),
    (UpscalerDllKind::Xess, "libxess.dll"),
    (UpscalerDllKind::XessDx11, "libxess_dx11.dll"),
    (UpscalerDllKind::XessFg, "libxess_fg.dll"),
    (UpscalerDllKind::Xell, "libxell.dll"),
];

/// `DLL_FILE_NAMES[kind]`.
pub fn dll_file_name(kind: UpscalerDllKind) -> &'static str {
    DLL_FILE_NAMES
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or("", |(_, name)| name)
}

/// The suffix of the copy kept of every file PlayOut replaced.
pub const BACKUP_SUFFIX: &str = ".playout-original";

/// The list of files this upgrade replaced, kept in the game's folder (see the module comment).
pub const DLL_MANIFEST: &str = ".playout-dlls.json";

/// The suffix of the new file while it is copied in, before it is renamed over the game's file.
const NEW_SUFFIX: &str = ".playout-new";

/// Why nothing can be changed or put back when the manifest is damaged.
fn manifest_unreadable() -> String {
    t_main("mainUpgrades.dlls.manifestUnreadable", None)
}

/// Why a file in a protected folder (WindowsApps, or access denied) is left alone.
fn protected_reason() -> String {
    t_main("mainUpgrades.dlls.protected", None)
}

/// Folders deeper than this inside the game are not looked at.
const MAX_DEPTH: usize = 8;
/// At most this many folder entries are looked at (a huge folder cannot stall the menu).
const MAX_ENTRIES: usize = 200_000;

/// The file system calls this module makes (tests may replace them).
#[async_trait]
pub trait DllIo: Send + Sync {
    async fn readdir(&self, dir: &Path) -> io::Result<Vec<Dirent>>;
    async fn read_file(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// Whether something is at `path` (a link itself counts, whatever it points at).
    async fn exists(&self, path: &Path) -> bool;
    /// Copy `from` to `to`; with `exclusive`, fails when `to` exists.
    async fn copy_file(&self, from: &Path, to: &Path, exclusive: bool) -> io::Result<()>;
    async fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    async fn rm(&self, path: &Path) -> io::Result<()>;
    async fn mkdir(&self, dir: &Path) -> io::Result<()>;
    async fn write_file(&self, path: &Path, data: &str) -> io::Result<()>;
}

/// The real file system.
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeDllIo;

/// `fs.copyFile(from, to, COPYFILE_EXCL)`: the name is taken first (that fails when it exists), then the system's own
/// copy fills it, which keeps the file's dates and attributes.
fn copy_file_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)?,
    );
    let copied = std::fs::copy(from, to);
    if copied.is_err() {
        let _ = std::fs::remove_file(to);
    }
    copied.map(|_| ())
}

#[async_trait]
impl DllIo for NodeDllIo {
    async fn readdir(&self, dir: &Path) -> io::Result<Vec<Dirent>> {
        // An unreadable folder lists as empty: the search skips it either way.
        Ok(list_dir(dir).await)
    }

    async fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        tokio::fs::read(path).await
    }

    async fn exists(&self, path: &Path) -> bool {
        tokio::fs::symlink_metadata(path).await.is_ok()
    }

    async fn copy_file(&self, from: &Path, to: &Path, exclusive: bool) -> io::Result<()> {
        if !exclusive {
            return tokio::fs::copy(from, to).await.map(|_| ());
        }
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        crate::main_process::spawn_blocking(move || copy_file_exclusive(&from, &to))
            .await
            .unwrap_or_else(|join| Err(io::Error::other(join.to_string())))
    }

    async fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        tokio::fs::rename(from, to).await
    }

    async fn rm(&self, path: &Path) -> io::Result<()> {
        let options = RmOptions {
            force: true,
            recursive: true,
            ..RmOptions::default()
        };
        rm(path, options).await
    }

    async fn mkdir(&self, dir: &Path) -> io::Result<()> {
        tokio::fs::create_dir_all(dir).await
    }

    async fn write_file(&self, path: &Path, data: &str) -> io::Result<()> {
        tokio::fs::write(path, data).await
    }
}

/// The real file system (TS `nodeDllIo`), as this module's functions take it.
pub fn node_dll_io() -> Arc<dyn DllIo> {
    Arc::new(NodeDllIo)
}

/// One file this upgrade replaced.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct DllManifestEntry {
    /// Path inside the game's folder, as scanned.
    rel_path: String,
    /// SHA-256 of the file PlayOut put in; None when unknown (a swap that failed halfway: trust the backup).
    sha256: Option<String>,
    /// The version PlayOut put in.
    version: String,
}

/// The files this upgrade replaced in one game, by manifest_key.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
struct DllManifest {
    files: IndexMap<String, DllManifestEntry>,
}

/// The manifest key of a path inside the game (forward slashes, lower case: Windows paths ignore case).
fn manifest_key(rel_path: &str) -> String {
    rel_path
        .split(['\\', '/'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect::<Vec<_>>()
        .join("/")
        .to_lowercase()
}

/// True when a path inside the game stays inside it (not absolute, no "..").
fn is_inside(rel_path: &str) -> bool {
    let bytes = rel_path.as_bytes();
    let absolute = rel_path.starts_with(['\\', '/'])
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':');
    !rel_path.is_empty() && !absolute && !rel_path.split(['\\', '/']).any(|p| p == "..")
}

/// `<path><suffix>`: the suffix goes after the whole file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn sha256_of(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Lower-case hexadecimal digits only, `len` of them.
fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One listed file as the manifest holds it; None when it is damaged.
fn manifest_entry(value: &Value) -> Option<DllManifestEntry> {
    let text = |key: &str| value.get(key)?.as_str().map(str::to_string);
    let rel_path = text("relPath").filter(|p| is_inside(p))?;
    let version = text("version")?;
    let sha256 = match value.get("sha256")? {
        Value::Null => None,
        Value::String(hash) if is_lower_hex(hash, 64) => Some(hash.clone()),
        _ => return None,
    };
    Some(DllManifestEntry {
        rel_path,
        sha256,
        version,
    })
}

/// The game's manifest: empty when there is none, None when it exists but cannot be read or is damaged.
async fn read_manifest(install_dir: &Path, io: &dyn DllIo) -> Option<DllManifest> {
    let path = install_dir.join(DLL_MANIFEST);
    let mut out = DllManifest::default();
    if !io.exists(&path).await {
        return Some(out);
    }
    let bytes = io.read_file(&path).await.ok()?;
    let raw: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()?;
    for value in raw.get("files")?.as_object()?.values() {
        let entry = manifest_entry(value)?;
        out.files.insert(manifest_key(&entry.rel_path), entry);
    }
    Some(out)
}

/// Saves the manifest (written aside, then renamed over); deletes it when nothing is listed.
async fn write_manifest(install_dir: &Path, m: &DllManifest, io: &dyn DllIo) -> io::Result<()> {
    let path = install_dir.join(DLL_MANIFEST);
    if m.files.is_empty() {
        return io.rm(&path).await;
    }
    let temp = with_suffix(&path, ".tmp");
    io.write_file(&temp, &serde_json::to_string_pretty(m)?)
        .await?;
    io.rename(&temp, &path).await
}

/// True when a listed backup still holds the game's own file for `current` (the bytes now in the game, None when
/// the file is missing): the game file is still the one PlayOut put in, or the entry trusts the backup.
fn backup_is_current(entry: &DllManifestEntry, current: Option<&[u8]>) -> bool {
    match (&entry.sha256, current) {
        (Some(hash), Some(current)) => sha256_of(current) == *hash,
        _ => true,
    }
}

/// The kind of an upscaler file by its file name, in any letter case.
fn kind_by_name(name: &str) -> Option<UpscalerDllKind> {
    let name = name.to_lowercase();
    DLL_FILE_NAMES
        .iter()
        .find(|(_, file)| *file == name)
        .map(|(kind, _)| *kind)
}

/// True when a path runs through a `WindowsApps` folder (Microsoft Store games: protected and integrity checked).
fn in_windows_apps(path: &Path) -> bool {
    path.to_string_lossy()
        .split(['\\', '/'])
        .any(|part| part.to_lowercase() == "windowsapps")
}

/// One upscaler file [`scan_upscaler_dlls`] found, with its full path.
#[derive(Debug, Clone, PartialEq)]
pub struct ScannedUpscalerDll {
    pub dll: FoundUpscalerDll,
    pub path: PathBuf,
}

impl Deref for ScannedUpscalerDll {
    type Target = FoundUpscalerDll;

    fn deref(&self) -> &FoundUpscalerDll {
        &self.dll
    }
}

impl Borrow<FoundUpscalerDll> for ScannedUpscalerDll {
    fn borrow(&self) -> &FoundUpscalerDll {
        &self.dll
    }
}

impl From<ScannedUpscalerDll> for FoundUpscalerDll {
    fn from(scanned: ScannedUpscalerDll) -> Self {
        scanned.dll
    }
}

/// One file for [`scan_upscaler_dlls`]' list: `bytes` None is a missing or unreadable file.
async fn scanned_dll(
    kind: UpscalerDllKind,
    path: PathBuf,
    rel_path: String,
    bytes: Option<Vec<u8>>,
    missing: bool,
    entry: Option<&DllManifestEntry>,
    io: &dyn DllIo,
) -> ScannedUpscalerDll {
    let swapped = match entry {
        Some(entry) => {
            io.exists(&with_suffix(&path, BACKUP_SUFFIX)).await
                && (missing
                    || bytes
                        .as_deref()
                        .is_some_and(|b| backup_is_current(entry, Some(b))))
        }
        None => false,
    };
    ScannedUpscalerDll {
        dll: FoundUpscalerDll {
            kind,
            rel_path,
            version: bytes.as_deref().and_then(read_pe_file_version),
            swapped,
        },
        path,
    }
}

/// Find the game's upscaler files: every file named as in DLL_FILE_NAMES (any letter case) inside `install_dir`, with
/// its file version and whether PlayOut keeps an original of it. Junctions and symbolic links are never followed,
/// `WindowsApps` folders inside the game are skipped, and the search stops 8 folders deep. `swapped` is true only for
/// a file listed in the manifest whose backup is there and which is still the file PlayOut put in. Files the manifest
/// lists that the search did not reach, or that are missing now (while their backup is there), are added too (a
/// missing one with version None), so Restore is still offered for them. Nothing is changed.
pub async fn scan_upscaler_dlls(
    install_dir: &Path,
    io: Option<Arc<dyn DllIo>>,
) -> Vec<ScannedUpscalerDll> {
    let io = io.unwrap_or_else(node_dll_io);
    let io = io.as_ref();
    let mut found: Vec<ScannedUpscalerDll> = Vec::new();
    let manifest = read_manifest(install_dir, io).await.unwrap_or_default();
    let mut seen: HashSet<String> = HashSet::new();

    // The folders being read: their entries still to look at, their path, and how deep they are.
    let mut folders = Vec::new();
    if let Ok(list) = io.readdir(install_dir).await {
        folders.push((list.into_iter(), install_dir.to_path_buf(), 0));
    }
    let mut entries = 0;
    while let Some((list, dir, depth)) = folders.last_mut() {
        let Some(entry) = list.next() else {
            folders.pop();
            continue;
        };
        entries += 1;
        if entries > MAX_ENTRIES {
            break;
        }
        // Junctions and symbolic links are reparse points: never followed, never swapped.
        if entry.is_symbolic_link() {
            continue;
        }
        let path = dir.join(&entry.name);
        if entry.is_directory() {
            let depth = *depth + 1;
            if depth <= MAX_DEPTH && entry.name.to_lowercase() != "windowsapps" {
                if let Ok(list) = io.readdir(&path).await {
                    folders.push((list.into_iter(), path, depth));
                }
            }
            continue;
        }
        if !entry.is_file() {
            continue;
        }
        let Some(kind) = kind_by_name(&entry.name) else {
            continue;
        };
        let rel_path = path
            .strip_prefix(install_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let key = manifest_key(&rel_path);
        let listed = manifest.files.get(&key);
        seen.insert(key);
        let bytes = io.read_file(&path).await.ok();
        found.push(scanned_dll(kind, path, rel_path, bytes, false, listed, io).await);
    }

    // Listed files the search missed (it was cut short, or the file is gone while its backup is there).
    for (key, entry) in &manifest.files {
        if seen.contains(key) {
            continue;
        }
        let name = entry.rel_path.rsplit(['\\', '/']).next().unwrap_or("");
        let rel_path = lexical_normalize(&entry.rel_path);
        let path = install_dir.join(&rel_path);
        let Some(kind) = kind_by_name(name) else {
            continue;
        };
        if in_windows_apps(&path) || !io.exists(&with_suffix(&path, BACKUP_SUFFIX)).await {
            continue;
        }
        let missing = !io.exists(&path).await;
        let bytes = if missing {
            None
        } else {
            io.read_file(&path).await.ok()
        };
        let rel_path = rel_path.to_string_lossy().into_owned();
        found.push(scanned_dll(kind, path, rel_path, bytes, missing, Some(entry), io).await);
    }
    found.sort_by(|a, b| locale_compare(&a.rel_path, &b.rel_path));
    found
}

const FIXED_SIGNATURE: u32 = 0xfeef_04bd;

/// "VS_VERSION_INFO" in UTF-16LE.
static VERSION_KEY: LazyLock<Vec<u8>> = LazyLock::new(|| {
    "VS_VERSION_INFO"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect()
});

fn read_u32_le(buf: &[u8], at: usize) -> Option<u32> {
    let bytes = buf.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// The four numeric parts of the VS_FIXEDFILEINFO starting at `at`, or None when it is not one.
fn fixed_info_at(buf: &[u8], at: usize) -> Option<String> {
    if read_u32_le(buf, at)? != FIXED_SIGNATURE {
        return None;
    }
    // dwStrucVersion is 0x00010000 in every real version resource.
    if read_u32_le(buf, at + 4)? != 0x0001_0000 {
        return None;
    }
    let ms = read_u32_le(buf, at + 8)?;
    let ls = read_u32_le(buf, at + 12)?;
    Some(format!(
        "{}.{}.{}.{}",
        ms >> 16,
        ms & 0xffff,
        ls >> 16,
        ls & 0xffff
    ))
}

/// The file version of a Windows DLL or EXE ("310.9.16.0"), read from the numeric parts of its version resource
/// (VS_FIXEDFILEINFO), not the text one (NVIDIA writes "310,9,16,0" there). None when the bytes are not a program
/// file or have no version.
pub fn read_pe_file_version(buf: &[u8]) -> Option<String> {
    if buf.len() < 64 || !buf.starts_with(b"MZ") {
        return None;
    }
    // The fixed info follows the "VS_VERSION_INFO" key (padded to 4 bytes); look there first. (The key cannot
    // overlap itself, so going on after a whole match misses nothing.)
    let after_key = memmem::find_iter(buf, VERSION_KEY.as_slice()).find_map(|key| {
        let start = key + VERSION_KEY.len();
        (start..=start + 8).find_map(|at| fixed_info_at(buf, at))
    });
    // Fall back to the bare signature (with a valid structure version).
    after_key.or_else(|| {
        memmem::find_iter(buf, &FIXED_SIGNATURE.to_le_bytes()).find_map(|at| fixed_info_at(buf, at))
    })
}

/// JS `parseInt(text, 10)`: the number `text` starts with (None for NaN).
fn parse_int(text: &str) -> Option<i64> {
    let text = text.trim_start_matches(is_js_whitespace);
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    let n = digits[..end].parse::<i64>().unwrap_or(i64::MAX);
    Some(if negative { -n } else { n })
}

/// The numeric parts of a dotted version ("v310.9.16" gives 310, 9, 16); anything else counts as 0.
fn version_parts(v: &str) -> Vec<i64> {
    let v = js_trim(v);
    v.strip_prefix(['v', 'V'])
        .unwrap_or(v)
        .split('.')
        .map(|p| parse_int(p).unwrap_or(0))
        .collect()
}

/// The first four parts of a version (missing ones 0), as text.
fn four_parts(v: &str) -> String {
    let mut parts = version_parts(v);
    parts.resize(4, 0);
    parts
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// Compare two dotted versions by their numeric parts (missing parts count as 0, so "310.9.16" equals "310.9.16.0").
/// Negative when `a` is older, positive when newer, 0 when equal.
pub fn compare_versions(a: &str, b: &str) -> i32 {
    let (pa, pb) = (version_parts(a), version_parts(b));
    for i in 0..pa.len().max(pb.len()) {
        let part = |parts: &[i64]| parts.get(i).copied().unwrap_or(0);
        match part(&pa).cmp(&part(&pb)) {
            std::cmp::Ordering::Less => return -1,
            std::cmp::Ordering::Greater => return 1,
            std::cmp::Ordering::Equal => {}
        }
    }
    0
}

/// The FSR version of AMD's FSR 3.1 files by their file version (which is the FidelityFX API's version, not FSR's;
/// from DLSS Swapper's manifest).
const FSR_DISPLAY_VERSIONS: &[(&str, &str)] = &[
    ("1.0.0.36208", "3.1.0"),
    ("1.0.0.36604", "3.1.0"),
    ("1.0.0.36752", "3.1.0"),
    ("1.0.1.37507", "3.1.1"),
    ("1.0.1.38338", "3.1.2"),
    ("1.0.2.38022", "3.1.2"),
    ("1.0.1.39157", "3.1.3"),
    ("1.0.1.40157", "3.1.3"),
    ("1.0.1.39321", "3.1.3"),
    ("1.0.1.41314", "3.1.4"),
    ("1.0.1.42386", "3.1.4"),
];

/// The FSR version ("3.1.4") of an FSR 3.1 file's file version ("1.0.1.41314"), when known.
pub fn fsr_display_version(file_version: &str) -> Option<String> {
    let wanted = four_parts(file_version);
    FSR_DISPLAY_VERSIONS
        .iter()
        .find(|(file, _)| *file == wanted)
        .map(|(_, fsr)| fsr.to_string())
}

/// True when `candidate` is newer than the game's `current` file of this kind. FSR 3.1 files compare by their FSR
/// version (their file versions do not grow in order). An FSR file PlayOut does not know is only counted older when
/// both its whole file version and its build number are lower, so a file with a higher version (a newer FidelityFX
/// API) is never replaced because of a lower build number. Use this, not compare_versions, to tell whether a game's
/// file can be updated.
pub fn is_newer_dll(kind: UpscalerDllKind, current: &str, candidate: &str) -> bool {
    if matches!(kind, UpscalerDllKind::FsrDx12 | UpscalerDllKind::FsrVk) {
        if let (Some(a), Some(b)) = (fsr_display_version(current), fsr_display_version(candidate)) {
            return compare_versions(&b, &a) > 0;
        }
        let build = |v: &str| version_parts(v).get(3).copied().unwrap_or(0);
        return compare_versions(candidate, current) > 0 && build(candidate) > build(current);
    }
    compare_versions(candidate, current) > 0
}

/// The vendors whose upscaler files latest_vendor_dlls looks up.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DllVendor {
    #[serde(rename = "NVIDIA")]
    Nvidia,
    #[serde(rename = "Intel")]
    Intel,
    #[serde(rename = "AMD")]
    Amd,
}

impl DllVendor {
    pub const ALL: &'static [DllVendor] = &[DllVendor::Nvidia, DllVendor::Intel, DllVendor::Amd];

    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            DllVendor::Nvidia => "NVIDIA",
            DllVendor::Intel => "Intel",
            DllVendor::Amd => "AMD",
        }
    }
}

impl fmt::Display for DllVendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DllVendor {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        Self::ALL
            .iter()
            .find(|v| v.as_str() == s)
            .copied()
            .ok_or_else(|| anyhow!("unknown DLL vendor: {s}"))
    }
}

/// `VendorDll.signer`: who must have signed a file (Authenticode subject).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VendorDllSigner {
    #[serde(rename = "NVIDIA Corporation")]
    Nvidia,
    #[serde(rename = "Intel Corporation")]
    Intel,
    #[serde(rename = "Advanced Micro Devices, Inc.")]
    Amd,
    #[serde(rename = "Microsoft Windows Hardware Compatibility Publisher")]
    MicrosoftHardware,
}

impl VendorDllSigner {
    pub const ALL: &'static [VendorDllSigner] = &[
        VendorDllSigner::Nvidia,
        VendorDllSigner::Intel,
        VendorDllSigner::Amd,
        VendorDllSigner::MicrosoftHardware,
    ];

    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            VendorDllSigner::Nvidia => "NVIDIA Corporation",
            VendorDllSigner::Intel => "Intel Corporation",
            VendorDllSigner::Amd => "Advanced Micro Devices, Inc.",
            VendorDllSigner::MicrosoftHardware => {
                "Microsoft Windows Hardware Compatibility Publisher"
            }
        }
    }
}

impl fmt::Display for VendorDllSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VendorDllSigner {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        Self::ALL
            .iter()
            .find(|v| v.as_str() == s)
            .copied()
            .ok_or_else(|| anyhow!("unknown DLL signer: {s}"))
    }
}

/// One official upscaler file: where to get it and how to check it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VendorDll {
    pub kind: UpscalerDllKind,
    /// Its file version ("310.9.16.0").
    pub version: String,
    pub file_name: String,
    /// raw.githubusercontent.com address in the vendor's own repository.
    pub url: String,
    pub size: u64,
    /// Git blob SHA-1 the GitHub API gives for it.
    pub git_blob_sha: Option<String>,
    pub sha256: Option<String>,
    /// Who must have signed it (Authenticode subject).
    pub signer: VendorDllSigner,
}

/// A GitHub API JSON lookup (the service passes the emulator setup's fetch_json).
pub type FetchJson = Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<Value>> + Send + Sync>;

const API: &str = "https://api.github.com/repos";
const RAW: &str = "https://raw.githubusercontent.com";

const NVIDIA_REPO: &str = "NVIDIA/DLSS";
const NVIDIA_DIR: &str = "lib/Windows_x86_64/rel";
const INTEL_REPO: &str = "intel/xess";
const INTEL_DIR: &str = "bin";
const AMD_REPO: &str = "GPUOpen-LibrariesAndSDKs/FidelityFX-SDK";
/// The FSR 3.1 files games ship are only in SDK 1.1.4 (2.x split them up); no newer one will come.
const AMD_TAG: &str = "v1.1.4";
const AMD_DIR: &str = "PrebuiltSignedDLL";

/// (file name, size, version): the file versions of Intel's and AMD's files by name and size (their release tags are
/// SDK versions, not file versions, and the API does not give file versions). A file not listed here is not offered
/// until PlayOut knows it.
const KNOWN_FILE_VERSIONS: &[(&str, u64, &str)] = &[
    ("libxess.dll", 77_795_704, "2.0.2.68"),
    ("libxess_dx11.dll", 156_016, "2.0.2.68"),
    ("libxess_fg.dll", 22_957_432, "1.3.1.78"),
    ("libxell.dll", 415_368, "1.3.2.10"),
    ("amd_fidelityfx_dx12.dll", 6_675_664, "1.0.1.41314"),
    ("amd_fidelityfx_vk.dll", 9_332_432, "1.0.1.41314"),
];

const NVIDIA_KINDS: &[UpscalerDllKind] = &[
    UpscalerDllKind::Dlss,
    UpscalerDllKind::Dlssg,
    UpscalerDllKind::Dlssd,
];
const INTEL_KINDS: &[UpscalerDllKind] = &[
    UpscalerDllKind::Xess,
    UpscalerDllKind::XessDx11,
    UpscalerDllKind::XessFg,
    UpscalerDllKind::Xell,
];
const AMD_KINDS: &[UpscalerDllKind] = &[UpscalerDllKind::FsrDx12, UpscalerDllKind::FsrVk];

/// The signer pinned for each kind (XeLL is signed through Microsoft's hardware program).
fn signer_of(kind: UpscalerDllKind) -> VendorDllSigner {
    match kind {
        UpscalerDllKind::Xell => VendorDllSigner::MicrosoftHardware,
        UpscalerDllKind::Dlss | UpscalerDllKind::Dlssg | UpscalerDllKind::Dlssd => {
            VendorDllSigner::Nvidia
        }
        UpscalerDllKind::Xess | UpscalerDllKind::XessDx11 | UpscalerDllKind::XessFg => {
            VendorDllSigner::Intel
        }
        UpscalerDllKind::FsrDx12 | UpscalerDllKind::FsrVk => VendorDllSigner::Amd,
    }
}

/// The company name an Authenticode check must also see in the file (only XeLL needs it).
fn company_of(kind: UpscalerDllKind) -> Option<&'static str> {
    (kind == UpscalerDllKind::Xell).then_some("Intel Corporation")
}

static PLAIN_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]+$").expect("static regex"));
static VERSION_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[vV]?[0-9]+(\.[0-9]+){1,3}$").expect("static regex"));

async fn latest_tag(repo: &str, fetch_json: &FetchJson) -> anyhow::Result<Option<String>> {
    let release = fetch_json(&format!("{API}/{repo}/releases/latest")).await?;
    let tag = js_trim(
        release
            .get("tag_name")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    // Only plain tags ("v310.9.16") go into a URL.
    Ok(PLAIN_TAG.is_match(tag).then(|| tag.to_string()))
}

async fn list_files(
    repo: &str,
    dir: &str,
    tag: &str,
    fetch_json: &FetchJson,
) -> anyhow::Result<Vec<Value>> {
    let url = format!(
        "{API}/{repo}/contents/{dir}?ref={}",
        encode_uri_component(tag)
    );
    Ok(match fetch_json(&url).await? {
        Value::Array(files) => files,
        _ => Vec::new(),
    })
}

/// The VendorDll of one listed file, or None when it is not usable (unknown version, or no git blob SHA-1 to check).
fn vendor_file(
    kind: UpscalerDllKind,
    repo: &str,
    dir: &str,
    tag: &str,
    files: &[Value],
    version: Option<&str>,
) -> Option<VendorDll> {
    let file_name = dll_file_name(kind);
    let text = |file: &Value, key: &str| file.get(key).and_then(Value::as_str).map(str::to_string);
    let entry = files.iter().find(|f| {
        text(f, "name").is_some_and(|name| name.to_lowercase() == file_name)
            && text(f, "type").as_deref() != Some("dir")
    })?;
    let size = entry
        .get("size")
        .and_then(Value::as_f64)
        .filter(|size| *size > 0.0)? as u64;
    let sha = text(entry, "sha")
        .map(|sha| sha.to_lowercase())
        .filter(|sha| is_lower_hex(sha, 40))?;
    let version = version.or_else(|| {
        KNOWN_FILE_VERSIONS
            .iter()
            .find(|(name, known_size, _)| *name == file_name && *known_size == size)
            .map(|(_, _, version)| *version)
    })?;
    let prefix = format!("{RAW}/{repo}/");
    let url = text(entry, "download_url")
        .filter(|url| url.starts_with(&prefix))
        .unwrap_or_else(|| format!("{prefix}{tag}/{dir}/{file_name}"));
    Some(VendorDll {
        kind,
        version: version.to_string(),
        file_name: file_name.to_string(),
        url,
        size,
        git_blob_sha: Some(sha),
        sha256: None,
        signer: signer_of(kind),
    })
}

/// "v310.9.16" as a four-part file version ("310.9.16.0"), or None when the tag is not a version.
fn tag_version(tag: &str) -> Option<String> {
    VERSION_TAG.is_match(tag).then(|| four_parts(tag))
}

/// Told each vendor whose files could not be looked up (offline, rate limited).
pub type OnVendorFailed = Arc<dyn Fn(DllVendor, &anyhow::Error) + Send + Sync>;

/// What latest_vendor_dlls needs from outside.
#[derive(Clone)]
pub struct LatestVendorDllsDeps {
    pub fetch_json: FetchJson,
    /// Called for each vendor whose files could not be looked up (offline, rate limited).
    pub on_vendor_failed: Option<OnVendorFailed>,
}

async fn nvidia_dlls(fetch_json: &FetchJson) -> anyhow::Result<Vec<VendorDll>> {
    let Some(tag) = latest_tag(NVIDIA_REPO, fetch_json).await? else {
        return Ok(Vec::new());
    };
    let Some(version) = tag_version(&tag) else {
        return Ok(Vec::new());
    };
    let files = list_files(NVIDIA_REPO, NVIDIA_DIR, &tag, fetch_json).await?;
    Ok(NVIDIA_KINDS
        .iter()
        .filter_map(|kind| {
            vendor_file(*kind, NVIDIA_REPO, NVIDIA_DIR, &tag, &files, Some(&version))
        })
        .collect())
}

async fn intel_dlls(fetch_json: &FetchJson) -> anyhow::Result<Vec<VendorDll>> {
    let Some(tag) = latest_tag(INTEL_REPO, fetch_json).await? else {
        return Ok(Vec::new());
    };
    let files = list_files(INTEL_REPO, INTEL_DIR, &tag, fetch_json).await?;
    Ok(INTEL_KINDS
        .iter()
        .filter_map(|kind| vendor_file(*kind, INTEL_REPO, INTEL_DIR, &tag, &files, None))
        .collect())
}

async fn amd_dlls(fetch_json: &FetchJson) -> anyhow::Result<Vec<VendorDll>> {
    let files = list_files(AMD_REPO, AMD_DIR, AMD_TAG, fetch_json).await?;
    Ok(AMD_KINDS
        .iter()
        .filter_map(|kind| vendor_file(*kind, AMD_REPO, AMD_DIR, AMD_TAG, &files, None))
        .collect())
}

/// The newest official file of each kind: NVIDIA DLSS (the DLSS repository's latest release, lib/Windows_x86_64/rel),
/// Intel XeSS (the xess repository's latest release, bin) and AMD FSR 3.1 (FidelityFX SDK 1.1.4, PrebuiltSignedDLL).
/// A vendor that cannot be reached is left out (the others still come back) and named to `on_vendor_failed`, so the
/// caller can tell a partial answer from a complete one and ask again soon. About 5 GitHub API calls; the caller
/// caches the answer.
pub async fn latest_vendor_dlls(
    deps: LatestVendorDllsDeps,
) -> IndexMap<UpscalerDllKind, VendorDll> {
    let failed = deps.on_vendor_failed.as_ref();
    let (nvidia, intel, amd) = futures::join!(
        vendor_answer(DllVendor::Nvidia, nvidia_dlls(&deps.fetch_json), failed),
        vendor_answer(DllVendor::Intel, intel_dlls(&deps.fetch_json), failed),
        vendor_answer(DllVendor::Amd, amd_dlls(&deps.fetch_json), failed),
    );
    [nvidia, intel, amd]
        .into_iter()
        .flatten()
        .map(|file| (file.kind, file))
        .collect()
}

/// A vendor's files, none (and `on_vendor_failed` told) when they could not be looked up.
async fn vendor_answer(
    vendor: DllVendor,
    look: impl Future<Output = anyhow::Result<Vec<VendorDll>>>,
    on_vendor_failed: Option<&OnVendorFailed>,
) -> Vec<VendorDll> {
    look.await.unwrap_or_else(|err| {
        if let Some(on_vendor_failed) = on_vendor_failed {
            on_vendor_failed(vendor, &err);
        }
        Vec::new()
    })
}

/// Git's blob SHA-1 of some bytes: sha1("blob " + size + "\0" + bytes), as the GitHub API gives it.
pub fn git_blob_sha1(bytes: &[u8]) -> String {
    let mut hash = Sha1::new();
    hash.update(format!("blob {}\0", bytes.len()));
    hash.update(bytes);
    hex::encode(hash.finalize())
}

/// Fails unless `bytes` is the expected official file (size, blob SHA-1, SHA-256, program file, version).
fn check_bytes(file: &VendorDll, bytes: &[u8]) -> anyhow::Result<()> {
    let name = &file.file_name;
    if bytes.len() as u64 != file.size {
        bail!(t_main(
            "mainUpgrades.dlls.damagedSize",
            Some(&translate_vars! {
                "file" => name,
                "size" => bytes.len(),
                "expected" => file.size,
            }),
        ));
    }
    let checksum_error = || {
        anyhow!(t_main(
            "mainUpgrades.dlls.checksum",
            Some(&translate_vars! { "file" => name }),
        ))
    };
    if known_hash(&file.git_blob_sha).is_some_and(|sha| git_blob_sha1(bytes) != sha.to_lowercase())
    {
        return Err(checksum_error());
    }
    if known_hash(&file.sha256).is_some_and(|sha| sha256_of(bytes) != sha.to_lowercase()) {
        return Err(checksum_error());
    }
    let Some(version) = read_pe_file_version(bytes) else {
        bail!(t_main(
            "mainUpgrades.dlls.notProgram",
            Some(&translate_vars! { "file" => name }),
        ));
    };
    if compare_versions(&version, &file.version) != 0 {
        bail!(t_main(
            "mainUpgrades.dlls.wrongVersion",
            Some(&translate_vars! {
                "file" => name,
                "version" => version,
                "expected" => &file.version,
            }),
        ));
    }
    Ok(())
}

/// A checksum that is given (an empty one is as good as none).
fn known_hash(hash: &Option<String>) -> Option<&str> {
    hash.as_deref().filter(|hash| !hash.is_empty())
}

/// Download `d` into `dir` as `<dir>/<d.file_name>`; returns the saved path (emulator setup's download_file).
pub type DownloadVendorDll = Arc<
    dyn Fn(ResolvedDownload, &Path) -> BoxFuture<'static, anyhow::Result<PathBuf>> + Send + Sync,
>;

/// True when the file's Authenticode signature is valid and signed by the expected signer (path, expected signer,
/// company name the file must also carry when given). A check that could not be made is false.
pub type VerifySigner =
    Arc<dyn Fn(&Path, &str, Option<&str>) -> BoxFuture<'static, bool> + Send + Sync>;

/// What ensure_vendor_dll needs from outside.
#[derive(Clone)]
pub struct VendorDllDeps {
    pub download: DownloadVendorDll,
    pub verify_signer: VerifySigner,
}

/// Resolves when a running ensure_vendor_dll ends: the file's path, None when it failed.
type Running = Shared<BoxFuture<'static, Option<PathBuf>>>;

/// The ensure_vendor_dll calls running now, by cached file path (lower case), so two callers share one download.
static IN_FLIGHT: LazyLock<Mutex<HashMap<String, (u64, Running)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_JOB: AtomicU64 = AtomicU64::new(1);

/// Takes a job off [`IN_FLIGHT`] when it ends, however it ends.
struct InFlightJob {
    key: String,
    id: u64,
}

impl Drop for InFlightJob {
    fn drop(&mut self) {
        let mut in_flight = IN_FLIGHT.lock();
        if in_flight
            .get(&self.key)
            .is_some_and(|(id, _)| *id == self.id)
        {
            in_flight.remove(&self.key);
        }
    }
}

/// The official file, downloaded once into `<cache_dir>/<kind>/<version>/<file_name>` and checked: size, git blob
/// SHA-1 (and SHA-256 when known), file version, then the Authenticode signer it must carry. A file already in the
/// cache goes through the same checks (bytes and signer) before it is reused. A file failing any check is deleted and
/// an error is returned; a file with neither checksum known is refused. Calls for the same file at the same time
/// share one download; each download goes into its own temporary folder. A call that joined another's download and saw
/// it fail tries once more with its own `deps`: the first caller may have been stopped (its download aborted), which
/// must not fail a caller nobody stopped. Returns the cached file's path.
pub async fn ensure_vendor_dll(
    file: &VendorDll,
    cache_dir: &Path,
    deps: &VendorDllDeps,
    io: Option<Arc<dyn DllIo>>,
) -> anyhow::Result<PathBuf> {
    if !file.url.starts_with(&format!("{RAW}/")) {
        bail!(t_main(
            "mainUpgrades.dlls.notVendorUrl",
            Some(&translate_vars! { "file" => &file.file_name }),
        ));
    }
    if known_hash(&file.git_blob_sha).is_none() && known_hash(&file.sha256).is_none() {
        bail!(t_main(
            "mainUpgrades.dlls.noChecksum",
            Some(&translate_vars! { "file" => &file.file_name }),
        ));
    }
    let io = io.unwrap_or_else(node_dll_io);
    let dir = cache_dir
        .join(file.kind.as_str())
        .join(safe_segment(&file.version));
    let target = dir.join(&file.file_name);
    let key = target.to_string_lossy().to_lowercase();
    /// The download that was running already, or the one this call started.
    enum Job {
        Joined(Running),
        Started(tokio::task::JoinHandle<anyhow::Result<PathBuf>>),
    }
    loop {
        let job = {
            let mut in_flight = IN_FLIGHT.lock();
            match in_flight.get(&key) {
                Some((_, running)) => Job::Joined(running.clone()),
                None => {
                    let id = NEXT_JOB.fetch_add(1, Ordering::Relaxed);
                    let (ended, end) = oneshot::channel::<PathBuf>();
                    in_flight.insert(key.clone(), (id, end.map(Result::ok).boxed().shared()));
                    let entry = InFlightJob {
                        key: key.clone(),
                        id,
                    };
                    let (file, dir, target) = (file.clone(), dir.clone(), target.clone());
                    let (deps, io) = (deps.clone(), io.clone());
                    // Spawned: as the original's promise, it goes on when its first caller has gone.
                    Job::Started(crate::main_process::spawn_awaited(async move {
                        let result = {
                            // Off the list before anyone is told it ended: a caller that tries again must not
                            // find it.
                            let _entry = entry;
                            fetch_vendor_dll(&file, &dir, &target, &deps, io.as_ref()).await
                        };
                        // On a failure `ended` is dropped, which the callers that joined see as None.
                        if let Ok(path) = &result {
                            let _ = ended.send(path.clone());
                        }
                        result
                    }))
                }
            }
        };
        match job {
            Job::Joined(running) => {
                if let Some(path) = running.await {
                    return Ok(path);
                }
            }
            Job::Started(task) => return task.await?,
        }
    }
}

/// True when `path` holds the official file: its bytes pass check_bytes and its signer is the pinned one.
async fn is_verified(file: &VendorDll, path: &Path, deps: &VendorDllDeps, io: &dyn DllIo) -> bool {
    if !io.exists(path).await {
        return false;
    }
    match io.read_file(path).await {
        Ok(bytes) if check_bytes(file, &bytes).is_ok() => {}
        _ => return false,
    }
    (deps.verify_signer)(path, file.signer.as_str(), company_of(file.kind)).await
}

/// ensure_vendor_dll's work, for one caller at a time per file.
async fn fetch_vendor_dll(
    file: &VendorDll,
    dir: &Path,
    target: &Path,
    deps: &VendorDllDeps,
    io: &dyn DllIo,
) -> anyhow::Result<PathBuf> {
    if is_verified(file, target, deps, io).await {
        return Ok(target.to_path_buf());
    }
    io.rm(target).await?;
    let part_dir = dir.join(format!(
        "download-{}",
        hex::encode(rand::random::<[u8; 6]>())
    ));
    io.mkdir(&part_dir).await?;
    let result = async {
        let download = ResolvedDownload {
            version: file.version.clone(),
            url: file.url.clone(),
            file_name: file.file_name.clone(),
            size: Some(file.size),
            sha256: file.sha256.clone(),
        };
        let saved = (deps.download)(download, &part_dir).await?;
        check_bytes(file, &io.read_file(&saved).await?)?;
        if !(deps.verify_signer)(&saved, file.signer.as_str(), company_of(file.kind)).await {
            bail!(t_main(
                "mainUpgrades.dlls.notSigned",
                Some(&translate_vars! {
                    "file" => &file.file_name,
                    "signer" => file.signer.as_str(),
                }),
            ));
        }
        // Another PlayOut process may have put a checked copy there meanwhile: use it.
        if is_verified(file, target, deps, io).await {
            return Ok(target.to_path_buf());
        }
        io.rm(target).await?;
        io.rename(&saved, target).await?;
        Ok(target.to_path_buf())
    }
    .await;
    io.rm(&part_dir).await?;
    result
}

/// A version as a folder name (digits and dots only in practice).
fn safe_segment(version: &str) -> String {
    let safe: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "unknown".to_string()
    } else {
        safe
    }
}

/// The reason to show for a file system error on one file.
fn error_reason(err: &io::Error) -> String {
    match error_code(err) {
        "EPERM" | "EACCES" => protected_reason(),
        "EBUSY" => t_main("mainUpgrades.dlls.inUse", None),
        _ => err.to_string(),
    }
}

/// Why a file whose backup belongs to another upgrade is left alone.
fn other_upgrade_reason() -> String {
    t_main("mainUpgrades.dlls.otherUpgrade", None)
}

/// A new file for [`swap_dlls`] to put in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DllReplacement {
    pub path: PathBuf,
    pub version: String,
}

/// A file that was left alone, and why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DllFileReason {
    pub rel_path: String,
    pub reason: String,
}

/// What [`swap_dlls`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SwapDllsResult {
    /// The replaced files (paths inside the game).
    pub replaced: Vec<String>,
    pub skipped: Vec<DllFileReason>,
}

/// What [`restore_dlls`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreDllsResult {
    /// The files put back (paths inside the game).
    pub restored: Vec<String>,
    pub failed: Vec<DllFileReason>,
}

/// What is at a game file's path after a failed swap.
enum GameFileNow {
    /// Its SHA-256.
    Hash(String),
    Missing,
    Unreadable,
}

/// Put the newest official files over the game's files of the same kind (only the same file name: a frame generation
/// file never replaces an upscaler file). A file is replaced only when the new one is newer (is_newer_dll, against
/// the version read from the file now); DLSS 1 files and files whose version cannot be read are left alone. The
/// game's file is first kept as `<file>.playout-original` (an existing copy of this upgrade is never overwritten, so
/// it always holds the game's own file) and listed in DLL_MANIFEST. The new file is copied in beside the game's file
/// and then renamed over it, so a failed copy never touches the game's file; when the game's file did change anyway,
/// its backup is kept and listed so Restore can put it back. A backup that belongs to another upgrade is left alone
/// (the file is skipped), and a backup made outdated by a game update since is dropped first (the updated file is
/// then kept as the new original). Files that cannot be changed (protected folder, in use) are listed in `skipped`
/// with the reason; the rest still go ahead.
pub async fn swap_dlls<D>(
    install_dir: &Path,
    found: &[D],
    files: &IndexMap<UpscalerDllKind, DllReplacement>,
    io: Option<Arc<dyn DllIo>>,
) -> SwapDllsResult
where
    D: Borrow<FoundUpscalerDll> + Sync,
{
    let io = io.unwrap_or_else(node_dll_io);
    let io = io.as_ref();
    let mut result = SwapDllsResult::default();
    let wanted: Vec<(&FoundUpscalerDll, &DllReplacement)> = found
        .iter()
        .map(Borrow::borrow)
        .filter_map(|dll| files.get(&dll.kind).map(|next| (dll, next)))
        .collect();
    if wanted.is_empty() {
        return result;
    }
    let Some(mut manifest) = read_manifest(install_dir, io).await else {
        result.skipped = wanted
            .iter()
            .map(|(dll, _)| DllFileReason {
                rel_path: dll.rel_path.clone(),
                reason: manifest_unreadable(),
            })
            .collect();
        return result;
    };
    let mut new_hashes: HashMap<&Path, String> = HashMap::new();
    for (dll, next) in wanted {
        match swap_one(install_dir, dll, next, &mut manifest, &mut new_hashes, io).await {
            Ok(()) => result.replaced.push(dll.rel_path.clone()),
            Err(reason) => result.skipped.push(DllFileReason {
                rel_path: dll.rel_path.clone(),
                reason,
            }),
        }
    }
    result
}

/// [`swap_dlls`] for one file; the error is the reason it was skipped.
async fn swap_one<'a>(
    install_dir: &Path,
    dll: &FoundUpscalerDll,
    next: &'a DllReplacement,
    manifest: &mut DllManifest,
    new_hashes: &mut HashMap<&'a Path, String>,
    io: &dyn DllIo,
) -> Result<(), String> {
    let rel_path = &dll.rel_path;
    // Node's relative(install_dir, path) of the joined path.
    let relative = lexical_normalize(rel_path);
    if !is_inside(rel_path) || relative.to_string_lossy().starts_with("..") {
        return Err(t_main("mainUpgrades.dlls.outsideFolder", None));
    }
    let path = install_dir.join(relative);
    if in_windows_apps(&path) {
        return Err(protected_reason());
    }
    let key = manifest_key(rel_path);
    let backup = with_suffix(&path, BACKUP_SUFFIX);
    let before = io.read_file(&path).await.map_err(|e| error_reason(&e))?;
    let before_hash = sha256_of(&before);
    let mut has_backup = io.exists(&backup).await;
    match manifest.files.get(&key) {
        None if has_backup => return Err(other_upgrade_reason()),
        Some(listed) if !has_backup || !backup_is_current(listed, Some(&before)) => {
            // The game's file changed since PlayOut swapped it (a game update or a file check): the backup is
            // outdated.
            if has_backup {
                io.rm(&backup).await.map_err(|e| error_reason(&e))?;
            }
            manifest.files.shift_remove(&key);
            write_manifest(install_dir, manifest, io)
                .await
                .map_err(|e| error_reason(&e))?;
            has_backup = false;
        }
        _ => {}
    }
    let Some(version) = read_pe_file_version(&before) else {
        return Err(t_main("mainUpgrades.dlls.versionUnreadable", None));
    };
    drop(before);
    if dll.kind == UpscalerDllKind::Dlss && version_parts(&version)[0] < 2 {
        return Err(t_main("mainUpgrades.dlls.dlss1", None));
    }
    if !is_newer_dll(dll.kind, &version, &next.version) {
        return Err(t_main("mainUpgrades.dlls.isNewest", None));
    }
    let new_hash = match new_hashes.get(next.path.as_path()) {
        Some(hash) => hash.clone(),
        None => {
            let bytes = io.read_file(&next.path).await.map_err(|e| {
                t_main(
                    "mainUpgrades.dlls.newUnreadable",
                    Some(&translate_vars! { "reason" => error_reason(&e) }),
                )
            })?;
            let hash = sha256_of(&bytes);
            new_hashes.insert(&next.path, hash.clone());
            hash
        }
    };
    let temp = with_suffix(&path, NEW_SUFFIX);
    let prior = manifest.files.get(&key).cloned();
    let mut made_backup = false;
    let swapped: io::Result<()> = async {
        if !has_backup {
            io.copy_file(&path, &backup, true).await?;
            made_backup = true;
        }
        io.rm(&temp).await?;
        io.copy_file(&next.path, &temp, false).await?;
        // Listed before the game's file changes, so a backup is never left unlisted.
        manifest.files.insert(
            key.clone(),
            DllManifestEntry {
                rel_path: rel_path.clone(),
                sha256: Some(new_hash),
                version: next.version.clone(),
            },
        );
        write_manifest(install_dir, manifest, io).await?;
        io.rename(&temp, &path).await
    }
    .await;
    let Err(err) = swapped else {
        return Ok(());
    };

    let _ = io.rm(&temp).await;
    let mut reason = error_reason(&err);
    let now = match io.read_file(&path).await {
        Ok(bytes) => GameFileNow::Hash(sha256_of(&bytes)),
        Err(_) if io.exists(&path).await => GameFileNow::Unreadable,
        Err(_) => GameFileNow::Missing,
    };
    match now {
        GameFileNow::Hash(hash) if hash == before_hash => {
            // The game's file is untouched: the backup made for it can go.
            match prior {
                Some(prior) => {
                    manifest.files.insert(key.clone(), prior);
                }
                None => {
                    manifest.files.shift_remove(&key);
                }
            }
            if made_backup && io.rm(&backup).await.is_err() {
                // Still there: it is an exact copy of the game's file, so list it (Restore puts back the same
                // bytes).
                manifest.files.insert(
                    key,
                    DllManifestEntry {
                        rel_path: rel_path.clone(),
                        sha256: Some(before_hash),
                        version,
                    },
                );
            }
        }
        now => {
            // The game's file changed or is gone: keep the backup, listed, so Restore can put the game's file back.
            manifest.files.insert(
                key,
                DllManifestEntry {
                    rel_path: rel_path.clone(),
                    sha256: match now {
                        GameFileNow::Hash(hash) => Some(hash),
                        GameFileNow::Missing | GameFileNow::Unreadable => None,
                    },
                    version: next.version.clone(),
                },
            );
            reason = t_main(
                "mainUpgrades.dlls.changedKeptBackup",
                Some(&translate_vars! { "reason" => reason }),
            );
        }
    }
    let _ = write_manifest(install_dir, manifest, io).await;
    Err(reason)
}

/// Put back the game's own files: every file listed in DLL_MANIFEST gets its `<file>.playout-original` moved back
/// over it, also when the file itself is missing now. The found files (`_found`) are not needed: the manifest lists
/// what to put back, so files a scan missed are restored too; the parameter stays for the callers. A listed file the
/// game has updated since (it is no longer the file PlayOut put in) keeps the game's newer file: its outdated backup
/// is deleted and it is not listed in `restored`. Backups of other upgrades are never touched. Files that cannot be
/// put back (protected folder, in use) are listed in `failed`, as is a damaged manifest; the rest still are.
pub async fn restore_dlls<D>(
    install_dir: &Path,
    _found: &[D],
    io: Option<Arc<dyn DllIo>>,
) -> RestoreDllsResult
where
    D: Borrow<FoundUpscalerDll> + Sync,
{
    let io = io.unwrap_or_else(node_dll_io);
    let io = io.as_ref();
    let mut result = RestoreDllsResult::default();
    let Some(mut manifest) = read_manifest(install_dir, io).await else {
        result.failed.push(DllFileReason {
            rel_path: DLL_MANIFEST.to_string(),
            reason: manifest_unreadable(),
        });
        return result;
    };
    let mut entries: Vec<(String, DllManifestEntry)> = manifest
        .files
        .iter()
        .map(|(key, entry)| (key.clone(), entry.clone()))
        .collect();
    entries.sort_by(|(_, a), (_, b)| locale_compare(&a.rel_path, &b.rel_path));
    for (key, entry) in &entries {
        match restore_one(install_dir, entry, io).await {
            Ok(restored) => {
                manifest.files.shift_remove(key);
                if restored {
                    result.restored.push(entry.rel_path.clone());
                }
            }
            Err(err) => result.failed.push(DllFileReason {
                rel_path: entry.rel_path.clone(),
                reason: error_reason(&err),
            }),
        }
    }
    if manifest.files.len() != entries.len() {
        if let Err(err) = write_manifest(install_dir, &manifest, io).await {
            result.failed.push(DllFileReason {
                rel_path: DLL_MANIFEST.to_string(),
                reason: error_reason(&err),
            });
        }
    }
    result
}

/// [`restore_dlls`] for one listed file: whether it was put back (false: its backup is gone or was outdated). Either
/// way it need not be listed any more.
async fn restore_one(
    install_dir: &Path,
    entry: &DllManifestEntry,
    io: &dyn DllIo,
) -> io::Result<bool> {
    let path = install_dir.join(lexical_normalize(&entry.rel_path));
    let backup = with_suffix(&path, BACKUP_SUFFIX);
    if !io.exists(&backup).await {
        return Ok(false);
    }
    let current = if io.exists(&path).await {
        Some(io.read_file(&path).await?)
    } else {
        None
    };
    if !backup_is_current(entry, current.as_deref()) {
        // Updated by the game since: its own newer file stays, the outdated backup goes.
        io.rm(&backup).await?;
        return Ok(false);
    }
    io.rename(&backup, &path).await?;
    Ok(true)
}
