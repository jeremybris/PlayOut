// Copies of recompilation saves in the Emulation folder, without a server: each recomp's saves are copied into
//   <Emulation>/Recompilations Saves/<name>/current/<root index>/<rel...>   the newest saves
//   <Emulation>/Recompilations Saves/<name>/meta.json                       {hash, at, machine, roots, history}
// (<name> is readable: "Zelda 64 Recompiled (zelda64recomp-zelda64recomp)", see service.rs). The Emulation folder is
// what PlayOut's streaming sync shares between PCs (and it may itself sit in a cloud app's folder), so the copy is how
// saves reach other PCs. It is kept in step with RecompLauncher's three-way rule (local hash L, copy hash C, hash when
// last synced S): equal = in sync; only one side moved from S = that side wins and the other is backed up first; both
// moved = a conflict the user resolves, nothing overwritten meanwhile. Saves gone from a PC that synced them before
// are asked about too ("Restore from the Emulation folder" / "Start fresh"), never copied back silently; a PC that
// never synced the game takes the copy (first-time setup). Backups never go into the Emulation folder
// (they would be synced to every PC): both sides' backups are zips in <recomp root>/.playout/save-backups/<id>/.
//
// Work in progress inside the Emulation folder carries the ".playout-new" / ".playout-old" suffixes the Emulation
// folder sync leaves out (streaming/emulation_sync/rules.rs), so a half-written copy never travels.
//
// Safety: files are only ever deleted inside a save root (and only files the save listing itself reports, never
// through a link) or inside this recomp's copy folder; every deletion is checked with is_inside.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use anyhow::anyhow;
use chrono::{DateTime, Datelike, Local, SecondsFormat, Timelike, Utc};
use indexmap::IndexMap;
use playout_shared::recomp::{RecompCloudConflict, RecompCloudState, OLD_RECOMP_CLOUD_FOLDER};
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use crate::achievements::gog::js::js_date_parse;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::{error_code, is_missing_folder};
use crate::util::paths::{is_inside, known_folders, lexical_normalize, normalize_path, resolve};
use crate::util::real_fs::{rm, RmOptions};
use crate::util::text::js_trim;

use super::saves::{hash_saves, list_save_files, SaveFile};

/// Backups of replaced Emulation-folder copies, and of this PC's saves, kept per recompilation (both on this PC).
pub const KEEP_CLOUD_BACKUPS: usize = 10;
pub const KEEP_LOCAL_BACKUPS: usize = 10;
/// Saves bigger than this are not copied (the Emulation folder is no place for a mis-detected game folder).
pub const MAX_SYNC_BYTES: u64 = 512 * 1024 * 1024;

async fn is_dir(p: &Path, timeout_ms: u64) -> bool {
    // A disconnected drive (an Emulation folder on a USB or network drive) can take long to answer: give up after a
    // moment.
    let check = async {
        tokio::fs::metadata(p)
            .await
            .map(|st| st.is_dir())
            .unwrap_or(false)
    };
    tokio::time::timeout(Duration::from_millis(timeout_ms), check)
        .await
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------------------------------------------
// Small helpers the TypeScript had for free

/// A path as the text it is logged and compared as.
fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// `${path}${suffix}`: the path with text added to its last name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_os_string();
    out.push(suffix);
    PathBuf::from(out)
}

/// `randomBytes(bytes).toString('hex')` (at most 4 bytes).
fn random_hex(bytes: usize) -> String {
    let value = rand::random::<u32>();
    let hex = format!("{value:08x}");
    hex[..(bytes * 2).min(8)].to_string()
}

/// `text.slice(0, max)`, counted in UTF-16 units as JS does.
fn utf16_slice(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

/// `names.sort()`: JS's default order (by UTF-16 units).
fn js_sort(names: &mut [String]) {
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
}

/// `Date.prototype.toISOString`.
fn to_iso_string(date: &DateTime<Utc>) -> String {
    date.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `fs.readdir(dir)`: the names in a folder.
async fn read_dir_names(dir: &Path) -> io::Result<Vec<String>> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

/// `join(base, String(root), ...rel.split('/'))`, normalized as Node's `join` does (a `..` in `rel` is resolved, so
/// the is_inside checks see where the path really leads).
fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in rel.split('/').filter(|part| !part.is_empty()) {
        out.push(part);
    }
    lexical_normalize(out)
}

/// `fs.rename`, behind the seam the tests fail or hold it through (the TS tests spied on `fs.rename`).
async fn fs_rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        if let Some(result) = testing::intercept(testing::FsCall::Rename, from, to).await {
            return result;
        }
    }
    tokio::fs::rename(from, to).await
}

/// `fs.copyFile`, behind the same seam.
async fn fs_copy_file(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        if let Some(result) = testing::intercept(testing::FsCall::CopyFile, from, to).await {
            return result;
        }
    }
    tokio::fs::copy(from, to).await.map(|_| ())
}

/// The seam cloud_tests.rs stands in for `fs.rename` / `fs.copyFile` with (`vi.spyOn(fs, 'rename')`): a hook of the
/// test's own thread, seen by every rename and file copy this module makes on it.
#[cfg(test)]
pub(super) mod testing {
    use std::cell::RefCell;
    use std::io;
    use std::path::Path;
    use std::sync::Arc;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FsCall {
        Rename,
        CopyFile,
    }

    /// What a hook makes of a call it does not let through.
    pub enum Fault {
        /// The call fails with this error.
        Fail(io::Error),
        /// The call never returns (PlayOut stops there).
        Hang,
    }

