//! Games' updates and DLC: Emulation\Updates and DLC, one folder per console (Switch, PS3, Xbox360). It is left out
//! of the Emulation folder sync; a game downloaded from a host brings its own part instead (ps3_hdd_files for the
//! PS3).
//!
//! The PS3 hard drive RPCS3 uses is Emulation\Updates and DLC\PS3\dev_hdd0 (RPCS3's vfs.yml points /dev_hdd0/ at
//! it). It holds what RPCS3 installs for a game: its updates and DLC (dev_hdd0\game\<serial>, a PSN game itself
//! too) and their licenses (exdata). Before 0.1.120 it was Emulation\roms\PS3 HDD; move_ps3_hdd_to_updates moves
//! it.
//!
//! Port of `src/main/emulation/ps3-hdd.ts`.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{Arc, LazyLock, OnceLock};

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use super::disc_id::{chd_file_reader, file_reader, ChdReader, ReadAt};
use super::launch_command::{is_js_whitespace, rpcs3_target, ReadShortcut, Rpcs3Target};
use super::sfo::read_small;
use crate::convert::sources::source_files;
use crate::emulator_setup::junction::merge_folder_into;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::{list_dir, Dirent, StatsExt};
use crate::util::paths::lexical_normalize;

pub use super::sfo::{sfo_file_string, sfo_string};

/// The folder in the Emulation folder that holds games' updates and DLC.
pub const UPDATES_DLC_FOLDER: &str = "Updates and DLC";

/// Its folder per console.
pub const UPDATES_DLC_CONSOLES: [&str; 3] = ["Switch", "PS3", "Xbox360"];

/// The PS3 HDD's folder in Updates and DLC (it holds dev_hdd0).
pub const PS3_HDD_FOLDER: &str = "PS3";

/// The name a PS3 game's HDD files carry in a host's download list ('PS3 HDD/dev_hdd0/...'): a name on the wire,
/// kept from when the folder had it, so PlayOut versions before and after the move understand each other.
pub const PS3_HDD_AREA: &str = "PS3 HDD";

/// Where the PS3 HDD was before 0.1.120, relative to the Emulation folder ('/'-separated).
pub const OLD_PS3_HDD_FOLDER: &str = "roms/PS3 HDD";

/// Updates and DLC with its console folders and the PS3 HDD, relative to the Emulation folder ('/'-separated).
pub static UPDATES_DLC_FOLDERS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut folders = vec![UPDATES_DLC_FOLDER.to_string()];
    folders.extend(
        UPDATES_DLC_CONSOLES
            .iter()
            .map(|c| format!("{UPDATES_DLC_FOLDER}/{c}")),
    );
    folders.extend([
        format!("{UPDATES_DLC_FOLDER}/{PS3_HDD_FOLDER}/dev_hdd0"),
        format!("{UPDATES_DLC_FOLDER}/{PS3_HDD_FOLDER}/dev_hdd0/game"),
        format!("{UPDATES_DLC_FOLDER}/{PS3_HDD_FOLDER}/dev_hdd0/home"),
        format!("{UPDATES_DLC_FOLDER}/{PS3_HDD_FOLDER}/dev_hdd0/home/00000001"),
    ]);
    folders
});

/// `join(base, ...rel.split('/'))`.
fn join_segments(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    out.extend(rel.split('/'));
    out
}

/// Emulation\Updates and DLC.
pub fn updates_dlc_dir(emulation_dir: impl AsRef<Path>) -> PathBuf {
    emulation_dir.as_ref().join(UPDATES_DLC_FOLDER)
}

/// Emulation\Updates and DLC\PS3.
pub fn ps3_hdd_dir(emulation_dir: impl AsRef<Path>) -> PathBuf {
    updates_dlc_dir(emulation_dir).join(PS3_HDD_FOLDER)
}

/// Emulation\Updates and DLC\PS3\dev_hdd0.
pub fn ps3_dev0_dir(emulation_dir: impl AsRef<Path>) -> PathBuf {
    ps3_hdd_dir(emulation_dir).join("dev_hdd0")
}

/// Makes Updates and DLC, its console folders and the PS3 HDD folders (only the missing ones).
pub async fn ensure_ps3_hdd(emulation_dir: impl AsRef<Path>) -> anyhow::Result<()> {
    for rel in UPDATES_DLC_FOLDERS.iter() {
        tokio::fs::create_dir_all(join_segments(emulation_dir.as_ref(), rel)).await?;
    }
    Ok(())
}

