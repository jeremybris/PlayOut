//! The ids a ROM game is known by to the emulators' texture packs (and their folders): the serial of a PlayStation,
//! PS2 or PSP disc (SLUS-20777, ULUS-10336), the GameID of a GameCube / Wii disc (GALE01), a 3DS or Switch title id
//! (00040000000EE000, 0100000000010000) or a Dreamcast product number (MK-51058). Read from the file and folder names
//! (any system) and, where it is cheap, from the image itself: an ISO 9660 disc's SYSTEM.CNF boot line (PlayStation,
//! PS2), a PSP disc's UMD_DATA.BIN or PARAM.SFO, a GameCube / Wii disc header (also inside RVZ, WIA, WBFS and CISO),
//! an EBOOT.PBP's PARAM.SFO, a 3DS cartridge header, a Dreamcast IP.BIN. CHDs are read through the Xbox helper's
//! `read` command (CHDSharp), when one is given.

use std::collections::HashMap;
use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use futures::future::{BoxFuture, FutureExt};
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::ParseEnumError;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::sync::CancellationToken;

use crate::convert::xbox_helper::ChdReadResult;
use crate::emulation::rom_scanner::{parse_cue_files, parse_m3u};
use crate::emulation::sfo::sfo_string;
use crate::util::fs::StatsExt;
use crate::util::paths::resolve;

/// What kind of id a system's games carry (and their texture folders are named after).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GameIdKind {
    #[serde(rename = "serial")]
    Serial,
    #[serde(rename = "gamecube")]
    Gamecube,
    #[serde(rename = "3ds")]
    N3ds,
    #[serde(rename = "switch")]
    Switch,
    #[serde(rename = "dreamcast")]
    Dreamcast,
}

impl GameIdKind {
    /// Every value, in the order of the original union.
    pub const ALL: &'static [GameIdKind] = &[
        GameIdKind::Serial,
        GameIdKind::Gamecube,
        GameIdKind::N3ds,
        GameIdKind::Switch,
        GameIdKind::Dreamcast,
    ];

    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            GameIdKind::Serial => "serial",
            GameIdKind::Gamecube => "gamecube",
            GameIdKind::N3ds => "3ds",
            GameIdKind::Switch => "switch",
            GameIdKind::Dreamcast => "dreamcast",
        }
    }
}

impl std::str::FromStr for GameIdKind {
    type Err = ParseEnumError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        GameIdKind::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| ParseEnumError {
                type_name: "GameIdKind",
                value: s.to_string(),
            })
    }
}

impl std::fmt::Display for GameIdKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// For matching: upper case, without the separators names put in ids (SLUS_207.77, SLUS-20777 → SLUS20777).
pub fn normalize_game_id(id: &str) -> String {
    id.to_uppercase()
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | '.' | ' '))
        .collect()
}

/// A JS pattern of the shape `(?<![before])(...)(?![after])` with the `g` flag, for the `regex` crate (which has no
/// look-around): the alternatives are the ways the pattern can match at one position, in the order a backtracking
/// engine tries them, each anchored at the start; the first whose surroundings are allowed is the match there.
struct BoundedPattern {
    alternatives: Vec<Regex>,
    /// The character before a match may not be one of these (the look-behind).
    not_before: fn(char) -> bool,
    /// The character after a match may not be one of these (the look-ahead).
    not_after: fn(char) -> bool,
}

impl BoundedPattern {
    fn new(
        alternatives: &[&str],
        not_before: fn(char) -> bool,
        not_after: fn(char) -> bool,
    ) -> Self {
        BoundedPattern {
            alternatives: alternatives
                .iter()
                .map(|source| Regex::new(source).expect("valid regex"))
                .collect(),
            not_before,
            not_after,
        }
    }

    /// `text.matchAll(pattern)`: the capture groups (1 and up) of every match, left to right, not overlapping.
    fn match_all(&self, text: &str) -> Vec<Vec<String>> {
        let mut out: Vec<Vec<String>> = Vec::new();
        let mut pos = 0usize;
        while pos <= text.len() {
            let mut matched: Option<(usize, Vec<String>)> = None;
            let before = text[..pos].chars().next_back();
            if !before.is_some_and(self.not_before) {
                for re in &self.alternatives {
                    let Some(caps) = re.captures(&text[pos..]) else {
                        continue;
                    };
                    let end = pos + caps.get(0).map_or(0, |m| m.end());
                    if text[end..].chars().next().is_some_and(self.not_after) {
                        continue;
                    }
                    let groups = (1..caps.len())
                        .map(|i| {
                            caps.get(i)
                                .map_or(String::new(), |m| m.as_str().to_string())
                        })
                        .collect();
                    matched = Some((end, groups));
                    break;
                }
            }
            let step = text[pos..].chars().next().map_or(1, char::len_utf8);
            match matched {
                Some((end, groups)) => {
                    out.push(groups);
                    pos = if end > pos { end } else { pos + step };
                }
                None => pos += step,
            }
        }
        out
    }
}

// PORT-NOTE: the JS patterns have the `i` flag; without the `u` flag it never folds a non-ASCII letter onto an ASCII
// one, so the classes below spell both cases out rather than use the regex crate's Unicode `(?i)`.
fn ascii_alphanumeric(c: char) -> bool {
    c.is_ascii_alphanumeric()
}
fn ascii_digit(c: char) -> bool {
    c.is_ascii_digit()
}
fn ascii_hex(c: char) -> bool {
    c.is_ascii_hexdigit()
}