    pub type Hook = Arc<dyn Fn(FsCall, &Path, &Path) -> Option<Fault> + Send + Sync>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Takes the hook out again when dropped (`spy.mockRestore()`).
    pub struct HookGuard;

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOK.with(|hook| *hook.borrow_mut() = None);
        }
    }

    /// Route this thread's renames and file copies through `hook` (`None` from it: the real call is made).
    pub fn set_hook(
        hook: impl Fn(FsCall, &Path, &Path) -> Option<Fault> + Send + Sync + 'static,
    ) -> HookGuard {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Arc::new(hook)));
        HookGuard
    }

    pub(super) async fn intercept(call: FsCall, from: &Path, to: &Path) -> Option<io::Result<()>> {
        let fault = {
            let hook = HOOK.with(|slot| slot.borrow().clone())?;
            hook(call, from, to)?
        };
        match fault {
            Fault::Fail(err) => Some(Err(err)),
            Fault::Hang => std::future::pending().await,
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Layout

static KEY_UNSAFE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9._-]+").expect("static regex"));
static KEY_DASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-{2,}").expect("static regex"));
static KEY_EDGES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[-.]+|[-.]+$").expect("static regex"));

/// A recompilation id as a folder name: "github:Mr-Wiseguy/Zelda64Recomp#mm" → "github-mr-wiseguy-zelda64recomp-mm"
/// (the local backups' folder, and the copy's folder in the old cloud folder).
pub fn cloud_save_key(entry_id: &str) -> String {
    let lower = entry_id.to_lowercase();
    let s = KEY_UNSAFE.replace_all(&lower, "-");
    let s = KEY_DASHES.replace_all(&s, "-");
    let s = KEY_EDGES.replace_all(&s, "");
    // Only ASCII is left, so 120 UTF-16 units are 120 bytes.
    let s = &s[..s.len().min(120)];
    if s.is_empty() {
        "recomp".to_string()
    } else {
        s.to_string()
    }
}

/// This recompilation's copy in the cloud folder older PlayOut versions used (adopted once, never changed).
pub fn old_cloud_save_dir(cloud_dir: impl AsRef<Path>, entry_id: &str) -> PathBuf {
    cloud_dir
        .as_ref()
        .join(OLD_RECOMP_CLOUD_FOLDER)
        .join(cloud_save_key(entry_id))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CloudMeta {
    /// savesHash of `current/`.
    pub hash: String,
    /// When these saves were uploaded (ISO).
    pub at: String,
    /// The PC that uploaded them (its name, shown to the user).
    pub machine: String,
    /// The uploading PlayOut install's own random id (CloudSyncDeps.machine_id): tells this PC's copies from another
    /// PC's with the same name (cloned images, two PCs both called GAMING-PC). Absent in copies written by older
    /// versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    /// The save folders as templates, in root-index order.
    pub roots: Vec<String>,
    /// The hashes this copy replaced, newest first (its ancestry, at most MAX_COPY_HISTORY): a PC whose last-synced
    /// hash is among them only fell behind and may take the copy; one whose hash is not there did not sync from this
    /// line of copies (two PCs uploaded from the same saves, then the Emulation folder sync merged their copies): a
    /// conflict. Absent in copies written by older versions (then any copy newer than the last sync is taken, as
    /// before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<String>>,
    /// What the copy is of, for other PCs to recognise it (PC Saves: the game's title and stable key). Recompilation
    /// copies have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<IndexMap<String, String>>,
}

/// Hashes kept in a copy's meta.json history.
pub const MAX_COPY_HISTORY: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaState {
    Missing,
    Unreadable,
    Ok,
}

struct LoadedMeta {
    state: MetaState,
    meta: Option<CloudMeta>,
}

impl LoadedMeta {
    fn unreadable() -> Self {
        LoadedMeta {
            state: MetaState::Unreadable,
            meta: None,
        }
    }
}

/// The copy's meta.json, telling "not there" (an empty copy, or one whose meta.json has not arrived yet) from "there
/// but unreadable" (an online-only placeholder that fails to open, half-written, corrupt).
async fn load_cloud_meta(base: &Path) -> LoadedMeta {
    load_meta_file(&base.join("meta.json")).await
}

/// A meta.json, or a pending one ("meta.json.<hex>.playout-new", see upload), read from `file`.
async fn load_meta_file(file: &Path) -> LoadedMeta {
    let bytes = match tokio::fs::read(file).await {
        Ok(bytes) => bytes,
        Err(err) => {
            return LoadedMeta {
                state: if error_code(&err) == "ENOENT" {
                    MetaState::Missing
                } else {
                    MetaState::Unreadable
                },
                meta: None,
            };
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(m) = serde_json::from_str::<Value>(text) else {
        return LoadedMeta::unreadable();
    };
    let (Some(hash), Some(roots)) = (
        m.get("hash").and_then(Value::as_str),
        m.get("roots").and_then(Value::as_array),
    ) else {
        return LoadedMeta::unreadable();
    };
    let strings = |values: &[Value]| -> Vec<String> {
        values
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    };
    LoadedMeta {
        state: MetaState::Ok,
        meta: Some(CloudMeta {
            hash: hash.to_string(),
            at: m
                .get("at")
                .and_then(Value::as_str)
                .map_or_else(|| "1970-01-01T00:00:00.000Z".to_string(), str::to_string),
            machine: m
                .get("machine")
                .and_then(Value::as_str)
                .unwrap_or("another PC")
                .to_string(),
            machine_id: m
                .get("machineId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string),
            roots: strings(roots),
            history: m.get("history").and_then(Value::as_array).map(|history| {
                let mut history = strings(history);
                history.truncate(MAX_COPY_HISTORY);
                history
            }),
            extra: string_record(m.get("extra")),
        }),
    }
}

/// An object's string values (meta.json's `extra`), else None.
fn string_record(v: Option<&Value>) -> Option<IndexMap<String, String>> {
    let object = v?.as_object()?;
    Some(
        object
            .iter()
            .filter_map(|(k, x)| x.as_str().map(|x| (k.clone(), x.to_string())))
            .collect(),
    )
}

/// The meta.json of the copy in `dir` (None when there is none or it is unreadable).
pub async fn read_copy_meta(dir: impl AsRef<Path>) -> Option<CloudMeta> {
    load_cloud_meta(dir.as_ref()).await.meta
}

/// The `current/<i>` folders of a copy whose meta.json is missing or unreadable (index-numbered folders).
async fn current_roots(base: &Path) -> io::Result<Vec<PathBuf>> {
    let current = base.join("current");
    let mut entries = match tokio::fs::read_dir(&current).await {
        Ok(entries) => entries,
        Err(err) if is_missing_folder(&err) => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut count: usize = 0;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let numbered = (1..=3).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_digit());
        if !numbered {
            continue;
        }
        // (A link to a folder is not a folder here, as for Node's Dirent.)
        let is_folder = entry.file_type().await.is_ok_and(|t| t.is_dir());
        if let (true, Ok(index)) = (is_folder, name.parse::<usize>()) {
            count = count.max(index + 1);
        }
    }
    Ok((0..count).map(|i| current.join(i.to_string())).collect())
}

static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\\/]+").expect("static regex"));

/// A save-folder template compared across PCs: '/' separators, no trailing one, case-insensitive.
fn template_key(t: &str) -> String {
    let slashed = SEPARATORS.replace_all(js_trim(t), "/");
    slashed.strip_suffix('/').unwrap_or(&slashed).to_lowercase()
}

/// For each copied root (meta.roots order), the index of this PC's save folder with the same template; None when the
/// two sets of save folders are not the same (a positional guess could write one folder's saves into another).
pub fn match_save_roots(cloud_roots: &[String], local_templates: &[String]) -> Option<Vec<usize>> {
    if cloud_roots.len() != local_templates.len() {
        return None;
    }
    let mut used: HashSet<usize> = HashSet::new();
    let mut out: Vec<usize> = Vec::new();
    for r in cloud_roots {
        let key = template_key(r);
        let j = local_templates
            .iter()
            .enumerate()
            .position(|(i, t)| !used.contains(&i) && template_key(t) == key)?;
        used.insert(j);
        out.push(j);
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------------------------------
// Zip writing (backups): stored/deflated entries, no zip64 (save backups are far below 4 GB; refused otherwise)

// PORT-NOTE: the TS built its own CRC-32 table; the `crc32fast` crate computes the same checksum.
fn crc32(buf: &[u8]) -> u32 {
    crc32fast::hash(buf)
}

struct DosTime {
    time: u16,
    date: u16,
}

/// A time as a zip stores it (the PC's local time, two-second steps, no year before 1980).
fn dos_time(d: &DateTime<Local>) -> DosTime {
    let year = d.year().max(1980);
    DosTime {
        time: ((d.hour() << 11) | (d.minute() << 5) | (d.second() / 2)) as u16,
        date: ((((year - 1980) as u32) << 9) | (d.month() << 5) | d.day()) as u16,
    }
}

/// `zlib.deflateRawSync(data)`.
fn deflate_raw(data: &[u8]) -> io::Result<Vec<u8>> {
    use std::io::Write;
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

/// What a zip entry is made from: a file on disk, or bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZipSource {
    File(PathBuf),
    Data(Vec<u8>),
}

/// One entry of [`write_zip`]: its name ('/'-separated) and what it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteZipEntry {
    pub name: String,
    pub from: ZipSource,
}

/// Node's `buf.writeUInt16LE(value)` refusing a value that does not fit (ERR_OUT_OF_RANGE).
fn u16_field(value: usize) -> anyhow::Result<[u8; 2]> {
    u16::try_from(value)
        .map(u16::to_le_bytes)
        .map_err(|_| anyhow!("The value of \"value\" is out of range. It must be >= 0 and <= 65535. Received {value}"))
}

/// The same for `buf.writeUInt32LE(value)`.
fn u32_field(value: usize) -> anyhow::Result<[u8; 4]> {
    u32::try_from(value)
        .map(u32::to_le_bytes)
        .map_err(|_| anyhow!("The value of \"value\" is out of range. It must be >= 0 and <= 4294967295. Received {value}"))
}

async fn write_zip_entries(
    handle: &mut tokio::fs::File,
    entries: &[WriteZipEntry],
) -> anyhow::Result<()> {
    let mut central: Vec<u8> = Vec::new();
    let mut offset: u64 = 0;
    for e in entries {
        let (data, mtime) = match &e.from {
            ZipSource::File(path) => {
                let data = tokio::fs::read(path).await?;
                let mtime = tokio::fs::metadata(path).await?.modified()?;
                (data, mtime)
            }
            ZipSource::Data(data) => (data.clone(), SystemTime::now()),
        };
        let deflated = deflate_raw(&data)?;
        let use_deflate = deflated.len() < data.len();
        let body: &[u8] = if use_deflate { &deflated } else { &data };
        let name = e.name.as_bytes();
        let crc = crc32(&data);
        let DosTime { time, date } = dos_time(&DateTime::<Local>::from(mtime));
        if offset + 30 + name.len() as u64 + body.len() as u64 > 0xffff_fff0 {
            return Err(anyhow!(t_main("mainRecomp.saves.backupTooLarge", None)));
        }
        let method: u16 = if use_deflate { 8 } else { 0 };
        let name_len = u16_field(name.len())?;
        // (`body` is never longer: the check above covers it.)
        let data_len = u32_field(data.len())?;
        let mut local = [0u8; 30];
        local[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
        local[4..6].copy_from_slice(&20u16.to_le_bytes());
        local[6..8].copy_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        local[8..10].copy_from_slice(&method.to_le_bytes());
        local[10..12].copy_from_slice(&time.to_le_bytes());
        local[12..14].copy_from_slice(&date.to_le_bytes());
        local[14..18].copy_from_slice(&crc.to_le_bytes());
        local[18..22].copy_from_slice(&(body.len() as u32).to_le_bytes());
        local[22..26].copy_from_slice(&data_len);
        local[26..28].copy_from_slice(&name_len);
        local[28..30].copy_from_slice(&0u16.to_le_bytes());
        handle.write_all(&local).await?;
        handle.write_all(name).await?;
        handle.write_all(body).await?;
        let mut cen = [0u8; 46];
        cen[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
        cen[4..6].copy_from_slice(&20u16.to_le_bytes());
        cen[6..8].copy_from_slice(&20u16.to_le_bytes());
        cen[8..10].copy_from_slice(&0x0800u16.to_le_bytes());
        cen[10..12].copy_from_slice(&method.to_le_bytes());
        cen[12..14].copy_from_slice(&time.to_le_bytes());
        cen[14..16].copy_from_slice(&date.to_le_bytes());
        cen[16..20].copy_from_slice(&crc.to_le_bytes());
        cen[20..24].copy_from_slice(&(body.len() as u32).to_le_bytes());
        cen[24..28].copy_from_slice(&data_len);
        cen[28..30].copy_from_slice(&name_len);
        cen[42..46].copy_from_slice(&(offset as u32).to_le_bytes());
        central.extend_from_slice(&cen);
        central.extend_from_slice(name);
        offset += local.len() as u64 + name.len() as u64 + body.len() as u64;
    }
    let count = u16_field(entries.len())?;
    let mut end = [0u8; 22];
    end[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    end[8..10].copy_from_slice(&count);
    end[10..12].copy_from_slice(&count);
    end[12..16].copy_from_slice(&(central.len() as u32).to_le_bytes());
    end[16..20].copy_from_slice(&(offset as u32).to_le_bytes());
    handle.write_all(&central).await?;
    handle.write_all(&end).await?;
    handle.flush().await?;
    Ok(())
}

/// Write a zip of `entries` (name '/'-separated → file on disk, or bytes) to `dest` (via a temp file).
pub async fn write_zip(dest: impl AsRef<Path>, entries: &[WriteZipEntry]) -> anyhow::Result<()> {
    let dest = dest.as_ref();
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = with_suffix(dest, &format!(".{}.tmp", random_hex(4)));
    let mut handle = tokio::fs::File::create(&tmp).await?;
    let written = write_zip_entries(&mut handle, entries).await;
    // Closed before it is renamed or removed (Windows refuses both on an open file).
    drop(handle.into_std().await);
    if let Err(err) = written {
        let _ = rm(
            &tmp,
            RmOptions {
                force: true,
                ..Default::default()
            },
        )
        .await;
        return Err(err);
    }
    rename_retry(&tmp, dest).await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// File helpers

async fn delay(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// Rename, retrying a few times: sync and cloud clients and antivirus hold files open for a moment.
async fn rename_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut i: u64 = 0;
    loop {
        match fs_rename(from, to).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                let code = error_code(&err);
                if i >= 4 || !matches!(code, "EPERM" | "EBUSY" | "EACCES") {
                    return Err(err);
                }
                delay(150 * (i + 1)).await;
            }
        }
        i += 1;
    }
}

/// `fs.rm(path, { force: true })`, failures ignored.
async fn rm_quietly(path: &Path) {
    let _ = rm(
        path,
        RmOptions {
            force: true,
            ..Default::default()
        },
    )
    .await;
}

/// Remove `target` (file or folder) only when it is strictly inside `within`; anything else is a bug and fails.
async fn remove_inside(within: &Path, target: &Path) -> anyhow::Result<()> {
    let w = resolve(within);
    let t = resolve(target);
    if normalize_path(&w) == normalize_path(&t) || !is_inside(&w, &t) {
        return Err(anyhow!(
            "Refusing to delete {}: it is not inside {}.",
            t.display(),
            w.display()
        ));
    }
    let mut i: u64 = 0;
    loop {
        let removed = rm(
            &t,
            RmOptions {
                recursive: true,
                force: true,
                ..Default::default()
            },
        )
        .await;
        match removed {
            Ok(()) => return Ok(()),
            Err(err) if i >= 4 => return Err(err.into()),
            Err(_) => delay(150 * (i + 1)).await,
        }
        i += 1;
    }
}

/// Node's `join(systemDrive, 'Windows')`: `C:` + `\Windows` (never the drive-relative `C:Windows`).
fn windows_dir(system_drive: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!(
            "{}\\Windows",
            system_drive.trim_end_matches(['\\', '/'])
        ))
    } else {
        Path::new(system_drive).join("Windows")
    }
}

/// A save root PlayOut may write into and delete from: absolute, not a drive root, and not the user's profile, a
/// known folder (AppData, Documents, Program Files...) or anything above one. saves.rs' is_safe_save_root is stricter
/// (it knows the install folder); this is the last line of defence inside the sync itself.
pub fn is_writable_save_root(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    // (Node's isAbsolute: a root is enough, `\saves` counts on Windows.)
    if !path.has_root() {
        return false;
    }
    let p = resolve(path);
    if p.parent().is_none() {
        return false;
    }
    let f = known_folders();
    let home = crate::util::paths::home_dir();
    let guarded: [PathBuf; 12] = [
        home.clone(),
        f.user_profile.clone(),
        f.app_data.clone(),
        f.local_app_data.clone(),
        f.user_profile.join("AppData"),
        f.user_profile.join("AppData").join("LocalLow"),
        f.user_profile.join("Documents"),
        f.user_profile.join("Saved Games"),
        f.program_data.clone(),
        f.program_files.clone(),
        f.program_files_x86.clone(),
        f.public_dir.clone(),
    ];
    if guarded
        .iter()
        .any(|g| !g.as_os_str().is_empty() && is_inside(&p, g))
    {
        return false;
    }
    // Never Windows itself, the Start Menu / Startup folders, or a dot-folder of the profile (.ssh, .aws, .gnupg).
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let windir = env("SystemRoot")
        .or_else(|| env("windir"))
        .map(PathBuf::from)
        .unwrap_or_else(|| windows_dir(&f.system_drive));
    if is_inside(&windir, &p) {
        return false;
    }
    let p_text = text(&p);
    if SEPARATORS
        .split(&p_text)
        .any(|part| part.eq_ignore_ascii_case("start menu") || part.eq_ignore_ascii_case("startup"))
    {
        return false;
    }
    for h in [&home, &f.user_profile] {
        if h.as_os_str().is_empty() || !is_inside(h, &p) {
            continue;
        }
        // `p.slice(resolve(h).length)`, counted in UTF-16 units as JS does.
        let skip = text(resolve(h)).encode_utf16().count();
        let rest: Vec<u16> = p_text.encode_utf16().skip(skip).collect();
        let rest = String::from_utf16_lossy(&rest);
        let first = SEPARATORS.split(&rest).find(|part| !part.is_empty());
        if first.is_some_and(|part| part.starts_with('.')) {
            return false;
        }
    }
    true
}

/// Whether a file's read-only attribute is set (on Windows: no write bit).
fn read_only(st: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        st.permissions().mode() & 0o200 == 0
    }
    #[cfg(not(unix))]
    {
        st.permissions().readonly()
    }
}

/// `fs.chmod(path, 0o444)` (`read_only`) or `fs.chmod(path, 0o666)`.
async fn chmod(path: &Path, read_only: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if read_only { 0o444 } else { 0o666 };
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await
    }
    #[cfg(not(unix))]
    {
        let mut permissions = tokio::fs::metadata(path).await?.permissions();
        permissions.set_readonly(read_only);
        tokio::fs::set_permissions(path, permissions).await
    }
}

/// `fs.utimes(path, st.atime, st.mtime)`.
async fn copy_times(path: &Path, st: &std::fs::Metadata) -> io::Result<()> {
    let (accessed, modified) = (st.accessed(), st.modified());
    let path = path.to_path_buf();
    crate::main_process::spawn_blocking(move || {
        let file = std::fs::OpenOptions::new().write(true).open(&path)?;
        let mut times = std::fs::FileTimes::new();
        if let Ok(accessed) = accessed {
            times = times.set_accessed(accessed);
        }
        if let Ok(modified) = modified {
            times = times.set_modified(modified);
        }
        file.set_times(times)
    })
    .await
    .unwrap_or_else(|join| Err(io::Error::other(join.to_string())))
}

/// Copy a file via a temp file next to the target, keeping its modification time and its read-only attribute. A
/// read-only target is made writable first: Windows refuses to rename over a read-only file.
async fn copy_file_atomic(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(parent) = to.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = with_suffix(to, &format!(".playout-{}.tmp", random_hex(3)));
    let copied: io::Result<()> = async {
        fs_copy_file(from, &tmp).await?;
        let st = tokio::fs::metadata(from).await?;
        let ro = read_only(&st);
        if ro {
            let _ = chmod(&tmp, false).await;
        }
        let _ = copy_times(&tmp, &st).await;
        if ro {
            let _ = chmod(&tmp, true).await;
        }
        let target = tokio::fs::symlink_metadata(to).await.ok();
        if target.is_some_and(|t| t.is_file() && read_only(&t)) {
            chmod(to, false).await?;
        }
        rename_retry(&tmp, to).await
    }
    .await;
    if copied.is_err() {
        // (A temp file left read-only is made removable first; Node's rm removes it either way.)
        if tokio::fs::symlink_metadata(&tmp).await.is_ok() {
            let _ = chmod(&tmp, false).await;
        }
        rm_quietly(&tmp).await;
    }
    copied
}

async fn prune_backups(dir: &Path, keep: usize) {
    let Ok(names) = read_dir_names(dir).await else {
        return;
    };
    let mut names: Vec<String> = names
        .into_iter()
        .filter(|n| n.to_lowercase().ends_with(".zip"))
        .collect();
    // Names start with the ISO time, so name order is age order.
    js_sort(&mut names);
    let excess = names.len().saturating_sub(keep);
    for n in &names[..excess] {
        let _ = remove_inside(dir, &dir.join(n)).await;
    }
}

fn stamp(d: &DateTime<Utc>) -> String {
    // ISO time with ':' replaced (not allowed in Windows file names), without the milliseconds.
    d.format("%Y-%m-%dT%H-%M-%SZ").to_string()
}

static UNSAFE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]+"#).expect("static regex"));

fn safe_name(s: &str) -> String {
    // (Control characters cannot be in a file name.)
    let name = utf16_slice(&UNSAFE_NAME.replace_all(s, "_"), 60);
    if name.is_empty() {
        "PC".to_string()
    } else {
        name
    }
}

/// The playout-saves.json of a backup zip.
#[derive(Debug, Clone, Serialize)]
struct SavesInfo {
    at: String,
    machine: String,
    hash: Option<String>,
    roots: Vec<String>,
    reason: String,
}

/// Zip a set of save files (as `<root>/<rel>`) plus a playout-saves.json describing them.
async fn zip_saves(dest: &Path, files: &[SaveFile], info: &SavesInfo) -> anyhow::Result<()> {
    let mut entries = vec![WriteZipEntry {
        name: "playout-saves.json".to_string(),
        from: ZipSource::Data(serde_json::to_string_pretty(info)?.into_bytes()),
    }];
    entries.extend(files.iter().map(|f| WriteZipEntry {
        name: format!("{}/{}", f.root, f.rel),
        from: ZipSource::File(PathBuf::from(&f.abs)),
    }));
    write_zip(dest, &entries).await
}

// ---------------------------------------------------------------------------------------------------------------
// Sync

/// `CloudSyncDeps.now`.
pub type NowFn = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Clone)]
pub struct CloudSyncDeps {
    /// The Emulation folder: it must be reachable (a chosen folder on a disconnected drive is waited for, not made).
    pub root_dir: PathBuf,
    /// This recompilation's copy folder, inside `root_dir` (<Emulation>/Recompilations Saves/<name>).
    pub dir: PathBuf,
    /// This PC's name (meta.json, backup names, the conflict prompt).
    pub machine: String,
    /// This PlayOut install's own random id (save_copy/shared.rs machine_id_of), written into meta.json: "this PC's
    /// own copy" is told by it, not by the name, which two PCs can share. Absent: by the name (as older versions did).
    pub machine_id: Option<String>,
    pub log: Logger,
    pub now: Option<NowFn>,
    /// Local backups folder (never inside the Emulation folder): backups of this PC's saves go to
    /// <backups_dir>/<safe id>/, replaced copies from the Emulation folder to <backups_dir>/<safe id>/replaced copies/.
    pub backups_dir: PathBuf,
    /// The save folders as templates (index-aligned with save_paths), recorded in meta.json for other PCs.
    pub templates: Option<Vec<String>>,
    /// The log lines' prefix (default 'recomp saves').
    pub log_tag: Option<String>,
    /// Written into meta.json's `extra` by every upload (what the copy is of; see CloudMeta.extra).
    pub extra_meta: Option<IndexMap<String, String>>,
    /// The save folders are the user's own choice on each PC (PC Saves): copied root i goes into save folder i whenever
    /// both have as many, whatever their templates. Absent: roots are matched by template (recompilations).
    pub roots_by_position: Option<bool>,
}