/// `Ps3HddMove.outcome`. None: there was no old folder; Moved: all of it is in the new place (files the new place
/// had win); Failed: it threw before moving (configure's own outcome for that).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ps3HddMoveOutcome {
    #[serde(rename = "none")]
    None,
    #[serde(rename = "moved")]
    Moved,
    #[serde(rename = "partial")]
    Partial,
    #[serde(rename = "no-space")]
    NoSpace,
    #[serde(rename = "failed")]
    Failed,
}

impl Ps3HddMoveOutcome {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Ps3HddMoveOutcome::None => "none",
            Ps3HddMoveOutcome::Moved => "moved",
            Ps3HddMoveOutcome::Partial => "partial",
            Ps3HddMoveOutcome::NoSpace => "no-space",
            Ps3HddMoveOutcome::Failed => "failed",
        }
    }
}

impl std::str::FromStr for Ps3HddMoveOutcome {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "none" => Ps3HddMoveOutcome::None,
            "moved" => Ps3HddMoveOutcome::Moved,
            "partial" => Ps3HddMoveOutcome::Partial,
            "no-space" => Ps3HddMoveOutcome::NoSpace,
            "failed" => Ps3HddMoveOutcome::Failed,
            other => anyhow::bail!("unknown PS3 HDD move outcome '{other}'"),
        })
    }
}

/// How the PS3 HDD's move went (move_ps3_hdd_to_updates).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Ps3HddMove {
    pub outcome: Ps3HddMoveOutcome,
    /// What is still in the old folder ('partial'), or why nothing moved ('no-space').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Ps3HddMove {
    fn of(outcome: Ps3HddMoveOutcome) -> Self {
        Ps3HddMove {
            outcome,
            message: None,
        }
    }
}

/// Room kept free on the new place's drive beyond what a move across drives brings.
const SPACE_HEADROOM: u64 = 1024 * 1024 * 1024;

/// Bytes of the files under `dir` (links not followed).
fn tree_bytes(dir: PathBuf) -> BoxFuture<'static, u64> {
    async move {
        let mut total = 0u64;
        for entry in list_dir(&dir).await {
            let p = dir.join(&entry.name);
            if entry.is_symbolic_link() {
                continue;
            }
            if entry.is_directory() {
                total += tree_bytes(p).await;
            } else if entry.is_file() {
                total += tokio::fs::symlink_metadata(&p)
                    .await
                    .map(|st| st.len())
                    .unwrap_or(0);
            }
        }
        total
    }
    .boxed()
}

/// `fs.realpath(path)`, None when it cannot be read.
type RealPath = Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<PathBuf>> + Send + Sync>;
/// `fs.statfs(path)`'s `bavail * bsize`: the bytes free to the user on the path's drive, None when unknown.
type FreeBytes = Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<u64>> + Send + Sync>;

/// What move_ps3_hdd_to_updates asks the file system about drives (the TS tests spied on `fs.realpath` and
/// `fs.statfs`).
#[derive(Clone)]
pub(crate) struct Ps3HddMoveFs {
    pub realpath: RealPath,
    pub free_bytes: FreeBytes,
}

impl Default for Ps3HddMoveFs {
    fn default() -> Self {
        Ps3HddMoveFs {
            realpath: Arc::new(|path: &Path| {
                let path = path.to_path_buf();
                async move { tokio::fs::canonicalize(&path).await.ok() }.boxed()
            }),
            free_bytes: Arc::new(|path: &Path| {
                let path = path.to_path_buf();
                async move {
                    crate::host::os::run_blocking(move || free_bytes_of(&path))
                        .await
                        .ok()
                        .flatten()
                }
                .boxed()
            }),
        }
    }
}

/// The bytes free to the user on the drive `path` is on (`GetDiskFreeSpaceExW`).
#[cfg(windows)]
fn free_bytes_of(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free = 0u64;
    // SAFETY: `wide` is a NUL-terminated buffer that lives until the call returns, `free` is a valid u64 to write,
    // and the two other outputs are optional (null).
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// The bytes free to the user on the file system `path` is on (`df -Pk`: POSIX's own columns, 1024-byte blocks).
#[cfg(not(windows))]
fn free_bytes_of(path: &Path) -> Option<u64> {
    let output = std::process::Command::new("df")
        .arg("-Pk")
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().nth(1)?;
    // Filesystem 1024-blocks Used Available Capacity Mounted-on; counted from the end, as a device name may
    // hold spaces.
    let fields: Vec<&str> = line.split_whitespace().collect();
    let available = fields.len().checked_sub(3).and_then(|i| fields.get(i))?;
    available.parse::<u64>().ok().map(|kb| kb * 1024)
}

/// The volume a path is on (its real path's root, e.g. "d:\"), or None when it cannot be read.
async fn volume_of(path: &Path, realpath: &RealPath) -> Option<String> {
    let real = realpath(path).await?;
    let mut root = String::new();
    for component in real.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                // The same drive, however the real path spells it (`\\?\D:\` and `D:\`).
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                    root.push(drive as char);
                    root.push(':');
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    root.push_str(&format!(
                        "\\\\{}\\{}",
                        server.to_string_lossy(),
                        share.to_string_lossy()
                    ));
                }
                _ => root.push_str(&prefix.as_os_str().to_string_lossy()),
            },
            Component::RootDir => root.push(std::path::MAIN_SEPARATOR),
            _ => break,
        }
    }
    // JS: an empty root is falsy (no volume known).
    (!root.is_empty()).then(|| root.to_lowercase())
}