/// A PlayStation-family serial anywhere in a text: four letters, five digits, separators allowed (SLUS_207.77).
/// JS: `/(?<![A-Z0-9])([SUNBP][A-Z]{3})[-_ .]?(\d{3})[._ ]?(\d{2})(?![0-9])/gi`.
static SERIAL_IN_NAME: LazyLock<BoundedPattern> = LazyLock::new(|| {
    BoundedPattern::new(
        &[r"^([SUNBPsunbp][A-Za-z]{3})[-_ .]?([0-9]{3})[._ ]?([0-9]{2})"],
        ascii_alphanumeric,
        ascii_digit,
    )
});
/// A GameCube / Wii GameID in brackets ([GALE01], (RMGE01)); upper case only, so (Europe) is not one.
static GAMECUBE_IN_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[(]([A-Z][A-Z0-9]{5})[\])]").expect("valid regex"));
static GAMECUBE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9]{5}$").expect("valid regex"));
/// JS: `/(?<![0-9A-F])(0004[0-9A-F]{12})(?![0-9A-F])/gi`.
static N3DS_IN_NAME: LazyLock<BoundedPattern> =
    LazyLock::new(|| BoundedPattern::new(&[r"^(0004[0-9A-Fa-f]{12})"], ascii_hex, ascii_hex));
/// JS: `/(?<![0-9A-F])(01[0-9A-F]{14})(?![0-9A-F])/gi`.
static SWITCH_IN_NAME: LazyLock<BoundedPattern> =
    LazyLock::new(|| BoundedPattern::new(&[r"^(01[0-9A-Fa-f]{14})"], ascii_hex, ascii_hex));
/// JS: `/(?<![A-Z0-9])(MK-?5\d{4}|T-?\d{4,5}[A-Z]?|HDR-?\d{4})(?![0-9])/gi`. The `T` numbers are listed the way the
/// greedy `\d{4,5}[A-Z]?` backtracks: five digits before four, with the letter before without.
static DREAMCAST_IN_NAME: LazyLock<BoundedPattern> = LazyLock::new(|| {
    BoundedPattern::new(
        &[
            r"^([Mm][Kk]-?5[0-9]{4})",
            r"^([Tt]-?[0-9]{5}[A-Za-z])",
            r"^([Tt]-?[0-9]{5})",
            r"^([Tt]-?[0-9]{4}[A-Za-z])",
            r"^([Tt]-?[0-9]{4})",
            r"^([Hh][Dd][Rr]-?[0-9]{4})",
        ],
        ascii_alphanumeric,
        ascii_digit,
    )
});

fn is_separator(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// Node's `path.basename(name)`.
fn node_basename(name: &str) -> &str {
    let mut rest = name;
    if cfg!(windows) {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            rest = &rest[2..];
        }
    }
    let trimmed = rest.trim_end_matches(is_separator);
    match trimmed.rfind(is_separator) {
        Some(at) => &trimmed[at + 1..],
        None => trimmed,
    }
}

/// Node's `path.extname` of a base name: from its last dot, none when that dot starts the name.
fn node_extname(base: &str) -> &str {
    match base.rfind('.') {
        None | Some(0) => "",
        Some(_) if base == ".." => "",
        Some(at) => &base[at..],
    }
}

/// `basename(name, extname(name))`.
fn node_stem(name: &str) -> &str {
    let base = node_basename(name);
    let ext = node_extname(base);
    if !ext.is_empty() && base.len() > ext.len() {
        &base[..base.len() - ext.len()]
    } else {
        base
    }
}

/// The ids of `kind` in a file or folder name (or any text).
pub fn ids_from_name(name: &str, kind: GameIdKind) -> Vec<String> {
    let mut out: IndexSet<String> = IndexSet::new();
    match kind {
        GameIdKind::Serial => {
            for m in SERIAL_IN_NAME.match_all(name) {
                out.insert(format!("{}-{}{}", m[0], m[1], m[2]).to_uppercase());
            }
        }
        GameIdKind::Gamecube => {
            for m in GAMECUBE_IN_NAME.captures_iter(name) {
                out.insert(m[1].to_string());
            }
            // A dump named after its GameID alone (GALE01.iso).
            let stem = node_stem(name);
            if GAMECUBE_ID.is_match(stem) && stem.chars().any(|c| c.is_ascii_digit()) {
                out.insert(stem.to_string());
            }
        }
        GameIdKind::N3ds => {
            for m in N3DS_IN_NAME.match_all(name) {
                out.insert(m[0].to_uppercase());
            }
        }
        GameIdKind::Switch => {
            for m in SWITCH_IN_NAME.match_all(name) {
                out.insert(m[0].to_uppercase());
            }
        }
        GameIdKind::Dreamcast => {
            for m in DREAMCAST_IN_NAME.match_all(name) {
                out.insert(m[0].to_uppercase());
            }
        }
    }
    out.into_iter().collect()
}

/// JavaScript's `\s` (the regex crate's leaves out U+FEFF and takes U+0085).
const JS_SPACE: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

/// JS: `/^\s*BOOT2?\s*=\s*cdrom0?:\\*([^\s;]+)/im` (`R`: a lone CR starts a line too, as in JS).
static SYSTEM_CNF_BOOT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?mR)^[{s}]*[Bb][Oo][Oo][Tt]2?[{s}]*=[{s}]*[Cc][Dd][Rr][Oo][Mm]0?:\\*([^{s};]+)",
        s = JS_SPACE
    ))
    .expect("valid regex")
});