fn tag(deps: &CloudSyncDeps) -> &str {
    deps.log_tag.as_deref().unwrap_or("recomp saves")
}

fn now_of(deps: &CloudSyncDeps) -> DateTime<Utc> {
    match &deps.now {
        Some(now) => now(),
        None => Utc::now(),
    }
}

/// The Emulation folder cannot be reached.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct CloudUnavailable(String);

struct LocalSide {
    hash: Option<String>,
    files: Vec<SaveFile>,
    #[allow(dead_code)]
    bytes: u64,
    /// The newest file's modification time (ms since the epoch; 0 without files).
    newest: f64,
}

struct CloudSide {
    hash: Option<String>,
    meta: Option<CloudMeta>,
    files: Vec<SaveFile>,
    /// false: a copy is there but cannot be used yet (still syncing, meta.json unreadable or missing).
    intact: bool,
}

struct Sides {
    base: PathBuf,
    /// This PC's save folders and their templates in sync order: the copy's root order when its templates are
    /// this PC's (in any order), else this PC's own order. Local file root indexes refer to this order.
    paths: Vec<PathBuf>,
    templates: Vec<String>,
    /// Whether this PC's save folders are the copy's (false: restoring would put saves in the wrong folders).
    roots_match: bool,
    local: LocalSide,
    cloud: CloudSide,
}