/// JS `(n / 1024 ** 3).toFixed(1) + ' GB'` (toFixed rounds halves up).
fn gb(bytes: u64) -> String {
    let tenths = (u128::from(bytes) * 10 + (1u128 << 29)) >> 30;
    format!("{}.{} GB", tenths / 10, tenths % 10)
}

/// Moves the PS3 HDD from where PlayOut kept it before 0.1.120 (Emulation\roms\PS3 HDD) to Updates and DLC\PS3,
/// losing nothing (merge_folder_into): what is not in the new place yet is moved, folders in both are merged, a file
/// already in the new place wins and the old copy is kept in roms\PS3 HDD.playout-old, and what cannot be moved now
/// stays in the old folder for the next try ('partial'). Its savedata and trophy junctions are not copied; RPCS3's
/// configure makes them again in the new place. Across drives (roms on another drive) it only moves when the new
/// place's drive has room for all of it ('no-space' otherwise: nothing moves). Only RPCS3's configure calls it:
/// RPCS3 is not running then, and vfs.yml is repointed right after.
pub async fn move_ps3_hdd_to_updates(
    emulation_dir: impl AsRef<Path>,
    log: &Logger,
) -> anyhow::Result<Ps3HddMove> {
    move_ps3_hdd_to_updates_with(emulation_dir.as_ref(), log, &Ps3HddMoveFs::default()).await
}

/// move_ps3_hdd_to_updates with the drive questions answered by `fs` (tests).
pub(crate) async fn move_ps3_hdd_to_updates_with(
    emulation_dir: &Path,
    log: &Logger,
    fs: &Ps3HddMoveFs,
) -> anyhow::Result<Ps3HddMove> {
    let from = old_ps3_hdd_dir(emulation_dir);
    let is_real_folder = tokio::fs::symlink_metadata(&from)
        .await
        .is_ok_and(|st| st.is_directory() && !st.is_symbolic_link());
    if !is_real_folder {
        return Ok(Ps3HddMove::of(Ps3HddMoveOutcome::None));
    }
    let to = ps3_hdd_dir(emulation_dir);
    let updates = updates_dlc_dir(emulation_dir);
    tokio::fs::create_dir_all(&updates).await?;
    let (a, b) = futures::join!(
        volume_of(&from, &fs.realpath),
        volume_of(&updates, &fs.realpath)
    );
    if let (Some(a), Some(b)) = (a, b) {
        if a != b {
            let need = tree_bytes(from.clone()).await;
            // Unknown free space counts as enough (TS: Infinity).
            if let Some(free) = (fs.free_bytes)(&updates).await {
                if need.saturating_add(SPACE_HEADROOM) > free {
                    let message = t_main(
                        "mainEmulation.hdd.doesNotFit",
                        Some(&translate_vars! {
                            "size" => gb(need),
                            "folder" => updates.to_string_lossy(),
                            "free" => gb(free),
                        }),
                    );
                    log.warn(format!("PS3 HDD: not moved: {message}"));
                    return Ok(Ps3HddMove {
                        outcome: Ps3HddMoveOutcome::NoSpace,
                        message: Some(message),
                    });
                }
            }
        }
    }
    let result = merge_folder_into(&from, &to, log, "PS3 HDD").await?;
    Ok(if result.left != 0 {
        Ps3HddMove {
            outcome: Ps3HddMoveOutcome::Partial,
            message: Some(t_main(
                "mainEmulation.hdd.partial",
                Some(&translate_vars! { "folder" => from.to_string_lossy() }),
            )),
        }
    } else {
        Ps3HddMove::of(Ps3HddMoveOutcome::Moved)
    })
}

/// Emulation\roms\PS3 HDD: where the PS3 HDD was before 0.1.120.
pub fn old_ps3_hdd_dir(emulation_dir: impl AsRef<Path>) -> PathBuf {
    join_segments(emulation_dir.as_ref(), OLD_PS3_HDD_FOLDER)
}