/// The serial a PlayStation / PS2 SYSTEM.CNF boots (BOOT2 = cdrom0:\SLUS_207.77;1 → SLUS-20777); None when none.
pub fn serial_from_system_cnf(text: &str) -> Option<String> {
    let boot = SYSTEM_CNF_BOOT.captures(text)?;
    let file = boot[1].rsplit(['\\', '/']).next().unwrap_or("");
    ids_from_name(file, GameIdKind::Serial).into_iter().next()
}

// ---------------------------------------------------------------------------
// Reading images

/// Reads up to `length` bytes at `offset` (fewer at the end of the image).
pub type ReadAt = Arc<dyn Fn(u64, usize) -> BoxFuture<'static, io::Result<Vec<u8>>> + Send + Sync>;

/// A slice of a CHD's decompressed image, as the Xbox helper's `read` command gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChdSlice {
    /// 'cd', 'dvd', 'gd-rom', 'hdd' or 'unknown'.
    pub classification: String,
    pub image_bytes: u64,
    pub data: Vec<u8>,
}

impl From<ChdReadResult> for ChdSlice {
    fn from(read: ChdReadResult) -> Self {
        ChdSlice {
            classification: read.classification,
            image_bytes: read.image_bytes,
            data: read.data,
        }
    }
}

/// Reads a slice of a CHD's decompressed image (path, offset, length); None when it cannot (no helper, not a CHD).
/// A reader that fails counts as one that did not answer.
pub type ChdReader = Arc<
    dyn Fn(PathBuf, u64, u64) -> BoxFuture<'static, anyhow::Result<Option<ChdSlice>>> + Send + Sync,
>;

const SECTOR: usize = 2048;
const RAW_SECTOR: usize = 2352;
/// A CD CHD's frame: the raw sector and its subcode.
const CHD_CD_FRAME: usize = 2448;
const SYNC: [u8; 12] = [0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0];
/// Directories and files read from a disc's file system are small; anything bigger is not what we look for.
const MAX_DIR_BYTES: usize = 256 * 1024;
const MAX_FILE_BYTES: u32 = 64 * 1024;
/// `Number.MAX_SAFE_INTEGER`: Node refuses to read at a position past it.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// `buffer.toString('latin1')`.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

/// `buffer.toString('latin1', start, end)`, both clamped to the buffer.
fn latin1_range(bytes: &[u8], start: usize, end: usize) -> String {
    let end = end.min(bytes.len());
    let start = start.min(end);
    latin1(&bytes[start..end])
}

/// `buffer.readUInt32LE(at)`: an error when out of range (Node throws).
fn u32_le(data: &[u8], at: usize) -> io::Result<u32> {
    data.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(out_of_range)
}

fn u32_be(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn out_of_range() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "read out of range")
}

/// The file's ReadAt. The file closes when the last copy of it is dropped.
pub(crate) async fn file_reader(path: &Path) -> io::Result<ReadAt> {
    let handle = Arc::new(tokio::sync::Mutex::new(tokio::fs::File::open(path).await?));
    let reader: ReadAt = Arc::new(
        move |offset: u64, length: usize| -> BoxFuture<'static, io::Result<Vec<u8>>> {
            let handle = handle.clone();
            async move {
                if length == 0 {
                    return Ok(Vec::new());
                }
                let mut file = handle.lock().await;
                file.seek(SeekFrom::Start(offset)).await?;
                let mut buf = vec![0u8; length];
                let mut read = 0usize;
                while read < length {
                    let n = file.read(&mut buf[read..]).await?;
                    if n == 0 {
                        break;
                    }
                    read += n;
                }
                buf.truncate(read);
                Ok(buf)
            }
            .boxed()
        },
    );
    Ok(reader)
}

/// A disc's 2048-byte user data sectors, however the image stores them.
///
/// `frame` == SECTOR: plain 2048-byte sectors (an ISO, a DVD CHD). Else raw CD frames (a .bin's 2352 bytes, a CD
/// CHD's 2448): the user data of each starts after its sync and header (16 bytes for Mode 1, 24 for Mode 2 Form 1).
/// A frame without sync holds the 2048 bytes at its start (a CHD's cooked Mode 1 track).
#[derive(Clone)]
struct SectorRead {
    read: ReadAt,
    frame: usize,
}

impl SectorRead {
    async fn sectors(&self, lba: u64, count: usize) -> io::Result<Vec<u8>> {
        let frame = self.frame;
        let data = (self.read)(lba * frame as u64, count * frame).await?;
        if frame == SECTOR {
            return Ok(data);
        }
        let mut parts: Vec<u8> = Vec::with_capacity(count * SECTOR);
        for i in 0..count {
            let start = (i * frame).min(data.len());
            let end = ((i + 1) * frame).min(data.len());
            let f = &data[start..end];
            if f.len() < SECTOR {
                break;
            }
            let synced = f[..12] == SYNC;
            let at = if !synced {
                0
            } else if f[15] == 2 {
                24
            } else {
                16
            };
            parts.extend_from_slice(&f[at..(at + SECTOR).min(f.len())]);
        }
        Ok(parts)
    }
}

/// The disc's sectors when it holds an ISO 9660 volume (its descriptor at sector 16), cooked or raw; else None.
async fn iso9660_sectors(read: &ReadAt, frames: &[usize]) -> io::Result<Option<SectorRead>> {
    for &frame in frames {
        let sectors = SectorRead {
            read: read.clone(),
            frame,
        };
        let pvd = sectors.sectors(16, 1).await?;
        if pvd.len() >= 6 && pvd[0] == 1 && &pvd[1..6] == b"CD001" {
            return Ok(Some(sectors));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy)]
struct IsoEntry {
    lba: u32,
    size: u32,
    dir: bool,
}

static ISO_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r";[0-9]+$").expect("valid regex"));