async fn read_sides(save_paths: &[PathBuf], deps: &CloudSyncDeps) -> anyhow::Result<Sides> {
    if !is_dir(&deps.root_dir, 5000).await {
        return Err(CloudUnavailable(t_main(
            "mainRecomp.saves.emulationUnreachable",
            Some(&translate_vars! { "folder" => text(&deps.root_dir) }),
        ))
        .into());
    }
    if normalize_path(&deps.root_dir) == normalize_path(&deps.dir)
        || !is_inside(&deps.root_dir, &deps.dir)
    {
        return Err(anyhow!(
            "{} is not inside the Emulation folder {}.",
            deps.dir.display(),
            deps.root_dir.display()
        ));
    }
    for p in save_paths {
        if !is_writable_save_root(p) {
            return Err(anyhow!(
                "{} is not a folder PlayOut syncs saves from.",
                p.display()
            ));
        }
    }
    let base = resolve(&deps.dir);
    let read = load_cloud_meta(&base).await;
    let meta = read.meta;
    let local_templates: Vec<String> = match &deps.templates {
        Some(templates) if templates.len() == save_paths.len() => templates.clone(),
        _ => save_paths.iter().map(text).collect(),
    };
    let mut order: Vec<usize> = (0..save_paths.len()).collect();
    let mut roots_match = true;
    if let Some(meta) = &meta {
        let by_position =
            deps.roots_by_position == Some(true) && meta.roots.len() == save_paths.len();
        if !by_position {
            match match_save_roots(&meta.roots, &local_templates) {
                Some(matched) => order = matched,
                None => roots_match = false,
            }
        }
    }
    let paths: Vec<PathBuf> = order.iter().map(|j| save_paths[*j].clone()).collect();
    let templates: Vec<String> = order.iter().map(|j| local_templates[*j].clone()).collect();

    let local_files = list_save_files(&paths).await?;
    let bytes: u64 = local_files.iter().map(|f| f.size as u64).sum();
    if bytes > MAX_SYNC_BYTES {
        return Err(anyhow!(t_main(
            "mainRecomp.saves.tooLarge",
            Some(&translate_vars! {
                "size" => (bytes as f64 / 1_048_576.0).round(),
                "max" => MAX_SYNC_BYTES / 1_048_576,
            }),
        )));
    }
    let local = hash_saves(&paths).await?;
    let cloud_files: Vec<SaveFile>;
    let mut cloud_hash: Option<String> = None;
    let mut intact = true;
    if let Some(meta) = &meta {
        let roots: Vec<PathBuf> = (0..meta.roots.len())
            .map(|i| base.join("current").join(i.to_string()))
            .collect();
        cloud_files = list_save_files(&roots).await?;
        let computed = hash_saves(&roots).await?.hash;
        // The Emulation folder sync (or a cloud app) may have delivered meta.json before the files, or the other way
        // round: not usable yet.
        intact = computed.as_deref() == Some(meta.hash.as_str());
        cloud_hash = Some(meta.hash.clone());
    } else {
        // No usable meta.json. An unreadable one, or files in current/ without one (the files arrived first, or
        // meta.json is still an online-only placeholder), is a copy that is not usable yet — never an empty copy an
        // upload may replace.
        cloud_files = list_save_files(&current_roots(&base).await?).await?;
        if read.state == MetaState::Unreadable || !cloud_files.is_empty() {
            intact = false;
        }
    }
    let newest = local_files
        .iter()
        .map(|f| f.mtime_ms as f64)
        .fold(0.0_f64, f64::max);
    Ok(Sides {
        base,
        paths,
        templates,
        roots_match,
        local: LocalSide {
            hash: local.hash,
            files: local_files,
            bytes,
            newest,
        },
        cloud: CloudSide {
            hash: cloud_hash,
            meta,
            files: cloud_files,
            intact,
        },
    })
}

/// read_sides, after finishing or undoing this PC's own interrupted upload when the copy is not whole. `finished`: the
/// hash of the upload finished (these saves were this PC's when it copied them: what it last synced with).
async fn read_sides_recovered(
    entry_id: &str,
    save_paths: &[PathBuf],
    deps: &CloudSyncDeps,
) -> anyhow::Result<(Sides, Option<String>)> {
    let sides = read_sides(save_paths, deps).await?;
    if sides.cloud.intact {
        return Ok((sides, None));
    }
    let recovered = match recover_own_upload(entry_id, &sides.base, deps).await {
        Ok(recovered) => recovered,
        Err(err) => {
            deps.log.warn_with(
                format!(
                    "{}: {entry_id} this PC's interrupted copy could not be recovered",
                    tag(deps)
                ),
                format!("{err:#}"),
            );
            None
        }
    };
    let Some(recovered) = recovered else {
        return Ok((sides, None));
    };
    Ok((read_sides(save_paths, deps).await?, recovered.finished))
}

/// Back up this PC's saves into <backups_dir>/<safe id>/<ISO> <reason>.zip (10 kept).
async fn backup_local(
    entry_id: &str,
    sides: &Sides,
    deps: &CloudSyncDeps,
    reason: &str,
) -> anyhow::Result<()> {
    if sides.local.files.is_empty() {
        return Ok(());
    }
    let now = now_of(deps);
    let dir = deps.backups_dir.join(cloud_save_key(entry_id));
    zip_saves(
        &dir.join(format!("{} {}.zip", stamp(&now), safe_name(reason))),
        &sides.local.files,
        &SavesInfo {
            at: to_iso_string(&now),
            machine: deps.machine.clone(),
            hash: sides.local.hash.clone(),
            roots: sides.templates.clone(),
            reason: reason.to_string(),
        },
    )
    .await?;
    prune_backups(&dir, KEEP_LOCAL_BACKUPS).await;
    Ok(())
}