/// Written in Updates and DLC\PS3 once RPCS3's vfs.yml points at it (configure): from then on it is the PS3 HDD in
/// use, whatever is left of the old folder. Each PC writes its own (Updates and DLC is never synced).
pub const PS3_HDD_IN_USE_MARKER: &str = ".playout-rpcs3-dev_hdd0";

/// Records that RPCS3 now uses Updates and DLC\PS3\dev_hdd0 (PS3_HDD_IN_USE_MARKER).
pub async fn mark_ps3_hdd_in_use(emulation_dir: impl AsRef<Path>) -> anyhow::Result<()> {
    let hdd = ps3_hdd_dir(emulation_dir);
    tokio::fs::create_dir_all(&hdd).await?;
    tokio::fs::write(
        hdd.join(PS3_HDD_IN_USE_MARKER),
        "RPCS3 uses dev_hdd0 in this folder (PlayOut).\r\n",
    )
    .await?;
    Ok(())
}

/// The PS3 HDD RPCS3 uses: Updates and DLC\PS3 once RPCS3 was pointed at it (PS3_HDD_IN_USE_MARKER), or when there
/// is no old folder; else the old roms\PS3 HDD (a real folder holding dev_hdd0: RPCS3's configure has not moved it
/// yet, or RPCS3 is not set up by PlayOut). A host offers a PS3 game's updates and DLC from it and a client puts them
/// in it, so neither misses them before the move; the move then carries them along.
pub async fn active_ps3_hdd_dir(emulation_dir: impl AsRef<Path>) -> PathBuf {
    let emulation_dir = emulation_dir.as_ref();
    let now = ps3_hdd_dir(emulation_dir);
    if tokio::fs::symlink_metadata(now.join(PS3_HDD_IN_USE_MARKER))
        .await
        .is_ok()
    {
        return now;
    }
    let old = old_ps3_hdd_dir(emulation_dir);
    let old_is_real_folder = tokio::fs::symlink_metadata(&old)
        .await
        .is_ok_and(|st| st.is_directory() && !st.is_symbolic_link());
    let has_dev0 = tokio::fs::symlink_metadata(old.join("dev_hdd0"))
        .await
        .is_ok_and(|st| st.is_directory());
    if old_is_real_folder && has_dev0 {
        old
    } else {
        now
    }
}

/// A PS3 serial: four letters and five digits (BLUS30443, NPUB30024).
static SERIAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z]{4}[0-9]{5}$").expect("a valid pattern"));

/// The first PS3 serial in `text`, with or without a dash, upper case: the TS
/// `/(?<![A-Z0-9])([A-Z]{4})-?(\d{5})(?!\d)/i`, matched by hand (the pattern looks behind and ahead).
fn serial_of(text: Option<&str>) -> Option<String> {
    let bytes = text?.as_bytes();
    for start in 0..bytes.len() {
        if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            continue;
        }
        let Some(letters) = bytes.get(start..start + 4) else {
            break;
        };
        if !letters.iter().all(u8::is_ascii_alphabetic) {
            continue;
        }
        let mut at = start + 4;
        if bytes.get(at) == Some(&b'-') {
            at += 1;
        }
        let Some(digits) = bytes.get(at..at + 5) else {
            continue;
        };
        if !digits.iter().all(u8::is_ascii_digit) {
            continue;
        }
        if bytes.get(at + 5).is_some_and(u8::is_ascii_digit) {
            continue;
        }
        let serial: String = letters.iter().chain(digits).map(|b| *b as char).collect();
        return Some(serial.to_uppercase());
    }
    None
}

/// Node's `buffer.toString('latin1')`.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|b| *b as char).collect()
}

/// TITLE_ID of a PARAM.SFO; None when it is not one or has none.
pub fn sfo_title_id(data: &[u8]) -> Option<String> {
    let value = sfo_string(data, "TITLE_ID")?.to_uppercase();
    SERIAL.is_match(&value).then_some(value)
}

async fn sfo_file(path: &Path) -> Option<String> {
    let data = read_small(path, 64 * 1024).await?;
    sfo_title_id(&data)
}

const SECTOR: u64 = 2048;