async fn iso_dir(
    sectors: &SectorRead,
    lba: u32,
    size: u32,
) -> io::Result<HashMap<String, IsoEntry>> {
    let mut out: HashMap<String, IsoEntry> = HashMap::new();
    let length = (size as usize).min(MAX_DIR_BYTES);
    let data = sectors
        .sectors(u64::from(lba), length.div_ceil(SECTOR))
        .await?;
    let mut at = 0usize;
    while at < length.min(data.len()) {
        let len = data[at] as usize;
        if len == 0 {
            // Records never cross a sector; the rest of this one is padding.
            at = (at / SECTOR + 1) * SECTOR;
            continue;
        }
        if at + 33 > data.len() || len < 34 {
            break;
        }
        let name_len = data[at + 32] as usize;
        let name = latin1_range(&data, at + 33, at + 33 + name_len);
        let name = ISO_VERSION.replace(&name, "").to_uppercase();
        // The first name byte 0 or 1 alone: the folder itself and its parent.
        let first = data.get(at + 33).copied();
        if name_len > 1 || (first != Some(0) && first != Some(1)) {
            out.insert(
                name,
                IsoEntry {
                    lba: u32_le(&data, at + 2)?,
                    size: u32_le(&data, at + 10)?,
                    dir: (data[at + 25] & 2) != 0,
                },
            );
        }
        at += len;
    }
    Ok(out)
}

/// A small file of an ISO 9660 disc by its path (`["PSP_GAME", "PARAM.SFO"]`), or None.
async fn iso_file(sectors: &SectorRead, path: &[&str]) -> io::Result<Option<Vec<u8>>> {
    let pvd = sectors.sectors(16, 1).await?;
    if pvd.len() < 190 {
        return Ok(None);
    }
    let mut dir = IsoEntry {
        lba: u32_le(&pvd, 156 + 2)?,
        size: u32_le(&pvd, 156 + 10)?,
        dir: true,
    };
    for (i, part) in path.iter().enumerate() {
        let entries = iso_dir(sectors, dir.lba, dir.size).await?;
        let Some(entry) = entries.get(&part.to_uppercase()).copied() else {
            return Ok(None);
        };
        if i < path.len() - 1 {
            if !entry.dir {
                return Ok(None);
            }
            dir = entry;
            continue;
        }
        if entry.dir || entry.size > MAX_FILE_BYTES {
            return Ok(None);
        }
        let mut data = sectors
            .sectors(u64::from(entry.lba), (entry.size as usize).div_ceil(SECTOR))
            .await?;
        data.truncate(entry.size as usize);
        return Ok(Some(data));
    }
    Ok(None)
}

/// The PlayStation / PS2 / PSP ids of an ISO 9660 disc.
async fn play_station_disc_ids(sectors: &SectorRead) -> io::Result<Vec<String>> {
    let mut ids: IndexSet<String> = IndexSet::new();
    let cnf = iso_file(sectors, &["SYSTEM.CNF"]).await?;
    if let Some(serial) = cnf.and_then(|cnf| serial_from_system_cnf(&latin1(&cnf))) {
        ids.insert(serial);
    }
    if let Some(umd) = iso_file(sectors, &["UMD_DATA.BIN"]).await? {
        let text = latin1(&umd);
        let first = text.split('|').next().unwrap_or("");
        for id in ids_from_name(first, GameIdKind::Serial) {
            ids.insert(id);
        }
    }
    if ids.is_empty() {
        let sfo = iso_file(sectors, &["PSP_GAME", "PARAM.SFO"]).await?;
        let disc = sfo.and_then(|sfo| sfo_string(&sfo, "DISC_ID"));
        if let Some(disc) = disc.filter(|disc| !disc.is_empty()) {
            for id in ids_from_name(&disc, GameIdKind::Serial) {
                ids.insert(id);
            }
        }
    }
    Ok(ids.into_iter().collect())
}

/// The GameID in a GameCube / Wii disc header (its magic at 0x1C or 0x18), or None.
pub fn game_cube_header_id(header: &[u8]) -> Option<String> {
    if header.len() < 0x20 {
        return None;
    }
    let gc = u32_be(header, 0x1c) == Some(0xc233_9f3d);
    let wii = u32_be(header, 0x18) == Some(0x5d1c_9ea3);
    if !gc && !wii {
        return None;
    }
    let id = latin1_range(header, 0, 6);
    GAMECUBE_ID.is_match(&id).then_some(id)
}

/// The disc header of a GameCube / Wii image: plain (ISO, GCM), RVZ / WIA, WBFS or Dolphin's CISO.
async fn game_cube_image_id(read: &ReadAt) -> io::Result<Option<String>> {
    let head = read(0, 0xd8).await?;
    if head.len() < 0x20 {
        return Ok(None);
    }
    let magic = &head[0..4];
    if (magic == b"RVZ\x01" || magic == b"WIA\x01") && head.len() >= 0x58 + 0x20 {
        // Header 1 (0x48 bytes), then header 2: four u32 fields and the disc's first 0x80 bytes.
        return Ok(game_cube_header_id(&head[0x58..]));
    }
    if magic == b"WBFS" {
        // The first disc's header copy is one hard disk sector in; its size is 1 << byte 8.
        let shift = head[8];
        if !(9..=16).contains(&shift) {
            return Ok(None);
        }
        return Ok(game_cube_header_id(&read(1u64 << shift, 0x20).await?));
    }
    if magic == b"CISO" {
        // Dolphin's CISO: a 0x8000-byte header (block size, then a used-block map); the used blocks follow in order.
        return Ok(if head[8] == 1 {
            game_cube_header_id(&read(0x8000, 0x20).await?)
        } else {
            None
        });
    }
    Ok(game_cube_header_id(&head))
}