/// Back up the Emulation folder's current copy into <backups_dir>/<safe id>/replaced copies/<ISO> <machine>.zip (10
/// kept) on this PC — also when its meta.json is missing or unreadable (then named after the time of the backup and
/// "unknown PC"). Not in the Emulation folder: backups there would be synced to every PC.
async fn backup_cloud(entry_id: &str, sides: &Sides, deps: &CloudSyncDeps) -> anyhow::Result<()> {
    if sides.cloud.files.is_empty() {
        return Ok(());
    }
    let meta = sides.cloud.meta.as_ref();
    let now = now_of(deps);
    let dir = deps
        .backups_dir
        .join(cloud_save_key(entry_id))
        .join("replaced copies");
    // (An `at` that is no date: the time of the backup.)
    let when = meta.and_then(|m| js_date_parse(&m.at)).unwrap_or(now);
    let machine = meta.map_or("unknown PC", |m| m.machine.as_str());
    zip_saves(
        &dir.join(format!("{} {}.zip", stamp(&when), safe_name(machine))),
        &sides.cloud.files,
        &SavesInfo {
            at: meta.map_or_else(|| to_iso_string(&now), |m| m.at.clone()),
            machine: machine.to_string(),
            hash: meta.map(|m| m.hash.clone()),
            roots: meta.map(|m| m.roots.clone()).unwrap_or_default(),
            reason: if meta.is_some() {
                "replaced".to_string()
            } else {
                "replaced (its meta.json was missing or unreadable)".to_string()
            },
        },
    )
    .await?;
    prune_backups(&dir, KEEP_CLOUD_BACKUPS).await;
    Ok(())
}

async fn path_exists(p: &Path) -> io::Result<bool> {
    match tokio::fs::symlink_metadata(p).await {
        Ok(_) => Ok(true),
        Err(err) if error_code(&err) == "ENOENT" => Ok(false),
        Err(err) => Err(err),
    }
}

/// `inProgress`'s `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InProgress {
    New,
    Old,
}

/// A name for work in progress in the copy folder that the Emulation folder sync leaves out (".playout-new/-old").
fn in_progress(name: &str, kind: InProgress) -> String {
    let kind = match kind {
        InProgress::New => "new",
        InProgress::Old => "old",
    };
    format!("{name}.{}.playout-{kind}", random_hex(4))
}

/// Adopt the copy an older PlayOut kept in the cloud folder (`old_base` = <cloud_dir>/PlayOut Recomp Saves/<key>): when
/// `new_base` (<Emulation>/Recompilations Saves/<name>) has no copy yet and the old one is whole (meta.json readable
/// and its hash matching current/), its current/ and meta.json are copied over. The old copy is never changed. Returns
/// whether a copy was adopted; never fails (a cloud folder that cannot be reached adopts nothing).
pub async fn adopt_old_copy(
    old_base: impl AsRef<Path>,
    new_base: impl AsRef<Path>,
    log: &Logger,
) -> bool {
    let (old_base, new_base) = (old_base.as_ref(), new_base.as_ref());
    match adopt_old_copy_inner(old_base, new_base).await {
        Ok(true) => {
            log.info(format!(
                "recomp saves: adopted the copy in {} into {}",
                old_base.display(),
                new_base.display()
            ));
            true
        }
        Ok(false) => false,
        Err(err) => {
            log.warn_with(
                format!(
                    "recomp saves: the old copy in {} could not be adopted",
                    old_base.display()
                ),
                format!("{err:#}"),
            );
            false
        }
    }
}

async fn adopt_old_copy_inner(old_base: &Path, new_base: &Path) -> anyhow::Result<bool> {
    if normalize_path(resolve(old_base)) == normalize_path(resolve(new_base)) {
        return Ok(false);
    }
    if path_exists(&new_base.join("meta.json")).await?
        || path_exists(&new_base.join("current")).await?
    {
        return Ok(false);
    }
    if !is_dir(old_base, 3000).await {
        return Ok(false);
    }
    let read = load_cloud_meta(old_base).await;
    let Some(meta) = read.meta else {
        return Ok(false);
    };
    let roots: Vec<PathBuf> = (0..meta.roots.len())
        .map(|i| old_base.join("current").join(i.to_string()))
        .collect();
    if hash_saves(&roots).await?.hash.as_deref() != Some(meta.hash.as_str()) {
        return Ok(false);
    }
    let files = list_save_files(&roots).await?;
    tokio::fs::create_dir_all(new_base).await?;
    let tmp = new_base.join(in_progress("current", InProgress::New));
    let meta_tmp = new_base.join(in_progress("meta.json", InProgress::New));
    let mut placed = false;
    let adopted: anyhow::Result<()> = async {
        for f in &files {
            copy_file_atomic(
                Path::new(&f.abs),
                &join_rel(&tmp.join(f.root.to_string()), &f.rel),
            )
            .await?;
        }
        for i in 0..roots.len() {
            tokio::fs::create_dir_all(tmp.join(i.to_string())).await?;
        }
        let copied: Vec<PathBuf> = (0..roots.len()).map(|i| tmp.join(i.to_string())).collect();
        if hash_saves(&copied).await?.hash.as_deref() != Some(meta.hash.as_str()) {
            return Err(anyhow!("the old copy changed while it was being copied"));
        }
        tokio::fs::write(&meta_tmp, serde_json::to_string_pretty(&meta)?).await?;
        rename_retry(&tmp, &new_base.join("current")).await?;
        placed = true;
        rename_retry(&meta_tmp, &new_base.join("meta.json")).await?;
        Ok(())
    }
    .await;
    if let Err(err) = adopted {
        // Nothing half-adopted stays: a current/ without its meta.json would read as a copy still arriving.
        if placed {
            let _ = remove_inside(new_base, &new_base.join("current")).await;
        }
        let _ = remove_inside(new_base, &tmp).await;
        let _ = remove_inside(new_base, &meta_tmp).await;
        return Err(err);
    }
    Ok(true)
}

/// Whether this PC wrote the copy `meta` describes: by install id when both have one, else by the PC's name.
pub fn is_own_copy(meta: &CloudMeta, deps: &CloudSyncDeps) -> bool {
    let filled = |id: &Option<String>| {
        id.as_deref()
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    };
    match (filled(&deps.machine_id), filled(&meta.machine_id)) {
        (Some(ours), Some(theirs)) => theirs == ours,
        _ => meta.machine == deps.machine,
    }
}

/// A pending meta.json an upload writes before it swaps current/ (renamed into place once the swap is done).
static PENDING_META: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^meta\.json\.[0-9a-f]{8}\.playout-new$").expect("static regex")
});
/// The previous current/ an upload set aside while it swapped the new one in.
static SET_ASIDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^current\.[0-9a-f]{8}\.playout-old$").expect("static regex"));
/// Any work in progress an upload leaves in the copy folder.
static LEFTOVER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.playout-(new|old)$").expect("static regex"));

/// What recover_own_upload did: `finished` the hash of the upload it finished (None: it undid one).
struct Recovered {
    finished: Option<String>,
}

/// The saves hash of a copy's `count` roots under `dir` (<dir>/0, <dir>/1...).
async fn roots_hash(dir: &Path, count: usize) -> anyhow::Result<Option<String>> {
    let roots: Vec<PathBuf> = (0..count).map(|i| dir.join(i.to_string())).collect();
    Ok(hash_saves(&roots).await?.hash)
}

/// Remove the work in progress earlier uploads left in the copy folder (the copy itself is whole again).
async fn remove_leftovers(base: &Path, deps: &CloudSyncDeps) {
    let names = read_dir_names(base).await.unwrap_or_default();
    for n in names.iter().filter(|n| LEFTOVER.is_match(n)) {
        let left = base.join(n);
        if let Err(err) = remove_inside(base, &left).await {
            deps.log.warn_with(
                format!(
                    "{}: left over in the copy folder: {}",
                    tag(deps),
                    left.display()
                ),
                format!("{err:#}"),
            );
        }
    }
}