fn u32_le(data: &[u8], at: usize) -> u32 {
    data.get(at..at + 4)
        .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Entries of a directory extent: name (without ;1, upper case), extent and size.
async fn iso_list(
    read: &ReadAt,
    lba: u32,
    size: u32,
) -> std::io::Result<HashMap<String, (u32, u32)>> {
    let mut out = HashMap::new();
    let data = read(u64::from(lba) * SECTOR, size.min(1024 * 1024) as usize).await?;
    let sector = SECTOR as usize;
    let mut at = 0usize;
    while at < data.len() {
        let len = data[at] as usize;
        if len == 0 {
            // Records never cross a sector; the rest of this one is padding.
            at = (at / sector + 1) * sector;
            continue;
        }
        if at + 33 > data.len() {
            break;
        }
        let name_len = data[at + 32] as usize;
        let name_end = (at + 33 + name_len).min(data.len());
        let name = latin1(&data[at + 33..name_end]);
        // `.replace(/;\d+$/, '')`: the version number of the file.
        let name = match name.rfind(';') {
            Some(semicolon)
                if semicolon + 1 < name.len()
                    && name[semicolon + 1..].bytes().all(|b| b.is_ascii_digit()) =>
            {
                &name[..semicolon]
            }
            _ => name.as_str(),
        };
        out.insert(
            name.to_uppercase(),
            (u32_le(&data, at + 2), u32_le(&data, at + 10)),
        );
        at += len;
    }
    Ok(out)
}

/// Where a file of a disc image is (`path`: upper-case names, outermost first): its extent and size. None when the image
/// has no such file, or no ISO 9660 file system.
async fn iso_find(read: &ReadAt, path: &[&str]) -> std::io::Result<Option<(u32, u32)>> {
    let pvd = read(16 * SECTOR, SECTOR as usize).await?;
    if pvd.len() != SECTOR as usize || pvd[0] != 1 || &pvd[1..6] != b"CD001" {
        return Ok(None);
    }
    let mut at = (u32_le(&pvd, 156 + 2), u32_le(&pvd, 156 + 10));
    for name in path {
        match iso_list(read, at.0, at.1).await?.get(*name) {
            Some(found) => at = *found,
            None => return Ok(None),
        }
    }
    Ok(Some(at))
}

async fn iso_title_id_of(read: &ReadAt) -> std::io::Result<Option<String>> {
    let sfo = iso_find(read, &["PS3_GAME", "PARAM.SFO"]).await?;
    if let Some((lba, size)) = sfo.filter(|(_, size)| *size <= 64 * 1024) {
        let data = read(u64::from(lba) * SECTOR, size as usize).await?;
        if let Some(id) = sfo_title_id(&data) {
            return Ok(Some(id));
        }
    }
    let header = read(SECTOR, 64).await?;
    if header.get(..12) == Some(b"PlayStation3".as_slice()) {
        let product = latin1(&header[16.min(header.len())..48.min(header.len())]);
        return Ok(serial_of(Some(&product)));
    }
    Ok(None)
}

/// TITLE_ID of a PS3 disc image: PS3_GAME\PARAM.SFO through its ISO 9660 file system, else the serial in the
/// disc header (sector 1: "PlayStation3", then the product code such as BLUS-30443).
pub async fn iso_title_id(path: impl AsRef<Path>) -> Option<String> {
    let read = file_reader(path.as_ref()).await.ok()?;
    iso_title_id_of(&read).await.ok().flatten()
}

/// Whether a PS3 disc image (`read`) is still encrypted, as a disc is dumped: its program is not one a PS3 file starts
/// like (a signed "SCE", or a plain ELF). None when it is no PS3 disc image, or has no program.
async fn ps3_image_encrypted(read: &ReadAt) -> Option<bool> {
    let (lba, size) = iso_find(read, &["PS3_GAME", "USRDIR", "EBOOT.BIN"])
        .await
        .ok()??;
    let start = read(u64::from(lba) * SECTOR, size.min(4) as usize)
        .await
        .ok()?;
    (start.len() == 4).then(|| start != b"SCE\0" && start != b"\x7fELF")
}

/// Whether the disc image Convert is about to turn into a CHD (an ISO, or the first part of a split one) is a PS3 disc
/// that is still encrypted. RPCS3 cannot decrypt a disc kept as a CHD, so the game would not start from it.
pub(crate) async fn ps3_disc_encrypted(path: &str) -> bool {
    let Ok(mut sources) = source_files(path).await else {
        return false;
    };
    // The parts of a split image come as the folder lists them (.10 before .2): in the order of their numbers.
    sources.sort_by_key(|part| {
        let number = part.extension().and_then(|ext| ext.to_str());
        number.and_then(|ext| ext.parse::<u64>().ok())
    });
    let Ok(read) = parts_reader(&sources).await else {
        return false;
    };
    ps3_image_encrypted(&read).await == Some(true)
}

/// Several files read as the one file they were split from.
async fn parts_reader(paths: &[PathBuf]) -> std::io::Result<ReadAt> {
    let mut parts: Vec<(u64, ReadAt)> = Vec::new();
    for path in paths {
        let size = tokio::fs::metadata(path).await?.len();
        parts.push((size, file_reader(path).await?));
    }
    let parts = Arc::new(parts);
    Ok(Arc::new(move |offset: u64, length: usize| {
        let parts = parts.clone();
        async move {
            let mut out = Vec::new();
            let mut start = 0u64;
            for (size, read) in parts.iter() {
                let end = start + size;
                let at = offset + out.len() as u64;
                if out.len() < length && at >= start && at < end {
                    let want = (length - out.len()).min((end - at) as usize);
                    out.extend(read(at - start, want).await?);
                }
                start = end;
            }
            Ok(out)
        }
        .boxed()
    }))
}

/// Reads CHD images (the Xbox helper's `read`); none until main_process.rs gives it.
static CHD_READER: OnceLock<ChdReader> = OnceLock::new();

/// What PS3 games' CHD images are read through from now on (the first one given stays).
pub fn set_ps3_chd_reader(reader: ChdReader) {
    let _ = CHD_READER.set(reader);
}

/// A CHD file as it was when its serial was read.
type ChdKey = (PathBuf, u64, i64);

/// The serials read from CHD images: each read starts the helper a few times, and a game's serial is asked for often.
static CHD_TITLE_IDS: LazyLock<Mutex<HashMap<ChdKey, String>>> = LazyLock::new(Default::default);

/// TITLE_ID of a PS3 disc image kept as a CHD, as iso_title_id reads an ISO's; None when it cannot be read.
pub(crate) async fn chd_title_id(path: &Path, read_chd: Option<ChdReader>) -> Option<String> {
    let st = tokio::fs::metadata(path).await.ok()?;
    let key = (path.to_path_buf(), st.len(), st.mtime_ms().floor() as i64);
    if let Some(id) = CHD_TITLE_IDS.lock().get(&key) {
        return Some(id.clone());
    }
    let read = chd_file_reader(path, read_chd?);
    let id = iso_title_id_of(&read).await.ok().flatten()?;
    CHD_TITLE_IDS.lock().insert(key, id.clone());
    Some(id)
}

static RPCS3_GAMEID_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^%RPCS3_GAMEID%:([A-Za-z0-9_]+)$").expect("a valid pattern"));

/// The serials (title ids) of a PS3 ROM, which name its folders in dev_hdd0\game: a game folder's PARAM.SFO, a
/// disc image's, the serial a .ps3 file or an RPCS3 shortcut holds, else one in the file or folder name. Empty when
/// none is found.
pub async fn ps3_title_ids(
    rom_path: impl AsRef<Path>,
    read_shortcut: Option<ReadShortcut>,
) -> Vec<String> {
    ps3_title_ids_boxed(rom_path.as_ref().to_path_buf(), read_shortcut).await
}

/// ps3_title_ids, boxed: a shortcut's target goes through it again.
fn ps3_title_ids_boxed(
    rom_path: PathBuf,
    read_shortcut: Option<ReadShortcut>,
) -> BoxFuture<'static, Vec<String>> {
    async move {
        // Insertion order, each id once (a JS Set).
        let mut ids: Vec<String> = Vec::new();
        fn add(ids: &mut Vec<String>, id: Option<String>) {
            if let Some(id) = id.filter(|id| !id.is_empty()) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        let name = rom_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let st = tokio::fs::metadata(&rom_path).await.ok();
        if st.as_ref().is_some_and(|st| st.is_dir()) {
            add(
                &mut ids,
                sfo_file(&rom_path.join("PS3_GAME").join("PARAM.SFO")).await,
            );
            add(&mut ids, sfo_file(&rom_path.join("PARAM.SFO")).await);
            // ES-DE's Game Serial layout as a folder: Game.ps3\Game.ps3 holds the serial.
            if let Some(inner) = read_small(&rom_path.join(&name), 4096).await {
                add(&mut ids, serial_of(Some(&String::from_utf8_lossy(&inner))));
            }
        } else if st.as_ref().is_some_and(|st| st.is_file()) {
            let ext = rom_path
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
                .unwrap_or_default();
            if ext == ".iso" {
                add(&mut ids, iso_title_id(&rom_path).await);
            } else if ext == ".chd" {
                add(
                    &mut ids,
                    chd_title_id(&rom_path, CHD_READER.get().cloned()).await,
                );
            } else if ext == ".ps3" || ext == ".lnk" {
                let rom_text = rom_path.to_string_lossy().into_owned();
                let target = rpcs3_target(&rom_text, false, read_shortcut).await;
                if let Rpcs3Target::Ok { value, .. } = target {
                    if let Some(serial) = RPCS3_GAMEID_VALUE.captures(&value) {
                        add(&mut ids, Some(serial[1].to_uppercase()));
                    } else if value != rom_text {
                        for id in ps3_title_ids_boxed(PathBuf::from(&value), None).await {
                            add(&mut ids, Some(id));
                        }
                    }
                }
            } else if name.eq_ignore_ascii_case("eboot.bin") {
                // PS3_GAME\USRDIR\EBOOT.BIN or USRDIR\EBOOT.BIN: the PARAM.SFO is one or two folders up.
                let sfo = lexical_normalize(rom_path.join("..").join("..").join("PARAM.SFO"));
                add(&mut ids, sfo_file(&sfo).await);
            }
        }
        if ids.is_empty() {
            add(&mut ids, serial_of(Some(&name)));
        }
        ids
    }
    .boxed()
}

/// The PS3 HDD paths a game's download may carry, as segments below the PS3 HDD folder (what ps3_hdd_files lists):
/// dev_hdd0/game/<folder>/..., dev_hdd0/exdata/<file> and dev_hdd0/home/<user>/exdata/<file>. Anything else (the
/// savedata and trophy junctions into the saves folder, say) is refused on both PCs.
pub fn is_ps3_hdd_transfer_path<S: AsRef<str>>(segments: &[S]) -> bool {
    let s: Vec<String> = segments.iter().map(|p| p.as_ref().to_lowercase()).collect();
    let at = |index: usize| s.get(index).map(String::as_str);
    if at(0) != Some("dev_hdd0") {
        return false;
    }
    if at(1) == Some("game") {
        return s.len() >= 4;
    }
    if at(1) == Some("exdata") {
        return s.len() == 3;
    }
    at(1) == Some("home") && s.len() == 5 && at(3) == Some("exdata")
}

static PLAYOUT_COPY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.playout-(new|old(-[0-9]+)?)$").expect("a valid pattern"));

/// Whether a dev_hdd0\game folder is PlayOut's own copy in progress or one it set aside, by its name.
pub(crate) fn is_playout_copy(name: &str) -> bool {
    PLAYOUT_COPY.is_match(name)
}

/// Whether a dev_hdd0\game folder belongs to the games `ids` (upper-case serials): named after a serial (BLUS30443,
/// an update or PSN install), or starting with one not followed by another digit (BLUS30443DATA,
/// BLES00932GAMEDATA). PlayOut's own copies in progress and set-aside folders (.playout-new, .playout-old) are not.
pub fn is_ps3_game_folder_of<S: AsRef<str>>(name: &str, ids: &[S]) -> bool {
    if PLAYOUT_COPY.is_match(name) {
        return false;
    }
    let upper = name.to_uppercase();
    ids.iter().any(|id| {
        upper
            .strip_prefix(id.as_ref())
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// A PS3 content id: XX0000-XXXX00000_00-XXXXXXXXXXXXXXXX (publisher, serial, label).
static CONTENT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Z]{2}[0-9]{4}-[A-Z]{4}[0-9]{5}_[0-9]{2}-[A-Z0-9]{16}$")
        .expect("a valid pattern")
});

/// The content id an EDAT file (a DLC's or game's licensed data) is licensed by: its NPD header ("NPD\0" at 0, the
/// content id at 0x10, 0x30 bytes). Its license is <content id>.rap in exdata. None when it is not one.
pub async fn edat_content_id(path: impl AsRef<Path>) -> Option<String> {
    let file = tokio::fs::File::open(path.as_ref()).await.ok()?;
    let mut buf = Vec::with_capacity(0x40);
    file.take(0x40).read_to_end(&mut buf).await.ok()?;
    if buf.len() < 0x40 || &buf[..4] != b"NPD\0" {
        return None;
    }
    let id = latin1(&buf[0x10..0x40]);
    let id = id
        .trim_end_matches('\0')
        .trim_matches(is_js_whitespace)
        .to_uppercase();
    CONTENT_ID.is_match(&id).then_some(id)
}

/// One file of the PS3 HDD to send with a game: its path relative to the PS3 HDD folder ('/'-separated) and size.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Ps3HddFile {
    pub path: String,
    pub size: u64,
    /// Last modified (ms): an update rewrites files in place, often at the same size.
    pub mtime_ms: i64,
}