/// `inflateRawSync(data, { maxOutputLength: block_size })`, or nothing when the block is not one whole deflate
/// stream of at most that many bytes.
fn inflate_raw(data: &[u8], block_size: usize) -> Vec<u8> {
    let mut inflater = flate2::Decompress::new(false);
    // Room past the limit, so a stream that fills it exactly still reaches its end marker.
    let mut out: Vec<u8> = Vec::with_capacity(block_size + 64);
    match inflater.decompress_vec(data, &mut out, flate2::FlushDecompress::Finish) {
        Ok(flate2::Status::StreamEnd) if out.len() <= block_size => out,
        _ => Vec::new(),
    }
}

/// One block of a CSO, plain.
async fn cso_block(
    read: &ReadAt,
    i: u64,
    blocks: u64,
    block_size: u32,
    align: u8,
) -> io::Result<Vec<u8>> {
    if i >= blocks {
        return Ok(Vec::new());
    }
    let raw = read(0x18 + i * 4, 8).await?;
    if raw.len() < 8 {
        return Ok(Vec::new());
    }
    let a = u32_le(&raw, 0)?;
    let b = u32_le(&raw, 4)?;
    // As JS numbers: the alignment shift is a byte of the file, and may be anything.
    let scale = 2f64.powi(i32::from(align));
    let start = f64::from(a & 0x7fff_ffff) * scale;
    let end = f64::from(b & 0x7fff_ffff) * scale;
    let size = (end - start).min(f64::from(block_size) + 1024.0);
    if size <= 0.0 {
        return Ok(Vec::new());
    }
    if start > MAX_SAFE_INTEGER {
        return Err(out_of_range());
    }
    let mut data = read(start as u64, size as usize).await?;
    if a & 0x8000_0000 != 0 {
        data.truncate(block_size as usize);
        return Ok(data);
    }
    Ok(inflate_raw(&data, block_size as usize))
}

/// A PSP / PS2 CSO (v1: zlib blocks): its plain image, read through the block index.
async fn cso_reader(read: &ReadAt) -> io::Result<Option<ReadAt>> {
    let head = read(0, 0x18).await?;
    if head.len() < 0x18 || &head[0..4] != b"CISO" {
        return Ok(None);
    }
    let mut total_bytes = [0u8; 8];
    total_bytes.copy_from_slice(&head[8..16]);
    let total = u64::from_le_bytes(total_bytes);
    let block_size = u32_le(&head, 16)?;
    let version = head[20];
    let align = head[21];
    if version > 1 || (block_size as usize) < SECTOR || block_size > (1 << 20) || total == 0 {
        return Ok(None);
    }
    let blocks = total.div_ceil(u64::from(block_size));
    let read = read.clone();
    let reader: ReadAt = Arc::new(
        move |offset: u64, length: usize| -> BoxFuture<'static, io::Result<Vec<u8>>> {
            let read = read.clone();
            async move {
                let mut parts: Vec<u8> = Vec::new();
                let mut at = offset;
                let end = offset.saturating_add(length as u64).min(total);
                while at < end {
                    let i = at / u64::from(block_size);
                    let data = cso_block(&read, i, blocks, block_size, align).await?;
                    if data.is_empty() {
                        break;
                    }
                    let from = (at - i * u64::from(block_size)) as usize;
                    let to = data
                        .len()
                        .min(from.saturating_add((end - at).min(usize::MAX as u64) as usize));
                    if from >= to {
                        break;
                    }
                    parts.extend_from_slice(&data[from..to]);
                    at += (to - from) as u64;
                }
                Ok(parts)
            }
            .boxed()
        },
    );
    Ok(Some(reader))
}

/// Set while reading an image when a read could not be done (a CHD the helper did not answer for).
#[derive(Clone, Default)]
struct ReadState {
    incomplete: Arc<AtomicBool>,
    /// The lookup's deadline: once aborted, no further read is made and the result is incomplete.
    signal: Option<CancellationToken>,
}

impl ReadState {
    fn aborted(&self) -> bool {
        self.signal.as_ref().is_some_and(|s| s.is_cancelled())
    }

    fn set_incomplete(&self) {
        self.incomplete.store(true, Ordering::SeqCst);
    }
}

/// `task`, or None as soon as `signal` aborts (the task itself is left to finish on its own). A task that fails
/// answers None.
async fn until_aborted<T: Send + 'static>(
    task: BoxFuture<'static, anyhow::Result<Option<T>>>,
    signal: Option<&CancellationToken>,
) -> Option<T> {
    let Some(signal) = signal else {
        return task.await.ok().flatten();
    };
    // Spawned, so that it goes on by itself once it is no longer waited for (a dropped future would stop).
    let handle = crate::main_process::spawn_awaited(task);
    tokio::select! {
        _ = signal.cancelled() => None,
        joined = handle => joined.ok().and_then(Result::ok).flatten(),
    }
}

const CHD_CHUNK: u64 = 256 * 1024;

/// A CHD read through `read_chd` in 256 KB slices (kept), as a plain ReadAt over its decompressed image.
struct ChdImage {
    path: PathBuf,
    read_chd: ChdReader,
    state: ReadState,
    /// Held while a slice is read: a second reader of the same slice waits for the first one's answer.
    chunks: tokio::sync::Mutex<HashMap<u64, Option<Arc<ChdSlice>>>>,
}