/// Finish or undo this PC's own upload that was cut off between swapping current/ and writing meta.json (PlayOut
/// closed, the PC lost power, or a sync client or antivirus held meta.json): current/ then holds the new saves while
/// meta.json still names the previous ones, which every PC reads as a copy still arriving, for good.
/// - A pending meta.json this PC wrote whose hash is current/'s is put in place (the upload is finished).
/// - Else, with meta.json this PC's and current/ not matching it, the previous current/ this PC set aside is put back
///   when it matches meta.json (the upload is undone; what current/ held is backed up first).
///
/// Set-aside folders and pending meta.json files exist only on the PC that made them (the Emulation folder sync leaves
/// them out). Returns what was done (None: nothing), with the hash of an upload it finished.
async fn recover_own_upload(
    entry_id: &str,
    base: &Path,
    deps: &CloudSyncDeps,
) -> anyhow::Result<Option<Recovered>> {
    let Ok(mut names) = read_dir_names(base).await else {
        return Ok(None);
    };
    js_sort(&mut names);
    let current = base.join("current");
    for n in names.iter().filter(|n| PENDING_META.is_match(n)) {
        let Some(pending) = load_meta_file(&base.join(n)).await.meta else {
            continue;
        };
        if !is_own_copy(&pending, deps) {
            continue;
        }
        if roots_hash(&current, pending.roots.len()).await?.as_deref()
            != Some(pending.hash.as_str())
        {
            continue;
        }
        rename_retry(&base.join(n), &base.join("meta.json")).await?;
        deps.log.info(format!(
            "{}: {entry_id} finished this PC's interrupted copy in {}",
            tag(deps),
            base.display()
        ));
        remove_leftovers(base, deps).await;
        return Ok(Some(Recovered {
            finished: Some(pending.hash),
        }));
    }
    let Some(meta) = load_cloud_meta(base).await.meta else {
        return Ok(None);
    };
    if !is_own_copy(&meta, deps) {
        return Ok(None);
    }
    let count = meta.roots.len();
    if roots_hash(&current, count).await?.as_deref() == Some(meta.hash.as_str()) {
        return Ok(None);
    }
    for n in names.iter().filter(|n| SET_ASIDE.is_match(n)) {
        let old = base.join(n);
        if roots_hash(&old, count).await?.as_deref() != Some(meta.hash.as_str()) {
            continue;
        }
        if path_exists(&current).await? {
            let files = list_save_files(&current_roots(base).await?).await?;
            if !files.is_empty() {
                let now = now_of(deps);
                let dir = deps
                    .backups_dir
                    .join(cloud_save_key(entry_id))
                    .join("replaced copies");
                zip_saves(
                    &dir.join(format!("{} unfinished copy.zip", stamp(&now))),
                    &files,
                    &SavesInfo {
                        at: to_iso_string(&now),
                        machine: deps.machine.clone(),
                        hash: None,
                        roots: meta.roots.clone(),
                        reason: "an unfinished copy, taken out".to_string(),
                    },
                )
                .await?;
                prune_backups(&dir, KEEP_CLOUD_BACKUPS).await;
            }
            rename_retry(
                &current,
                &base.join(in_progress("current.failed", InProgress::Old)),
            )
            .await?;
        }
        rename_retry(&old, &current).await?;
        deps.log.info(format!(
            "{}: {entry_id} undid this PC's interrupted copy in {}",
            tag(deps),
            base.display()
        ));
        remove_leftovers(base, deps).await;
        return Ok(Some(Recovered { finished: None }));
    }
    Ok(None)
}

/// The history an upload records: `replaced` is the copy hash the uploader knowingly replaces (the copy it last synced
/// with, or the one the user chose to overwrite); None when it replaces no copy it knows of.
fn next_history(sides: &Sides, replaced: Option<&str>) -> Vec<String> {
    let Some(replaced) = replaced else {
        return Vec::new();
    };
    let mut history = vec![replaced.to_string()];
    if let Some(meta) = sides.cloud.meta.as_ref().filter(|m| m.hash == replaced) {
        history.extend(meta.history.clone().unwrap_or_default());
    }
    history
}

/// Copy this PC's saves to the Emulation folder: a fresh copy in a temp folder, the current copy backed up (unless it
/// is these very saves), a pending meta.json written, current/ swapped in, then the pending meta.json renamed into
/// place. A failure part way puts the previous copy back, so current/ and meta.json agree again; when even that fails
/// (or PlayOut stops part way), the pending meta.json and the set-aside copy stay for recover_own_upload.
async fn upload(
    entry_id: &str,
    sides: &Sides,
    deps: &CloudSyncDeps,
    history: Vec<String>,
) -> anyhow::Result<Option<String>> {
    let now = now_of(deps);
    let base = &sides.base;
    let paths = &sides.paths;
    tokio::fs::create_dir_all(base).await?;
    let tmp = base.join(in_progress("current", InProgress::New));
    let current = base.join("current");
    let old = base.join(in_progress("current", InProgress::Old));
    let meta_tmp = base.join(in_progress("meta.json", InProgress::New));
    let mut moved_old = false;
    let mut swapped = false;
    let uploaded: anyhow::Result<()> = async {
        for f in &sides.local.files {
            copy_file_atomic(
                Path::new(&f.abs),
                &join_rel(&tmp.join(f.root.to_string()), &f.rel),
            )
            .await?;
        }
        for i in 0..paths.len() {
            tokio::fs::create_dir_all(tmp.join(i.to_string())).await?;
        }
        // The copy must be what was hashed (a save written meanwhile would make the copy inconsistent).
        let copied_roots: Vec<PathBuf> =
            (0..paths.len()).map(|i| tmp.join(i.to_string())).collect();
        let copied = hash_saves(&copied_roots).await?;
        if copied.hash != sides.local.hash {
            return Err(anyhow!(t_main(
                "mainRecomp.saves.changedWhileCopying",
                None
            )));
        }
        // Whatever is replaced is kept first (a backup failure stops the upload: nothing is replaced unsaved).
        if sides.cloud.hash != sides.local.hash {
            backup_cloud(entry_id, sides, deps).await?;
        }
        let local_hash = sides.local.hash.as_deref();
        let mut kept_history: Vec<String> = history
            .iter()
            .filter(|h| Some(h.as_str()) != local_hash)
            .cloned()
            .collect();
        kept_history.truncate(MAX_COPY_HISTORY);
        let meta = CloudMeta {
            hash: sides.local.hash.clone().unwrap_or_default(),
            at: to_iso_string(&now),
            machine: deps.machine.clone(),
            machine_id: deps.machine_id.clone().filter(|id| !id.is_empty()),
            roots: sides.templates.clone(),
            history: Some(kept_history),
            extra: deps.extra_meta.clone(),
        };
        // Written before the swap: should PlayOut stop between the swap and meta.json, it finishes the copy later.
        tokio::fs::write(&meta_tmp, serde_json::to_string_pretty(&meta)?).await?;
        match rename_retry(&current, &old).await {
            Ok(()) => moved_old = true,
            Err(err) if error_code(&err) == "ENOENT" => {}
            Err(err) => return Err(err.into()),
        }
        rename_retry(&tmp, &current).await?;
        swapped = true;
        rename_retry(&meta_tmp, &base.join("meta.json")).await?;
        swapped = false;
        Ok(())
    }
    .await;
    if let Err(err) = uploaded {
        let mut new_in_place = swapped;
        if swapped {
            // meta.json still describes the previous copy: take the new one out again.
            let discard = base.join(in_progress("current.failed", InProgress::Old));
            match rename_retry(&current, &discard).await {
                Ok(()) => {
                    new_in_place = false;
                    let _ = remove_inside(base, &discard).await;
                }
                Err(e) => deps.log.warn_with(
                    format!("{}: the new copy could not be taken out again", tag(deps)),
                    e,
                ),
            }
        }
        if moved_old && !path_exists(&current).await.unwrap_or(true) {
            if let Err(e) = rename_retry(&old, &current).await {
                deps.log.warn_with(
                    format!(
                        "{}: the previous copy could not be put back from {}",
                        tag(deps),
                        old.display()
                    ),
                    e,
                );
            }
        }
        // The new copy still in place: its pending meta.json stays, and the next copy finishes it
        // (recover_own_upload).
        if !new_in_place {
            rm_quietly(&meta_tmp).await;
        }
        let _ = remove_inside(base, &tmp).await;
        return Err(err);
    }
    if moved_old {
        if let Err(err) = remove_inside(base, &old).await {
            deps.log.warn_with(
                format!("{}: old copy left {}", tag(deps), old.display()),
                format!("{err:#}"),
            );
        }
    }
    remove_leftovers(base, deps).await;
    Ok(sides.local.hash.clone())
}

/// Whether the copy may be copied back into this PC's save folders: copied root i goes into the local folder with the
/// same template (sides.paths is in the copy's order); different folders are refused.
fn check_restorable(sides: &Sides) -> anyhow::Result<()> {
    let Some(meta) = &sides.cloud.meta else {
        return Ok(());
    };
    if !sides.roots_match || meta.roots.len() != sides.paths.len() {
        let none = t_main("mainRecomp.saves.noFolders", None);
        let or_none = |list: String| if list.is_empty() { none.clone() } else { list };
        return Err(anyhow!(t_main(
            "mainRecomp.saves.foldersDiffer",
            Some(&translate_vars! {
                "copy" => or_none(meta.roots.join(", ")),
                "here" => or_none(sides.templates.join(", ")),
            }),
        )));
    }
    Ok(())
}

/// One change a restore made: the file, the folder it may be deleted from, and where its old content is kept.
struct RestoreChange {
    target: PathBuf,
    within: PathBuf,
    kept: Option<PathBuf>,
}

/// Before `target` is replaced or deleted: its content is copied aside into `stash`, and the change recorded.
async fn keep_aside(
    done: &mut Vec<RestoreChange>,
    stash: &Path,
    target: &Path,
    within: &Path,
) -> anyhow::Result<()> {
    let kept = if path_exists(target).await? {
        Some(stash.join(done.len().to_string()))
    } else {
        None
    };
    if let Some(kept) = &kept {
        copy_file_atomic(target, kept).await?;
    }
    done.push(RestoreChange {
        target: target.to_path_buf(),
        within: within.to_path_buf(),
        kept,
    });
    Ok(())
}