/// More than any game's updates and DLC hold; past it the rest is left out.
pub const MAX_HDD_FILES: usize = 50_000;

/// What ps3_hdd_files gathers while it walks.
#[derive(Default)]
struct HddListing {
    files: Vec<Ps3HddFile>,
    /// Content ids the game's own EDAT files are licensed by (its DLC may carry another serial than the game).
    content_ids: HashSet<String>,
}

impl HddListing {
    async fn add_file(&mut self, abs: &Path, rel: String) {
        if self.files.len() >= MAX_HDD_FILES {
            return;
        }
        if let Some(st) = tokio::fs::symlink_metadata(abs)
            .await
            .ok()
            .filter(|st| st.is_file())
        {
            self.files.push(Ps3HddFile {
                path: rel,
                size: st.len(),
                mtime_ms: st.mtime_ms().floor() as i64,
            });
        }
    }

    fn add_tree(&mut self, abs: PathBuf, rel: String) -> BoxFuture<'_, ()> {
        async move {
            for entry in list_dir(&abs).await {
                if entry.is_symbolic_link() {
                    continue;
                }
                let child_abs = abs.join(&entry.name);
                let child_rel = format!("{rel}/{}", entry.name);
                if entry.is_directory() {
                    self.add_tree(child_abs, child_rel).await;
                } else if entry.is_file() {
                    self.add_file(&child_abs, child_rel).await;
                    if entry.name.to_lowercase().ends_with(".edat") {
                        if let Some(id) = edat_content_id(&child_abs).await {
                            self.content_ids.insert(id);
                        }
                    }
                }
            }
        }
        .boxed()
    }
}