impl ChdImage {
    fn new(path: &Path, read_chd: ChdReader, state: ReadState) -> Arc<Self> {
        Arc::new(ChdImage {
            path: path.to_path_buf(),
            read_chd,
            state,
            chunks: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Slice `i`. `capped`: one not read yet is not read once 64 are kept.
    async fn chunk(&self, i: u64, capped: bool) -> Option<Arc<ChdSlice>> {
        let mut chunks = self.chunks.lock().await;
        if let Some(hit) = chunks.get(&i) {
            return hit.clone();
        }
        // 64 slices (16 MB) is far more than a file system lookup needs; past it, the image is not worth reading.
        if capped && chunks.len() >= 64 {
            return None;
        }
        // Past the deadline no read starts, and one under way is no longer waited for.
        let slice = if self.state.aborted() {
            None
        } else {
            until_aborted(
                (self.read_chd)(self.path.clone(), i * CHD_CHUNK, CHD_CHUNK),
                self.state.signal.as_ref(),
            )
            .await
        };
        // No answer (helper missing, stuck, the file locked, the deadline): not the final word on this game.
        if slice.is_none() {
            self.state.set_incomplete();
        }
        let slice = slice.map(Arc::new);
        chunks.insert(i, slice.clone());
        slice
    }

    async fn classification(&self) -> Option<String> {
        self.chunk(0, false)
            .await
            .map(|slice| slice.classification.clone())
    }

    async fn read(&self, offset: u64, length: usize) -> Vec<u8> {
        let mut parts: Vec<u8> = Vec::new();
        let mut at = offset;
        let end = offset.saturating_add(length as u64);
        while at < end {
            let i = at / CHD_CHUNK;
            let Some(slice) = self.chunk(i, true).await else {
                break;
            };
            let from = (at - i * CHD_CHUNK) as usize;
            let to = slice
                .data
                .len()
                .min(from.saturating_add((end - at).min(usize::MAX as u64) as usize));
            if from >= to {
                break;
            }
            parts.extend_from_slice(&slice.data[from..to]);
            at += (to - from) as u64;
        }
        parts
    }

    fn read_at(self: &Arc<Self>) -> ReadAt {
        let image = self.clone();
        Arc::new(
            move |offset: u64, length: usize| -> BoxFuture<'static, io::Result<Vec<u8>>> {
                let image = image.clone();
                async move { Ok(image.read(offset, length).await) }.boxed()
            },
        )
    }
}

/// A CHD's decompressed image as a plain ReadAt, read through `read_chd`. What cannot be read comes back empty.
pub(crate) fn chd_file_reader(path: &Path, read_chd: ChdReader) -> ReadAt {
    ChdImage::new(path, read_chd, ReadState::default()).read_at()
}

static DREAMCAST_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z0-9][A-Z0-9-]{3,9}$").expect("valid regex"));

/// JS `String.prototype.trim`'s white space.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| {
        matches!(
            c,
            '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
                ..='\u{200A}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202F}'
                    | '\u{205F}'
                    | '\u{3000}'
                    | '\u{FEFF}'
        )
    })
}

/// The product number in a Dreamcast IP.BIN ("SEGA SEGAKATANA" at its start; the number at 0x40).
pub fn dreamcast_ip_bin_id(data: &[u8]) -> Option<String> {
    for at in [0usize, 16, 24] {
        if data.len() < at + 0x50 {
            continue;
        }
        if &data[at..at + 15] != b"SEGA SEGAKATANA" {
            continue;
        }
        let text = latin1_range(data, at + 0x40, at + 0x4a);
        let id = js_trim(&text).to_uppercase();
        return DREAMCAST_ID.is_match(&id).then_some(id);
    }
    None
}

/// The title id in a 3DS cartridge (NCSD: media id at 0x108) or NCCH (program id at 0x118) header.
pub fn n3ds_header_id(head: &[u8]) -> Option<String> {
    if head.len() < 0x120 {
        return None;
    }
    let at = match &head[0x100..0x104] {
        b"NCSD" => 0x108,
        b"NCCH" => 0x118,
        _ => return None,
    };
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&head[at..at + 8]);
    let id = format!("{:016X}", u64::from_le_bytes(raw));
    id.starts_with("0004").then_some(id)
}

/// What [`image_ids_checked`] and [`GameIdReader::ids_checked`] answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageIdsChecked {
    pub ids: Vec<String>,
    pub complete: bool,
}

/// The ids the image itself holds (see the top of this file); empty when it holds none we read.
pub async fn image_ids(
    path: impl AsRef<Path>,
    kind: GameIdKind,
    read_chd: Option<ChdReader>,
) -> Vec<String> {
    image_ids_checked(path, kind, read_chd, None).await.ids
}

/// image_ids, and whether every read it needed was answered (false: try again later rather than keep the result).
/// Once `signal` aborts (a deadline), the reads left are skipped and the result, what was read so far, is incomplete.
pub async fn image_ids_checked(
    path: impl AsRef<Path>,
    kind: GameIdKind,
    read_chd: Option<ChdReader>,
    signal: Option<CancellationToken>,
) -> ImageIdsChecked {
    let state = ReadState {
        incomplete: Arc::new(AtomicBool::new(false)),
        signal,
    };
    let ids = read_image_ids(
        path.as_ref().to_path_buf(),
        kind,
        read_chd,
        0,
        state.clone(),
    )
    .await;
    ImageIdsChecked {
        ids,
        complete: !state.incomplete.load(Ordering::SeqCst),
    }
}