/// Make this PC's save folders hold exactly the copy: its files written (each via a temp file), local files the copy
/// does not have deleted — only files the save listing reports, inside their root.
///
/// restore, all or nothing: every file it replaces or deletes is first copied aside (into this recompilation's local
/// backups folder, never the Emulation folder), and a failure part way puts them back and takes out the files it
/// added, so this PC never keeps a mix of its saves and the copy's.
async fn restore(
    entry_id: &str,
    sides: &Sides,
    deps: &CloudSyncDeps,
) -> anyhow::Result<Option<String>> {
    let Some(meta) = &sides.cloud.meta else {
        return Ok(None);
    };
    check_restorable(sides)?;
    let backups = deps.backups_dir.join(cloud_save_key(entry_id));
    let stash = backups.join(in_progress("restore", InProgress::Old));
    // Each change made, in order.
    let mut done: Vec<RestoreChange> = Vec::new();
    match restore_files(sides, meta, &stash, &mut done).await {
        Ok(hash) => {
            let _ = remove_inside(&backups, &stash).await;
            Ok(hash)
        }
        Err(err) => {
            let mut whole = true;
            for d in done.iter().rev() {
                let undone = match &d.kept {
                    Some(kept) => copy_file_atomic(kept, &d.target)
                        .await
                        .map_err(anyhow::Error::from),
                    None => remove_inside(&d.within, &d.target).await,
                };
                if let Err(e) = undone {
                    whole = false;
                    deps.log.warn_with(
                        format!(
                            "{}: {entry_id} could not put {} back",
                            tag(deps),
                            d.target.display()
                        ),
                        format!("{e:#}"),
                    );
                }
            }
            if whole {
                let _ = remove_inside(&backups, &stash).await;
            } else {
                deps.log.warn(format!(
                    "{}: {entry_id} this PC's saves before the restore are kept in {}",
                    tag(deps),
                    stash.display()
                ));
            }
            Err(err)
        }
    }
}

async fn restore_files(
    sides: &Sides,
    meta: &CloudMeta,
    stash: &Path,
    done: &mut Vec<RestoreChange>,
) -> anyhow::Result<Option<String>> {
    let save_paths = &sides.paths;
    let parent_of = |root: &Path| {
        root.parent()
            .map_or_else(|| root.to_path_buf(), Path::to_path_buf)
    };
    // A root that is a single file (the copy keeps it as current/<i>/<its name>): a file here, or — when missing
    // here — a copied root holding just one file of that name.
    let mut file_root: Vec<bool> = Vec::with_capacity(save_paths.len());
    for (i, save_path) in save_paths.iter().enumerate() {
        let single = match tokio::fs::metadata(save_path).await {
            Ok(st) => st.is_file(),
            Err(_) => {
                let mut in_cloud = sides.cloud.files.iter().filter(|f| f.root as usize == i);
                let name = save_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                match (in_cloud.next(), in_cloud.next()) {
                    (Some(only), None) => only.rel.to_lowercase() == name,
                    _ => false,
                }
            }
        };
        file_root.push(single);
    }
    let mut want: HashSet<String> = HashSet::new();
    for f in &sides.cloud.files {
        let index = f.root as usize;
        let Some(root) = save_paths.get(index) else {
            continue;
        };
        let target = if file_root[index] {
            root.clone()
        } else {
            join_rel(root, &f.rel)
        };
        if !is_inside(root, &target) {
            return Err(anyhow!(
                "Refusing to write {} outside {}.",
                target.display(),
                root.display()
            ));
        }
        want.insert(normalize_path(&target));
        let within = if file_root[index] {
            parent_of(root)
        } else {
            root.clone()
        };
        keep_aside(done, stash, &target, &within).await?;
        copy_file_atomic(Path::new(&f.abs), &target).await?;
    }
    for f in &sides.local.files {
        let abs = Path::new(&f.abs);
        if want.contains(&normalize_path(abs)) {
            continue;
        }
        let Some(root) = save_paths.get(f.root as usize) else {
            continue;
        };
        // A single-file root the copy does not have: only its parent may hold it, delete just that file.
        let within = if normalize_path(root) == normalize_path(abs) {
            parent_of(root)
        } else {
            root.clone()
        };
        keep_aside(done, stash, abs, &within).await?;
        remove_inside(&within, abs).await?;
    }
    let after = hash_saves(save_paths).await?;
    if after.hash.as_deref() != Some(meta.hash.as_str()) {
        return Err(anyhow!(t_main("mainRecomp.saves.copyMismatch", None)));
    }
    Ok(after.hash)
}

fn synced(state: &RecompCloudState, hash: Option<String>, now: &DateTime<Utc>) -> RecompCloudState {
    RecompCloudState {
        synced_hash: hash.clone(),
        local_hash: hash,
        synced_at: Some(to_iso_string(now)),
        pending: false,
        error: None,
        conflict: None,
        // Both sides are the same again: a "Start fresh" answered before is done with.
        fresh_start: None,
        ..state.clone()
    }
}

/// `local_hash`: `None` keeps the state's (the TS `undefined`), `Some(hash)` sets it.
fn failed(
    state: &RecompCloudState,
    err: &anyhow::Error,
    local_hash: Option<Option<String>>,
) -> RecompCloudState {
    RecompCloudState {
        local_hash: match local_hash {
            Some(hash) => hash,
            None => state.local_hash.clone(),
        },
        pending: true,
        error: Some(err.to_string()),
        ..state.clone()
    }
}

/// When a sync runs (the TS `'before-play' | 'after-play' | 'manual'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SyncDirection {
    #[serde(rename = "before-play")]
    BeforePlay,
    #[serde(rename = "after-play")]
    AfterPlay,
    #[serde(rename = "manual")]
    Manual,
}

impl SyncDirection {
    pub fn as_str(&self) -> &'static str {
        match self {
            SyncDirection::BeforePlay => "before-play",
            SyncDirection::AfterPlay => "after-play",
            SyncDirection::Manual => "manual",
        }
    }
}

impl fmt::Display for SyncDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SyncDirection {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "before-play" => Ok(SyncDirection::BeforePlay),
            "after-play" => Ok(SyncDirection::AfterPlay),
            "manual" => Ok(SyncDirection::Manual),
            other => Err(anyhow!("unknown sync direction: {other}")),
        }
    }
}

/// Bring this recompilation's saves and its copy in the Emulation folder in step (see the file comment for the rule).
/// Never fails: a problem (the Emulation folder's drive offline, a locked file) comes back as `pending` + `error`, and
/// playing goes on.
/// `save_paths` are real folders (expanded templates), index-aligned with `deps.templates`.
pub async fn sync_saves(
    entry_id: &str,
    save_paths: &[PathBuf],
    state: &RecompCloudState,
    deps: &CloudSyncDeps,
    direction: SyncDirection,
) -> RecompCloudState {
    if !state.enabled {
        return state.clone();
    }
    let now = now_of(deps);
    if save_paths.is_empty() {
        return RecompCloudState {
            pending: false,
            error: Some(t_main("mainRecomp.saves.unknownLocationShort", None)),
            ..state.clone()
        };
    }
    let (sides, finished) = match read_sides_recovered(entry_id, save_paths, deps).await {
        Ok(read) => read,
        Err(err) => {
            deps.log.warn_with(
                format!("{}: {entry_id} ({direction}) cannot sync:", tag(deps)),
                format!("{err:#}"),
            );
            return failed(state, &err, None);
        }
    };
    // An upload of this PC's finished just now: what this PC last synced with, as if it had not been cut off.
    let mut state = state.clone();
    if let Some(finished) = finished.filter(|hash| !hash.is_empty()) {
        state.synced_hash = Some(finished);
    }
    match sync_sides(entry_id, &sides, &state, deps, direction, &now).await {
        Ok(next) => next,
        Err(err) => {
            deps.log.warn_with(
                format!("{}: {entry_id} ({direction}) sync failed:", tag(deps)),
                format!("{err:#}"),
            );
            failed(&state, &err, Some(sides.local.hash.clone()))
        }
    }
}