/// The files of the PS3 HDD (`hdd_dir`, Emulation\Updates and DLC\PS3) that belong to the games `title_ids`:
/// everything in dev_hdd0\game\<serial> (updates, DLC, a PSN game itself) and in its data folders named after the
/// serial (<serial>DATA, <serial>GAMEDATA, ...), and the licenses of their content in dev_hdd0\home\<user>\exdata and
/// dev_hdd0\exdata (named by content id, e.g. UP0001-BLUS30443_00-...rap). Links are never followed (savedata and
/// trophy are junctions into the saves folder, which the Emulation sync covers).
pub async fn ps3_hdd_files<S: AsRef<str>>(
    hdd_dir: impl AsRef<Path>,
    title_ids: &[S],
) -> Vec<Ps3HddFile> {
    ps3_hdd_files_with(hdd_dir, title_ids, None).await
}

/// ps3_hdd_files, and everything in dev_hdd0\game\<own_folder>: an installed game's own folder, whatever its name.
pub async fn ps3_hdd_files_with<S: AsRef<str>>(
    hdd_dir: impl AsRef<Path>,
    title_ids: &[S],
    own_folder: Option<&str>,
) -> Vec<Ps3HddFile> {
    let mut listing = HddListing::default();
    let ids: Vec<String> = title_ids
        .iter()
        .map(|id| id.as_ref().to_uppercase())
        .filter(|id| SERIAL.is_match(id))
        .collect();
    if ids.is_empty() && own_folder.is_none() {
        return listing.files;
    }
    let dev0 = hdd_dir.as_ref().join("dev_hdd0");

    // dev_hdd0\game\<serial>, and the game's data folders named after it (BLES00932GAMEDATA, BLUS30443DATA): a
    // folder whose name starts with the serial (not followed by another digit). Matched without regard to case.
    for entry in list_dir(dev0.join("game")).await {
        if entry.is_directory()
            && !entry.is_symbolic_link()
            && (is_ps3_game_folder_of(&entry.name, &ids)
                || own_folder.is_some_and(|own| own.eq_ignore_ascii_case(&entry.name)))
        {
            listing
                .add_tree(
                    dev0.join("game").join(&entry.name),
                    format!("dev_hdd0/game/{}", entry.name),
                )
                .await;
        }
    }

    // A license is named after the content it unlocks (UP0001-BLUS30443_00-DLCPACK0000001.rap): one with the game's
    // serial in it, or the content id one of the game's EDAT files names (DLC filed under another serial, e.g.
    // NPUB...).
    add_licenses(&mut listing, &ids, &dev0.join("exdata"), "dev_hdd0/exdata").await;
    for user in list_dir(dev0.join("home")).await {
        if !user.is_directory() || user.is_symbolic_link() {
            continue;
        }
        add_licenses(
            &mut listing,
            &ids,
            &dev0.join("home").join(&user.name).join("exdata"),
            &format!("dev_hdd0/home/{}/exdata", user.name),
        )
        .await;
    }
    listing.files
}

fn is_license(listing: &HddListing, ids: &[String], entry: &Dirent) -> bool {
    let upper = entry.name.to_uppercase();
    if ids.iter().any(|id| upper.contains(&format!("-{id}_"))) {
        return true;
    }
    let base = upper
        .strip_suffix(".RAP")
        .or_else(|| upper.strip_suffix(".EDAT"))
        .unwrap_or(&upper);
    listing.content_ids.contains(base)
}

async fn add_licenses(listing: &mut HddListing, ids: &[String], dir: &Path, rel: &str) {
    for entry in list_dir(dir).await {
        if entry.is_file() && is_license(listing, ids, &entry) {
            listing
                .add_file(&dir.join(&entry.name), format!("{rel}/{}", entry.name))
                .await;
        }
    }
}