/// The discs of a multi-disc .m3u read for their ids, at most.
const MAX_M3U_DISCS: usize = 8;

/// `extname(path).toLowerCase()`.
fn ext_lower(path: &Path) -> String {
    match path.file_name() {
        Some(name) => node_extname(&name.to_string_lossy()).to_lowercase(),
        None => String::new(),
    }
}

fn read_image_ids(
    path: PathBuf,
    kind: GameIdKind,
    read_chd: Option<ChdReader>,
    depth: u32,
    state: ReadState,
) -> BoxFuture<'static, Vec<String>> {
    async move {
        if state.aborted() {
            state.set_incomplete();
            return Vec::new();
        }
        let ext = ext_lower(&path);
        // Sheets: the files they list. A .cue's tracks and a .gdi's: the first that gives an id. An .m3u's discs:
        // every disc's ids (a multi-disc game's texture folder may be named after any of its discs).
        if (ext == ".cue" || ext == ".m3u" || ext == ".gdi") && depth < 2 {
            let st = tokio::fs::metadata(&path).await.ok();
            if !st.is_some_and(|st| st.is_file() && st.len() <= 256 * 1024) {
                return Vec::new();
            }
            let text = match tokio::fs::read(&path).await {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(_) => String::new(),
            };
            // Node's dirname of a bare file name is '.'.
            let base: PathBuf = match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                _ => PathBuf::from("."),
            };
            if ext == ".m3u" {
                let mut out: IndexSet<String> = IndexSet::new();
                for disc in parse_m3u(&text, &base).into_iter().take(MAX_M3U_DISCS) {
                    let ids = read_image_ids(
                        PathBuf::from(disc),
                        kind,
                        read_chd.clone(),
                        depth + 1,
                        state.clone(),
                    )
                    .await;
                    out.extend(ids);
                }
                return out.into_iter().collect();
            }
            let refs: Vec<PathBuf> = if ext == ".cue" {
                parse_cue_files(&text, &base)
                    .into_iter()
                    .map(PathBuf::from)
                    .collect()
            } else {
                gdi_tracks(&text, &base)
            };
            for track in refs.into_iter().take(8) {
                let ids =
                    read_image_ids(track, kind, read_chd.clone(), depth + 1, state.clone()).await;
                if !ids.is_empty() {
                    return ids;
                }
            }
            return Vec::new();
        }

        if ext == ".chd" {
            let Some(read_chd) = read_chd else {
                return Vec::new();
            };
            let chd = ChdImage::new(&path, read_chd, state.clone());
            let Some(classification) = chd.classification().await else {
                return Vec::new();
            };
            let read = chd.read_at();
            if kind == GameIdKind::Serial {
                // A CD's frames hold the sector and its subcode, a DVD's sectors are plain; a CHD classified
                // neither (an older or unusual one) is tried both ways, as the volume descriptor tells which fits.
                let frames: &[usize] = match classification.as_str() {
                    "cd" => &[CHD_CD_FRAME],
                    "dvd" => &[SECTOR],
                    "gd-rom" => &[],
                    _ => &[SECTOR, CHD_CD_FRAME],
                };
                if frames.is_empty() {
                    return Vec::new();
                }
                // A CHD read never fails (a slice that is not answered ends the data).
                return match iso9660_sectors(&read, frames).await {
                    Ok(Some(sectors)) => play_station_disc_ids(&sectors).await.unwrap_or_default(),
                    _ => Vec::new(),
                };
            }
            // The header check validates the disc's magic, so any CHD that is not a CD is worth it.
            if kind == GameIdKind::Gamecube && classification != "cd" && classification != "gd-rom"
            {
                let head = chd.read(0, 0x20).await;
                return game_cube_header_id(&head).into_iter().collect();
            }
            return Vec::new();
        }

        let file: ReadAt = {
            match tokio::fs::metadata(&path).await {
                Ok(st) if st.is_file() => {}
                _ => return Vec::new(),
            }
            match file_reader(&path).await {
                Ok(file) => file,
                Err(_) => return Vec::new(),
            }
        };
        // Any read that fails (or a header cut short): nothing from this image.
        let read: io::Result<Vec<String>> = async {
            match kind {
                GameIdKind::Serial => {
                    if ext == ".pbp" {
                        let head = file(0, 0x28).await?;
                        if head.len() < 0x28 || &head[0..4] != b"\0PBP" {
                            return Ok(Vec::new());
                        }
                        let from = u32_le(&head, 8)?;
                        let to = u32_le(&head, 12)?;
                        if to <= from || to - from > MAX_FILE_BYTES {
                            return Ok(Vec::new());
                        }
                        let sfo = file(u64::from(from), (to - from) as usize).await?;
                        let disc = sfo_string(&sfo, "DISC_ID").filter(|disc| !disc.is_empty());
                        return Ok(match disc {
                            Some(disc) => ids_from_name(&disc, GameIdKind::Serial),
                            None => Vec::new(),
                        });
                    }
                    // PSP CSOs are named .cso or .ciso; cso_reader checks the CISO header, so anything else reads
                    // as a plain image.
                    let cso = if ext == ".cso" || ext == ".ciso" {
                        cso_reader(&file).await?
                    } else {
                        None
                    };
                    let frames: &[usize] = if cso.is_some() {
                        &[SECTOR]
                    } else {
                        &[SECTOR, RAW_SECTOR]
                    };
                    let read = cso.unwrap_or_else(|| file.clone());
                    match iso9660_sectors(&read, frames).await? {
                        Some(sectors) => play_station_disc_ids(&sectors).await,
                        None => Ok(Vec::new()),
                    }
                }
                GameIdKind::Gamecube => Ok(game_cube_image_id(&file).await?.into_iter().collect()),
                GameIdKind::N3ds => {
                    Ok(n3ds_header_id(&file(0, 0x120).await?).into_iter().collect())
                }
                GameIdKind::Dreamcast => Ok(dreamcast_ip_bin_id(&file(0, 0x80).await?)
                    .into_iter()
                    .collect()),
                GameIdKind::Switch => Ok(Vec::new()),
            }
        }
        .await;
        read.unwrap_or_default()
    }
    .boxed()
}