/// The three-way rule, once both sides are read.
async fn sync_sides(
    entry_id: &str,
    sides: &Sides,
    state: &RecompCloudState,
    deps: &CloudSyncDeps,
    direction: SyncDirection,
    now: &DateTime<Utc>,
) -> anyhow::Result<RecompCloudState> {
    let l = sides.local.hash.clone();
    let c = sides.cloud.hash.clone();
    let s = state.synced_hash.clone();
    let meta = sides.cloud.meta.as_ref();
    let settled = |local_hash: Option<String>| RecompCloudState {
        local_hash,
        pending: false,
        error: None,
        conflict: None,
        ..state.clone()
    };
    if !sides.cloud.intact {
        // Our own interrupted upload, with the local saves unchanged since: write it again. Anyone else's: wait.
        if let Some(meta) = meta {
            if is_own_copy(meta, deps) && l.is_some() && l == s {
                // This PC's own copy keeps its history (or, when its meta.json is behind these saves, replaces it).
                let history = if Some(meta.hash.as_str()) == l.as_deref() {
                    meta.history.clone().unwrap_or_default()
                } else {
                    next_history(sides, Some(&meta.hash))
                };
                upload(entry_id, sides, deps, history).await?;
                return Ok(synced(state, l, now));
            }
        }
        let message = if meta.is_some() {
            t_main("mainRecomp.saves.stillArriving", None)
        } else {
            t_main("mainRecomp.saves.stillArrivingMeta", None)
        };
        return Ok(failed(state, &anyhow!(message), Some(l)));
    }
    if c == l {
        return Ok(match l {
            None => settled(None),
            Some(_) => synced(state, l, now),
        });
    }
    if c.is_none() {
        deps.log.info(format!(
            "{}: {entry_id} copying to the Emulation folder ({direction}, no copy there)",
            tag(deps)
        ));
        return Ok(synced(
            state,
            upload(entry_id, sides, deps, Vec::new()).await?,
            now,
        ));
    }
    let cloud_at = || meta.map_or_else(|| to_iso_string(now), |m| m.at.clone());
    let cloud_device = || meta.map_or_else(|| "another PC".to_string(), |m| m.machine.clone());
    if l.is_none() {
        if s.is_some() {
            // The player chose "Start fresh": no saves here is what they asked for, and the copy waits for this PC's
            // next saves (the upload after play replaces it, backed up first). A copy that moved on since asks again.
            if state.fresh_start == Some(true) && c == s {
                return Ok(settled(None));
            }
            // This PC synced the game before and its saves are gone (deleted, or the game reset them): never copied
            // back silently, the player is asked (Restore from the Emulation folder / Start fresh).
            deps.log.info(format!(
                "{}: {entry_id} saves gone from this PC, asking ({direction})",
                tag(deps)
            ));
            return Ok(RecompCloudState {
                local_hash: None,
                pending: false,
                error: None,
                conflict: Some(RecompCloudConflict {
                    local_at: to_iso_string(now),
                    cloud_at: cloud_at(),
                    cloud_device: cloud_device(),
                    gone: Some(true),
                }),
                ..state.clone()
            });
        }
        // Never synced here: a first-time setup on this PC takes the copy.
        deps.log.info(format!(
            "{}: {entry_id} copying back from the Emulation folder ({direction}, nothing here)",
            tag(deps)
        ));
        return Ok(synced(state, restore(entry_id, sides, deps).await?, now));
    }
    // "The saves are gone" still unanswered while saves came back (a paired PC's stream started the game meanwhile):
    // neither side is taken over the other, the player picks between both.
    let unanswered = state.conflict.as_ref().and_then(|c| c.gone) == Some(true);
    // Only a copy that moved on from this PC's last sync is taken (its history reaches S). One that did not is a
    // conflict although this PC's saves did not change: two PCs uploaded from the same saves and the Emulation folder
    // sync kept the other's copy.
    let history = meta.and_then(|m| m.history.as_ref());
    let reaches_last_sync = match (history, s.as_ref()) {
        (None, _) => true,
        (Some(history), Some(s)) => history.contains(s),
        (Some(_), None) => false,
    };
    if !unanswered && l == s && c != s && reaches_last_sync {
        deps.log.info(format!(
            "{}: {entry_id} copy newer ({}), copying back ({direction})",
            tag(deps),
            meta.map_or("undefined", |m| m.machine.as_str())
        ));
        check_restorable(sides)?;
        backup_local(entry_id, sides, deps, "before restore").await?;
        return Ok(synced(state, restore(entry_id, sides, deps).await?, now));
    }
    if !unanswered && c == s && l != s {
        deps.log.info(format!(
            "{}: {entry_id} local newer, copying to the Emulation folder ({direction})",
            tag(deps)
        ));
        let history = next_history(sides, c.as_deref());
        return Ok(synced(
            state,
            upload(entry_id, sides, deps, history).await?,
            now,
        ));
    }
    // Both changed since the last sync (or never synced and different): the user decides.
    deps.log
        .info(format!("{}: {entry_id} conflict ({direction})", tag(deps)));
    let local_at = if sides.local.newest != 0.0 && !sides.local.newest.is_nan() {
        DateTime::<Utc>::from_timestamp_millis(sides.local.newest as i64).unwrap_or(*now)
    } else {
        *now
    };
    Ok(RecompCloudState {
        local_hash: l,
        pending: false,
        error: None,
        conflict: Some(RecompCloudConflict {
            local_at: to_iso_string(&local_at),
            cloud_at: cloud_at(),
            cloud_device: cloud_device(),
            gone: None,
        }),
        ..state.clone()
    })
}

/// An answer to a save conflict: 'local' keeps this PC's saves, 'cloud' the Emulation folder's copy (Restore, when the
/// saves are gone), 'fresh' starts fresh (only to "the saves are gone from this PC").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SaveConflictAnswer {
    #[serde(rename = "local")]
    Local,
    #[serde(rename = "cloud")]
    Cloud,
    #[serde(rename = "fresh")]
    Fresh,
}

impl SaveConflictAnswer {
    pub fn as_str(&self) -> &'static str {
        match self {
            SaveConflictAnswer::Local => "local",
            SaveConflictAnswer::Cloud => "cloud",
            SaveConflictAnswer::Fresh => "fresh",
        }
    }
}

impl fmt::Display for SaveConflictAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SaveConflictAnswer {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "local" => Ok(SaveConflictAnswer::Local),
            "cloud" => Ok(SaveConflictAnswer::Cloud),
            "fresh" => Ok(SaveConflictAnswer::Fresh),
            other => Err(anyhow!("unknown save conflict answer: {other}")),
        }
    }
}

/// Start fresh was pressed on a question that no longer stands (the saves came back): nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct FreshChangedError {
    message: String,
}

impl FreshChangedError {
    pub fn new() -> Self {
        FreshChangedError {
            message: t_main("mainRecomp.saves.freshChanged", None),
        }
    }
}

impl Default for FreshChangedError {
    fn default() -> Self {
        Self::new()
    }
}

/// The user's answer to a conflict: keep this PC's saves (the Emulation folder's copy is backed up on this PC, then
/// replaced) or the copy's (this PC's saves are backed up, then replaced). Never fails, except with FreshChangedError
/// (the state is left as it was: the caller reads the question again).
/// To "the saves are gone from this PC" (conflict.gone): 'cloud' restores them from the copy, 'fresh' starts fresh —
/// the game starts with no saves, nothing is deleted, and this PC's next saves count as newer than the copy (the upload
/// after play replaces it, backed up into "replaced copies" first).
pub async fn resolve_conflict(
    entry_id: &str,
    save_paths: &[PathBuf],
    state: &RecompCloudState,
    keep: SaveConflictAnswer,
    deps: &CloudSyncDeps,
) -> Result<RecompCloudState, FreshChangedError> {
    let now = now_of(deps);
    if save_paths.is_empty() {
        let err = anyhow!(t_main("mainRecomp.saves.unknownLocationShort", None));
        return Ok(failed(state, &err, None));
    }
    let sides = match read_sides_recovered(entry_id, save_paths, deps).await {
        Ok((sides, _)) => sides,
        Err(err) => return Ok(failed(state, &err, None)),
    };
    match resolve_sides(entry_id, &sides, state, keep, deps, &now).await {
        Ok(next) => Ok(next),
        Err(err) => match err.downcast::<FreshChangedError>() {
            Ok(fresh_changed) => Err(fresh_changed),
            Err(err) => {
                deps.log.warn_with(
                    format!(
                        "{}: {entry_id} resolving the conflict ({keep}) failed:",
                        tag(deps)
                    ),
                    format!("{err:#}"),
                );
                Ok(failed(state, &err, Some(sides.local.hash.clone())))
            }
        },
    }
}

async fn resolve_sides(
    entry_id: &str,
    sides: &Sides,
    state: &RecompCloudState,
    keep: SaveConflictAnswer,
    deps: &CloudSyncDeps,
    now: &DateTime<Utc>,
) -> anyhow::Result<RecompCloudState> {
    if keep == SaveConflictAnswer::Fresh {
        // Only while the saves are still gone: saves that came back meanwhile (a paired PC's stream) are never
        // uploaded over the copy by a Start fresh pressed on the older question.
        let gone = state.conflict.as_ref().and_then(|c| c.gone) == Some(true);
        if sides.local.hash.is_some() || !gone || sides.cloud.hash.is_none() {
            return Err(FreshChangedError::new().into());
        }
        deps.log.info(format!(
            "{}: {entry_id} starts fresh (the copy stays until the next upload)",
            tag(deps)
        ));
        return Ok(RecompCloudState {
            // What this PC last synced with is the copy as it is now: this PC's next saves are newer than it.
            synced_hash: sides.cloud.hash.clone(),
            local_hash: None,
            fresh_start: Some(true),
            pending: false,
            error: None,
            conflict: None,
            ..state.clone()
        });
    }
    if keep == SaveConflictAnswer::Local {
        if sides.local.hash.is_none() {
            return Err(anyhow!(t_main("mainRecomp.saves.noLocal", None)));
        }
        let replaced = sides.cloud.meta.as_ref().map(|m| m.hash.as_str());
        let history = next_history(sides, replaced);
        return Ok(synced(
            state,
            upload(entry_id, sides, deps, history).await?,
            now,
        ));
    }
    if sides.cloud.meta.is_none() || sides.cloud.hash.is_none() {
        return Err(anyhow!(t_main("mainRecomp.saves.noCloud", None)));
    }
    if !sides.cloud.intact {
        return Err(anyhow!(t_main("mainRecomp.saves.stillArrivingRetry", None)));
    }
    if sides.local.hash != sides.cloud.hash {
        check_restorable(sides)?;
        backup_local(entry_id, sides, deps, "before restore").await?;
        return Ok(synced(state, restore(entry_id, sides, deps).await?, now));
    }
    Ok(synced(state, sides.local.hash.clone(), now))
}