/// JS: `/^\s*(\d+)\s+\d+\s+\d+\s+\d+\s+(?:"([^"]+)"|(\S+))/`.
static GDI_TRACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"^[{s}]*([0-9]+)[{s}]+[0-9]+[{s}]+[0-9]+[{s}]+[0-9]+[{s}]+(?:"([^"]+)"|([^{s}]+))"#,
        s = JS_SPACE
    ))
    .expect("valid regex")
});

/// The track files of a Dreamcast .gdi, the high-density data track (track 3) first.
fn gdi_tracks(text: &str, base_dir: &Path) -> Vec<PathBuf> {
    let mut third: Vec<PathBuf> = Vec::new();
    let mut others: Vec<PathBuf> = Vec::new();
    for line in text.split('\n').skip(1) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(m) = GDI_TRACK.captures(line) else {
            continue;
        };
        let Some(name) = m.get(2).or_else(|| m.get(3)) else {
            continue;
        };
        let file = resolve(base_dir.join(name.as_str()));
        // `Number(m[1]) === 3`.
        if m[1].parse::<f64>() == Ok(3.0) {
            third.push(file);
        } else {
            others.push(file);
        }
    }
    third.extend(others);
    third
}

/// How long a game's ids read without every answer (create_game_id_reader) are kept.
const INCOMPLETE_CACHE_MS: i64 = 60_000;

struct CachedIds {
    size: u64,
    mtime_ms: f64,
    ids: Vec<String>,
    expires: Option<i64>,
}

/// What [`create_game_id_reader`] makes.
pub struct GameIdReader {
    read_chd: Option<ChdReader>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// In insertion order: the oldest entry goes first.
    cache: Mutex<IndexMap<String, CachedIds>>,
}

impl GameIdReader {
    pub async fn ids(&self, rom_path: impl AsRef<Path>, kind: GameIdKind) -> Vec<String> {
        self.ids_checked(rom_path, kind, None).await.ids
    }

    /// ids, and whether the image was read in full. With a `signal` (a deadline), the image reads stop when it
    /// aborts: the ids in the file and folder names are always kept, and the incomplete result is cached briefly
    /// only.
    pub async fn ids_checked(
        &self,
        rom_path: impl AsRef<Path>,
        kind: GameIdKind,
        signal: Option<CancellationToken>,
    ) -> ImageIdsChecked {
        let rom_path = rom_path.as_ref();
        let st = tokio::fs::metadata(rom_path).await.ok();
        let key = format!(
            "{}|{}",
            kind.as_str(),
            resolve(rom_path).to_string_lossy().to_lowercase()
        );
        if let Some(st) = &st {
            let cache = self.cache.lock();
            if let Some(hit) = cache.get(&key) {
                if hit.size == st.len()
                    && hit.mtime_ms == st.mtime_ms()
                    && hit.expires.is_none_or(|expires| (self.now)() < expires)
                {
                    return ImageIdsChecked {
                        ids: hit.ids.clone(),
                        complete: hit.expires.is_none(),
                    };
                }
            }
        }
        let mut out: IndexSet<String> = IndexSet::new();
        let mut complete = true;
        if st.as_ref().is_some_and(|st| st.is_file()) {
            let read = image_ids_checked(rom_path, kind, self.read_chd.clone(), signal).await;
            complete = read.complete;
            out.extend(read.ids);
        }
        let file_name = |path: Option<&Path>| -> String {
            path.and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        for name in [file_name(Some(rom_path)), file_name(rom_path.parent())] {
            out.extend(ids_from_name(&name, kind));
        }
        let ids: Vec<String> = out.into_iter().collect();
        if let Some(st) = &st {
            let mut cache = self.cache.lock();
            cache.shift_remove(&key);
            if cache.len() >= 2000 {
                cache.shift_remove_index(0);
            }
            cache.insert(
                key,
                CachedIds {
                    size: st.len(),
                    mtime_ms: st.mtime_ms(),
                    ids: ids.clone(),
                    expires: if complete {
                        None
                    } else {
                        Some((self.now)() + INCOMPLETE_CACHE_MS)
                    },
                },
            );
        }
        ImageIdsChecked { ids, complete }
    }
}

/// Every id of a ROM game: what its image holds (image_ids), then the ids in its file name and its folder's name.
/// Cached per file (path, size, last modified), so a game's set is cheap to build again. A result some read of which
/// went unanswered (the CHD helper missing or stuck) is kept for INCOMPLETE_CACHE_MS only, then read again.
///
/// `now`: the clock in milliseconds (default: the system's).
pub fn create_game_id_reader(
    read_chd: Option<ChdReader>,
    now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
) -> GameIdReader {
    GameIdReader {
        read_chd,
        now: now.unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
        cache: Mutex::new(IndexMap::new()),
    }
}
