// How many players a game takes, from the LaunchBox Games Database (gamesdb.launchbox-app.com), for the controller
// badge on a game's page (`metadata.localPlayers`), and the genres of ROM games (`metadata.launchboxGenres`, shown
// instead of the scraped genres; shared/genres.ts).
//
// LaunchBox publishes its whole database as one public download, Metadata.zip (about 110 MB, refreshed daily; the
// file the LaunchBox app itself reads). PlayOut downloads it at most once a month, streams Metadata.xml out of it
// and keeps a small index of the games with a player count (name, platform, MaxPlayers, Cooperative, Steam app) in
// userData (also the games with genres); the zip is deleted. Games are then matched locally: by Steam app id when the
// game has one, else by name on the game's own platform (the year closest to the game's when a name has several
// entries).
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, TimeZone, Utc};
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataLaunchboxGenres, GameMetadataLocalPlayers, PlayersProgress,
    PlayersProgressStage,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use super::hltb::{bundle_base, normalize_title, strip_edition};
use super::platform_ids::{platform_key_for_game, platform_name_for};
use super::review_scores::steam_app_for;
use crate::logger::Logger;
use crate::main_process::catch_panic_async;
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};
use crate::util::text::js_trim;

pub const LAUNCHBOX_METADATA_URL: &str = "https://gamesdb.launchbox-app.com/Metadata.zip";
pub const LAUNCHBOX_INDEX_FILE: &str = "launchbox-players.json";
/// The index is built again from a fresh download after this long.
pub const LAUNCHBOX_INDEX_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// After a failed download or build, the next try waits this long (a start in the meantime does not retry).
const RETRY_AFTER_FAILURE_MS: i64 = 6 * 60 * 60 * 1000;
/// 2: games with genres kept too (`genres`). An index of version 1 still serves player counts until rebuilt.
const INDEX_VERSION: i64 = 2;
const OLDEST_USABLE_INDEX_VERSION: i64 = 1;
const DOWNLOAD_TIMEOUT_MS: u64 = 20 * 60 * 1000;
const PROGRESS_INTERVAL_MS: u64 = 500;
/// A name match this many years newer than the game is another game of that name (Prey 2017 is not Prey 2006).
const MAX_YEAR_GAP: i64 = 2;
/// The lookup (about 30 MB for a big PC library) is let go this long after the last kick, and read from disk again
/// by the next one. Not after each pass: a pass that changes games kicks itself again through library:changed, and
/// background scraping kicks every few seconds, so freeing it at once would re-read the index file over and over.
pub const LOOKUP_IDLE_MS: u64 = 10 * 60 * 1000;

/// PlayOut platform keys (resources/systems/platform-ids.json) LaunchBox names differently.
fn mapped_launch_box_platforms(key: &str) -> Option<&'static [&'static str]> {
    Some(match key {
        "pc" => &["Windows", "MS-DOS", "Windows 3.X"],
        "pcwindows" => &["Windows", "Windows 3.X"],
        "steam" => &["Windows"],
        "dos" => &["MS-DOS"],
        "adam" => &["Coleco ADAM"],
        "android" => &["Android"],
        "arduboy" => &["Arduboy"],
        "atarist" => &["Atari ST"],
        "atarixe" => &["Atari XEGS", "Atari 800"],
        "atomiswave" => &["Sammy Atomiswave"],
        "bbcmicro" => &["BBC Microcomputer System"],
        "coco" => &["TRS-80 Color Computer"],
        "colecovision" => &["ColecoVision"],
        "dragon32" => &["Dragon 32/64"],
        "famicom" => &["Nintendo Entertainment System"],
        "gamecom" => &["Tiger Game.com"],
        "intellivision" => &["Mattel Intellivision"],
        "macintosh" => &["Apple Mac OS"],
        "mugen" => &["MUGEN"],
        "naomi" => &["Sega Naomi"],
        "neogeo" => &["SNK Neo Geo AES", "SNK Neo Geo MVS"],
        "odyssey2" => &["Magnavox Odyssey 2"],
        "openbor" => &["OpenBOR"],
        "oric" => &["Oric Atmos"],
        "pc88" => &["NEC PC-8801"],
        "pc98" => &["NEC PC-9801"],
        "pcengine" => &["NEC TurboGrafx-16"],
        "pcenginecd" => &["NEC TurboGrafx-CD"],
        "pico8" => &["PICO-8"],
        "plus4" => &["Commodore Plus 4"],
        "pokemini" => &["Nintendo Pokemon Mini"],
        "ps2" => &["Sony Playstation 2"],
        "ps3" => &["Sony Playstation 3"],
        "ps4" => &["Sony Playstation 4"],
        "ps5" => &["Sony Playstation 5"],
        "psp" => &["Sony PSP", "Sony PSP Minis"],
        "psvita" => &["Sony Playstation Vita"],
        "psx" => &["Sony Playstation"],
        "samcoupe" => &["SAM Coupé"],
        "scummvm" => &["ScummVM"],
        "sega32x" => &["Sega 32X"],
        "snes" => &["Super Nintendo Entertainment System"],
        "snes-msu1" => &["Super Nintendo Entertainment System"],
        "sufami" => &["Super Nintendo Entertainment System"],
        "supracan" => &["Funtech Super Acan"],
        "ti99" => &["Texas Instruments TI 99/4A"],
        "uzebox" => &["Uzebox"],
        "wasm4" => &["WASM-4"],
        "fmtowns" => &["Fujitsu FM Towns Marty"],
        "gameandwatch" => &["Nintendo Game & Watch"],
        "megadrive" => &["Sega Genesis"],
        "genesis" => &["Sega Genesis"],
        "megaduck" => &["Mega Duck"],
        "msx" => &["Microsoft MSX"],
        "msx2" => &["Microsoft MSX2"],
        "sgb" => &["Nintendo Game Boy"],
        "supergrafx" => &["PC Engine SuperGrafx"],
        "wonderswan" => &["WonderSwan"],
        "wonderswancolor" => &["WonderSwan Color"],
        "zx81" => &["Sinclair ZX-81"],
        _ => return None,
    })
}

/// The LaunchBox platform names a PlayOut platform key's games are listed under.
pub fn launch_box_platforms(platform_key: &str) -> Vec<String> {
    let key = js_trim(platform_key).to_lowercase();
    if let Some(mapped) = mapped_launch_box_platforms(&key) {
        return mapped.iter().map(|name| name.to_string()).collect();
    }
    // The other names in platform-ids.json are LaunchBox's own ("Nintendo 64", "Sega Saturn").
    match platform_name_for(&key) {
        Some(name) if !name.is_empty() => vec![name],
        _ => Vec::new(),
    }
}

/// One LaunchBox game with a player count or genres, as the index keeps it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchBoxGame {
    pub id: i64,
    pub name: String,
    pub platform: String,
    /// MaxPlayers; absent when LaunchBox has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    /// LaunchBox's genres (its Genres field, split at ';').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genres: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coop: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    /// Other names of the game (GameAlternateName).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchBoxIndexFile {
    pub version: i64,
    pub built_at: String,
    pub games: Vec<LaunchBoxGame>,
}

static DEC_ENTITY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&#([0-9]+);").expect("static regex"));
static HEX_ENTITY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)&#x([0-9a-f]+);").expect("static regex"));

/// `String.fromCodePoint(n)`.
///
/// PORT-NOTE: JS throws a RangeError for a number past U+10FFFF (which made the whole index build fail) and keeps a
/// lone surrogate as it is; a Rust string can hold neither, so both become U+FFFD and the build goes on.
fn code_point(digits: &str, radix: u32) -> String {
    u32::from_str_radix(digits, radix)
        .ok()
        .and_then(char::from_u32)
        .unwrap_or('\u{FFFD}')
        .to_string()
}

fn decode_xml(text: &str) -> String {
    let text = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'");
    let text =
        DEC_ENTITY_RE.replace_all(&text, |caps: &regex::Captures<'_>| code_point(&caps[1], 10));
    let text =
        HEX_ENTITY_RE.replace_all(&text, |caps: &regex::Captures<'_>| code_point(&caps[1], 16));
    text.replace("&amp;", "&")
}

/// The text of the block's first `<tag>...</tag>`, entities decoded and trimmed (TS: the lazy regex
/// `<tag>([\s\S]*?)</tag>`, which is the first opening tag and the first closing tag after it).
fn field(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = block.find(&open)? + open.len();
    let end = block[start..].find(&close)? + start;
    Some(js_trim(&decode_xml(&block[start..end])).to_string())
}

/// `Number.parseInt(text, 10)`: leading white space, a sign, then the digits it starts with; `None` for NaN.
fn parse_int(text: &str) -> Option<i64> {
    let text = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let len = digits.bytes().take_while(u8::is_ascii_digit).count();
    if len == 0 {
        return None;
    }
    // Past the i64 range JS would go on in floating point; no id, count or year is that long.
    let value = digits[..len].parse::<i64>().ok()?;
    Some(if negative { -value } else { value })
}

static BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    // TS: /<(Game|GameAlternateName)>([\s\S]*?)<\/\1>/g. The back-reference is spelled out as two alternatives
    // (the `regex` crate has none); at any position at most one of them can start.
    Regex::new(r"(?s)<Game>(.*?)</Game>|<GameAlternateName>(.*?)</GameAlternateName>")
        .expect("static regex")
});

/// Reads Metadata.xml a chunk at a time: complete <Game> and <GameAlternateName> blocks are handed over, the
/// unfinished end is kept for the next chunk. Games with neither a player count nor genres are dropped here.
#[derive(Debug, Default)]
pub struct MetadataXmlReader {
    pub games: IndexMap<i64, LaunchBoxGame>,
    pub alternates: IndexMap<i64, Vec<String>>,
    rest: String,
}

impl MetadataXmlReader {
    pub fn push(&mut self, chunk: &str) {
        let mut text = std::mem::take(&mut self.rest);
        text.push_str(chunk);
        let mut end = 0usize;
        for caps in BLOCK_RE.captures_iter(&text) {
            end = caps.get(0).map_or(end, |m| m.end());
            let (block, alternate) = match (caps.get(1), caps.get(2)) {
                (Some(game), _) => (game.as_str(), false),
                (None, Some(alt)) => (alt.as_str(), true),
                (None, None) => continue,
            };
            let Some(id) = parse_int(&field(block, "DatabaseID").unwrap_or_default()) else {
                continue;
            };
            if alternate {
                if let Some(name) = field(block, "AlternateName").filter(|n| !n.is_empty()) {
                    self.alternates.entry(id).or_default().push(name);
                }
                continue;
            }
            let max = parse_int(&field(block, "MaxPlayers").unwrap_or_default());
            let name = field(block, "Name").filter(|n| !n.is_empty());
            let platform = field(block, "Platform").filter(|p| !p.is_empty());
            let max = max.filter(|m| *m > 0);
            let genres = parse_genres(field(block, "Genres").as_deref());
            let (Some(name), Some(platform)) = (name, platform) else {
                continue;
            };
            if max.is_none() && genres.is_empty() {
                continue;
            }
            let steam = parse_int(&field(block, "SteamAppId").unwrap_or_default());
            // `parseInt(ReleaseYear) || parseInt(ReleaseDate.slice(0, 4))`: NaN and 0 both fall through.
            let year = parse_int(&field(block, "ReleaseYear").unwrap_or_default())
                .filter(|y| *y != 0)
                .or_else(|| {
                    let date = field(block, "ReleaseDate").unwrap_or_default();
                    let head: String = date.chars().take(4).collect();
                    parse_int(&head)
                });
            let coop = max.is_some() && field(block, "Cooperative").as_deref() == Some("true");
            self.games.insert(
                id,
                LaunchBoxGame {
                    id,
                    name,
                    platform,
                    max,
                    genres: (!genres.is_empty()).then_some(genres),
                    coop: coop.then_some(true),
                    steam: steam.filter(|s| *s > 0),
                    year: year.filter(|y| *y > 0),
                    alt: None,
                },
            );
        }
        // Keep what follows the last complete block; a block never spans more than this tail.
        let mut rest = text.split_off(end);
        if rest.len() > 4 * 1024 * 1024 {
            // PORT-NOTE: counted in bytes (JS: UTF-16 units), cut at a character boundary.
            let mut cut = rest.len() - 1024 * 1024;
            while !rest.is_char_boundary(cut) {
                cut += 1;
            }
            rest = rest.split_off(cut);
        }
        self.rest = rest;
    }
}

/// See [`MetadataXmlReader`].
pub fn create_metadata_xml_reader() -> MetadataXmlReader {
    MetadataXmlReader::default()
}

/// LaunchBox's Genres field ("Action; Adventure"): its genres, trimmed, without repeats, at most 10 of 60 chars.
pub fn parse_genres(text: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in text.unwrap_or("").split(';') {
        let genre = js_trim(part);
        if genre.is_empty() || genre.encode_utf16().count() > 60 {
            continue;
        }
        if !out.iter().any(|g| g.to_lowercase() == genre.to_lowercase()) {
            out.push(genre.to_string());
        }
        if out.len() == 10 {
            break;
        }
    }
    out
}

/// Where a zip entry's data starts, and how it is stored (what [`find_zip_entry`] answers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipEntryLocation {
    pub offset: u64,
    pub compressed: u64,
    pub method: u16,
}

fn le16(buf: &[u8], at: usize) -> anyhow::Result<u64> {
    match buf.get(at..at + 2) {
        Some(b) => Ok(u64::from(u16::from_le_bytes([b[0], b[1]]))),
        None => anyhow::bail!("zip record out of range"),
    }
}

fn le32(buf: &[u8], at: usize) -> anyhow::Result<u64> {
    match buf.get(at..at + 4) {
        Some(b) => Ok(u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
        None => anyhow::bail!("zip record out of range"),
    }
}

/// Node's positional `handle.read`: as many bytes as the file has from `position`, the rest of `buf` left zeroed.
fn read_at(file: &mut std::fs::File, buf: &mut [u8], position: u64) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(position))?;
    let mut total = 0usize;
    while total < buf.len() {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(())
}

fn find_zip_entry_sync(path: &Path, entry_name: &str) -> anyhow::Result<ZipEntryLocation> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let tail_size = size.min(0xffff + 22);
    let mut tail = vec![0u8; tail_size as usize];
    read_at(&mut file, &mut tail, size - tail_size)?;
    let mut eocd: Option<usize> = None;
    if tail.len() >= 22 {
        for i in (0..=tail.len() - 22).rev() {
            if le32(&tail, i)? == 0x0605_4b50 {
                eocd = Some(i);
                break;
            }
        }
    }
    let Some(eocd) = eocd else {
        anyhow::bail!("not a zip file");
    };
    let entries = le16(&tail, eocd + 10)?;
    let dir_size = le32(&tail, eocd + 12)?;
    let dir_offset = le32(&tail, eocd + 16)?;
    if dir_offset + dir_size > size {
        anyhow::bail!("zip directory out of range (zip64?)");
    }
    let mut dir = vec![0u8; dir_size as usize];
    read_at(&mut file, &mut dir, dir_offset)?;
    let mut at = 0usize;
    let mut n = 0u64;
    while n < entries && at + 46 <= dir.len() {
        n += 1;
        if le32(&dir, at)? != 0x0201_4b50 {
            anyhow::bail!("bad zip directory");
        }
        let method = le16(&dir, at + 10)?;
        let compressed = le32(&dir, at + 20)?;
        let name_length = le16(&dir, at + 28)? as usize;
        let extra_length = le16(&dir, at + 30)? as usize;
        let comment_length = le16(&dir, at + 32)? as usize;
        let local_offset = le32(&dir, at + 42)?;
        let name_end = (at + 46 + name_length).min(dir.len());
        let name = String::from_utf8_lossy(&dir[at + 46..name_end]).into_owned();
        at += 46 + name_length + extra_length + comment_length;
        if name != entry_name {
            continue;
        }
        if method != 0 && method != 8 {
            anyhow::bail!("unsupported zip method {method}");
        }
        let mut local = [0u8; 30];
        read_at(&mut file, &mut local, local_offset)?;
        if le32(&local, 0)? != 0x0403_4b50 {
            anyhow::bail!("bad zip entry");
        }
        let offset = local_offset + 30 + le16(&local, 26)? + le16(&local, 28)?;
        return Ok(ZipEntryLocation {
            offset,
            compressed,
            method: method as u16,
        });
    }
    anyhow::bail!("{entry_name} not in the zip")
}

/// Where a zip entry's data starts, and how it is stored. Fails when the zip or the entry is not usable.
pub async fn find_zip_entry(
    path: impl AsRef<Path>,
    entry_name: &str,
) -> anyhow::Result<ZipEntryLocation> {
    let path = path.as_ref().to_path_buf();
    let entry_name = entry_name.to_string();
    crate::main_process::spawn_blocking(move || find_zip_entry_sync(&path, &entry_name)).await?
}

/// Told how much of the entry was read: `(bytes, total)`.
pub type OnRead = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// `new TextDecoder('utf-8')` used with `{ stream: true }`: a character split between two chunks is put together,
/// bytes that are no UTF-8 become U+FFFD, a BOM at the very start is dropped.
#[derive(Default)]
struct Utf8Stream {
    pending: Vec<u8>,
    started: bool,
}

impl Utf8Stream {
    fn emit(&mut self, mut text: String) -> String {
        if !self.started && !text.is_empty() {
            self.started = true;
            if text.starts_with('\u{FEFF}') {
                text.drain(..'\u{FEFF}'.len_utf8());
            }
        }
        text
    }

    fn decode(&mut self, chunk: &[u8]) -> String {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(chunk);
        let mut out = String::with_capacity(bytes.len());
        let mut at = 0usize;
        while at < bytes.len() {
            match std::str::from_utf8(&bytes[at..]) {
                Ok(text) => {
                    out.push_str(text);
                    at = bytes.len();
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(&bytes[at..at + valid]));
                    at += valid;
                    match err.error_len() {
                        Some(len) => {
                            out.push('\u{FFFD}');
                            at += len;
                        }
                        // The start of a character whose end comes with the next chunk.
                        None => break,
                    }
                }
            }
        }
        self.pending = bytes.split_off(at);
        self.emit(out)
    }

    /// `decoder.decode()`: what is left when the stream ends in the middle of a character.
    fn finish(&mut self) -> String {
        let text = if self.pending.is_empty() {
            String::new()
        } else {
            self.pending.clear();
            '\u{FFFD}'.to_string()
        };
        self.emit(text)
    }
}

/// Counts what is read of the entry's stored bytes (TS: the read stream's 'data' events).
struct CountingReader<R> {
    inner: R,
    read: u64,
    total: u64,
    on_read: Option<OnRead>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.read += n as u64;
            if let Some(on_read) = &self.on_read {
                on_read(self.read, self.total);
            }
        }
        Ok(n)
    }
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `new Date(ms).toISOString()`.
fn iso_from_ms(ms: i64) -> String {
    match Utc.timestamp_millis_opt(ms).single() {
        Some(at) => at.to_rfc3339_opts(SecondsFormat::Millis, true),
        // Out of the calendar's range (JS throws): never the case for a clock reading.
        None => now_iso(),
    }
}

fn build_index_from_zip_sync(
    zip_path: &Path,
    entry: ZipEntryLocation,
    on_read: Option<OnRead>,
) -> anyhow::Result<LaunchBoxIndexFile> {
    // `createReadStream` refuses a range that ends before it starts: an empty entry is a failed build, not an index
    // without games that would be kept for a month.
    if entry.compressed == 0 {
        anyhow::bail!("Metadata.xml is empty in the zip");
    }
    let mut reader = create_metadata_xml_reader();
    let mut file = std::fs::File::open(zip_path)?;
    file.seek(SeekFrom::Start(entry.offset))?;
    let input = CountingReader {
        inner: file.take(entry.compressed),
        read: 0,
        total: entry.compressed,
        on_read,
    };
    let mut source: Box<dyn Read> = if entry.method == 8 {
        Box::new(flate2::read::DeflateDecoder::new(input))
    } else {
        Box::new(input)
    };
    let mut decoder = Utf8Stream::default();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = source.read(&mut buf)?;
        if n == 0 {
            break;
        }
        reader.push(&decoder.decode(&buf[..n]));
    }
    reader.push(&decoder.finish());
    let mut games: Vec<LaunchBoxGame> = Vec::with_capacity(reader.games.len());
    for (id, mut game) in std::mem::take(&mut reader.games) {
        if let Some(alt) = reader.alternates.get(&id).filter(|alt| !alt.is_empty()) {
            game.alt = Some(alt.clone());
        }
        games.push(game);
    }
    Ok(LaunchBoxIndexFile {
        version: INDEX_VERSION,
        built_at: now_iso(),
        games,
    })
}

/// The index of Metadata.zip at `zip_path`: its Metadata.xml streamed, the games with a count or genres kept.
pub async fn build_index_from_zip(
    zip_path: impl AsRef<Path>,
    on_read: Option<OnRead>,
) -> anyhow::Result<LaunchBoxIndexFile> {
    let zip_path = zip_path.as_ref().to_path_buf();
    let entry = find_zip_entry(&zip_path, "Metadata.xml").await?;
    crate::main_process::spawn_blocking(move || {
        build_index_from_zip_sync(&zip_path, entry, on_read)
    })
    .await?
}

/// What the lookup keeps of a LaunchBox game: only what matching and the stored records read. The names, alternate
/// names, platform and Steam app are in the lookup's keys already, so they are not kept twice.
///
/// PORT-NOTE: `genres` is shared (`Arc`) between the entries with the same list, as the TS shared one array.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LaunchBoxEntry {
    pub id: i64,
    pub max: Option<i64>,
    pub coop: Option<bool>,
    pub genres: Option<Arc<Vec<String>>>,
    pub year: Option<i64>,
}

impl From<&LaunchBoxGame> for LaunchBoxEntry {
    /// TS passes a `LaunchBoxGame` where a `LaunchBoxEntry` is wanted (it has every field of one).
    fn from(game: &LaunchBoxGame) -> Self {
        LaunchBoxEntry {
            id: game.id,
            max: game.max,
            coop: game.coop,
            genres: game.genres.clone().map(Arc::new),
            year: game.year,
        }
    }
}

/// Which LaunchBox entries a match may take: one with a player count, or one with genres.
pub type LaunchBoxWant = fn(&LaunchBoxEntry) -> bool;

fn with_players(game: &LaunchBoxEntry) -> bool {
    game.max.is_some_and(|max| max != 0)
}

fn with_genres(game: &LaunchBoxEntry) -> bool {
    game.genres
        .as_ref()
        .is_some_and(|genres| !genres.is_empty())
}

pub const WITH_PLAYERS: LaunchBoxWant = with_players;
pub const WITH_GENRES: LaunchBoxWant = with_genres;

/// Lookups over the index: by Steam app, and by normalised name on a platform.
#[derive(Debug, Clone, Default)]
pub struct LaunchBoxLookup {
    /// Every entry of a Steam app, the Windows one first.
    pub by_steam: HashMap<i64, Vec<Arc<LaunchBoxEntry>>>,
    pub by_name: HashMap<String, Vec<Arc<LaunchBoxEntry>>>,
    pub size: usize,
}

fn name_key(name: &str, platform: &str) -> String {
    format!("{}|{}", normalize_title(name), platform)
}

/// The lookups for `games`. With `platforms`, names are indexed only for games on those LaunchBox platforms (the
/// library's: the whole database takes about 60 MB more); Steam apps always are. A game on none of them with no Steam
/// app is not kept at all, and what is kept is a slim entry (no names), with one shared array per genre list
/// (thousands of games share "Action; Adventure"), so the parsed index can be let go once this returns.
pub fn create_lookup(
    games: &[LaunchBoxGame],
    platforms: Option<&HashSet<String>>,
) -> LaunchBoxLookup {
    let mut by_steam: HashMap<i64, Vec<Arc<LaunchBoxEntry>>> = HashMap::new();
    let mut by_name: HashMap<String, Vec<Arc<LaunchBoxEntry>>> = HashMap::new();
    let mut genre_lists: HashMap<String, Arc<Vec<String>>> = HashMap::new();
    fn add(
        by_name: &mut HashMap<String, Vec<Arc<LaunchBoxEntry>>>,
        key: String,
        entry: &Arc<LaunchBoxEntry>,
    ) {
        let list = by_name.entry(key).or_default();
        if !list.iter().any(|e| Arc::ptr_eq(e, entry)) {
            list.push(entry.clone());
        }
    }
    for game in games {
        let named = platforms.is_none_or(|p| p.contains(&game.platform));
        let steam = game.steam.filter(|s| *s != 0);
        if steam.is_none() && !named {
            continue;
        }
        let genres = game.genres.as_ref().filter(|g| !g.is_empty()).map(|g| {
            genre_lists
                .entry(g.join("\u{0}"))
                .or_insert_with(|| Arc::new(g.clone()))
                .clone()
        });
        let entry = Arc::new(LaunchBoxEntry {
            id: game.id,
            max: game.max.filter(|m| *m != 0),
            coop: game.coop.filter(|c| *c).map(|_| true),
            genres,
            year: game.year.filter(|y| *y != 0),
        });
        // A Windows entry first when several platforms share a Steam app (the PC game's count).
        if let Some(steam) = steam {
            match by_steam.get_mut(&steam) {
                None => {
                    by_steam.insert(steam, vec![entry.clone()]);
                }
                Some(list) if game.platform == "Windows" => list.insert(0, entry.clone()),
                Some(list) => list.push(entry.clone()),
            }
        }
        if !named {
            continue;
        }
        for name in std::iter::once(&game.name).chain(game.alt.iter().flatten()) {
            add(&mut by_name, name_key(name, &game.platform), &entry);
            let base = strip_edition(&normalize_title(name));
            if !base.is_empty() {
                add(&mut by_name, format!("{base}|{}", game.platform), &entry);
            }
        }
    }
    LaunchBoxLookup {
        by_steam,
        by_name,
        size: games.len(),
    }
}

/// The year a release date ('YYYY-MM-DD', 'YYYY-MM' or 'YYYY') starts with.
fn year_of(release_date: Option<&str>) -> Option<i64> {
    let head = release_date?.get(..4)?;
    if !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    head.parse().ok()
}

/// The LaunchBox game a library game is: by its Steam app (its own, or the one the Steam tags or size lookup found),
/// else by its name (also without edition words, and the game of a "Game + Add-on" title) on one of its platform's
/// LaunchBox platforms; among several of one name, the release year closest to the game's. Only entries `want` takes
/// (a player count by default: `None`) count. `None` when none matches.
pub fn match_launch_box(
    game: &Game,
    lookup: &LaunchBoxLookup,
    want: Option<LaunchBoxWant>,
) -> Option<Arc<LaunchBoxEntry>> {
    let want = want.unwrap_or(WITH_PLAYERS);
    if let Some(app) = steam_app_for(game).filter(|app| *app != 0) {
        let by_steam = lookup
            .by_steam
            .get(&app)
            .and_then(|list| list.iter().find(|entry| want(entry)));
        if let Some(by_steam) = by_steam {
            return Some(by_steam.clone());
        }
    }
    let platforms = launch_box_platforms(&platform_key_for_game(game));
    if platforms.is_empty() {
        return None;
    }
    let title = game
        .user
        .title_override
        .as_deref()
        .map(js_trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(&game.title)
        .to_string();
    let mut names: Vec<String> = Vec::new();
    if !title.is_empty() {
        names.push(title.clone());
    }
    if let Some(base) = bundle_base(&title).filter(|b| !b.is_empty()) {
        names.push(base);
    }
    // Year 0 is "no year" (JS: falsy).
    let year = year_of(game.metadata.release_date.as_deref()).filter(|y| *y != 0);
    for name in &names {
        let normalized = normalize_title(name);
        let stripped = strip_edition(&normalized);
        for variant in [&normalized, &stripped] {
            if variant.is_empty() {
                continue;
            }
            // Every platform of the game at once (a PC game's Windows and DOS entries): DOOM from 1993 is the DOS one.
            let mut found: Vec<Arc<LaunchBoxEntry>> = platforms
                .iter()
                .flat_map(|platform| {
                    lookup
                        .by_name
                        .get(&format!("{variant}|{platform}"))
                        .map(|list| list.as_slice())
                        .unwrap_or(&[])
                })
                .filter(|entry| want(entry))
                .cloned()
                .collect();
            if found.is_empty() {
                continue;
            }
            // Without a year, the platform listed first (Windows for a PC game).
            let Some(year) = year else {
                return Some(found.swap_remove(0));
            };
            // The closest year; an entry without a year is taken at face value. (A stable sort, as in JS.)
            found.sort_by_key(|entry| (entry.year.unwrap_or(year) - year).abs());
            let best = found.swap_remove(0);
            // Only an entry years newer than the game is another game (a remake): a store copy dated years after
            // LaunchBox's entry is a re-release of it (a 1998 game sold on GOG in 2012).
            if best.year.is_some_and(|y| y != 0 && y - year > MAX_YEAR_GAP) {
                continue;
            }
            return Some(best);
        }
    }
    None
}

pub type LocalPlayersRecord = GameMetadataLocalPlayers;

/// What is stored for a game: its LaunchBox player count, or a miss.
pub fn local_players_record(match_: Option<&LaunchBoxEntry>, now_iso: &str) -> LocalPlayersRecord {
    match match_.and_then(|m| m.max.filter(|max| *max != 0).map(|max| (m, max))) {
        Some((m, max)) => GameMetadataLocalPlayers {
            max: Some(max),
            coop: m.coop.filter(|c| *c).map(|_| true),
            launchbox_id: Some(m.id),
            updated_at: Some(now_iso.to_string()),
            missed_at: None,
        },
        None => GameMetadataLocalPlayers {
            missed_at: Some(now_iso.to_string()),
            ..Default::default()
        },
    }
}

fn same_record(a: Option<&LocalPlayersRecord>, b: &LocalPlayersRecord) -> bool {
    a.is_some_and(|a| {
        a.max == b.max
            && a.coop.unwrap_or(false) == b.coop.unwrap_or(false)
            && a.launchbox_id == b.launchbox_id
    })
}

pub type LaunchBoxGenresRecord = GameMetadataLaunchboxGenres;

/// Whether LaunchBox genres are looked up for `game`: ROM games only (store games keep their scraped genres).
pub fn wants_launch_box_genres(game: &Game) -> bool {
    game.source.as_str() == "rom"
}

/// What is stored for a game's genres: its LaunchBox entry's, or a miss (the scraped genres are shown then).
pub fn launch_box_genres_record(
    match_: Option<&LaunchBoxEntry>,
    now_iso: &str,
) -> LaunchBoxGenresRecord {
    match match_.and_then(|m| m.genres.as_ref().filter(|g| !g.is_empty()).map(|g| (m, g))) {
        Some((m, genres)) => GameMetadataLaunchboxGenres {
            genres: Some(genres.as_ref().clone()),
            launchbox_id: Some(m.id),
            updated_at: Some(now_iso.to_string()),
            missed_at: None,
        },
        None => GameMetadataLaunchboxGenres {
            missed_at: Some(now_iso.to_string()),
            ..Default::default()
        },
    }
}

fn same_genres(a: Option<&LaunchBoxGenresRecord>, b: &LaunchBoxGenresRecord) -> bool {
    a.is_some_and(|a| {
        a.launchbox_id == b.launchbox_id
            && a.genres.as_deref().unwrap_or(&[]).join("\u{0}")
                == b.genres.as_deref().unwrap_or(&[]).join("\u{0}")
    })
}

/// The options the service writes with (TS: `{ overwrite: true, quiet: true }`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalPlayersApplyOptions {
    pub overwrite: Option<bool>,
    pub quiet: Option<bool>,
}

/// What the service uses of the library (TS: `deps.library`); LibraryService is one.
pub trait LocalPlayersLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    /// `applyMetadata(id, { metadata }, options)`.
    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: LocalPlayersApplyOptions);
}

impl LocalPlayersLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: LocalPlayersApplyOptions) {
        // A game that left the library meanwhile has nothing to write to.
        let _ = LibraryService::apply_metadata(
            self,
            id,
            ApplyMetadataUpdate {
                metadata: Some(metadata),
                ..Default::default()
            },
            ApplyMetadataOptions {
                overwrite: options.overwrite,
                quiet: options.quiet,
                ..Default::default()
            },
        );
    }
}

/// Told how much of the download arrived: `(got, total)`, total 0 when the server gave no length.
pub type OnBytes = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Download `url` to the file `target` (TS: `deps.download`).
pub type LocalPlayersDownload =
    Arc<dyn Fn(String, PathBuf, OnBytes) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

pub struct LocalPlayersDeps {
    pub library: Arc<dyn LocalPlayersLibrary>,
    /// userData: where the index (and, while it is built, the download) is kept.
    pub data_dir: PathBuf,
    pub log: Logger,
    /// The games whose count changed in a pass (written quietly): one library:changed for them all.
    pub on_changed: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    /// The download's and the index build's progress, for the bottom bar ('players:progress'); total 0 when idle.
    pub on_progress: Option<Arc<dyn Fn(PlayersProgress) + Send + Sync>>,
    /// Tests.
    pub download: Option<LocalPlayersDownload>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

async fn download_to_file_inner(
    url: &str,
    target: &Path,
    on_bytes: &OnBytes,
) -> anyhow::Result<()> {
    // fetch follows up to 20 redirects. Asked for once a month: no client is kept.
    let client = reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        .redirect(reqwest::redirect::Policy::limited(20))
        .build()?;
    let mut res = client
        .get(url)
        .header(
            reqwest::header::USER_AGENT,
            "PlayOut (+https://github.com/jeremybris/PlayOut)",
        )
        .send()
        .await?;
    if !res.status().is_success() {
        anyhow::bail!("HTTP {} {url}", res.status().as_u16());
    }
    let total = res
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let mut got = 0u64;
    let mut file = tokio::fs::File::create(target).await?;
    while let Some(chunk) = res.chunk().await? {
        got += chunk.len() as u64;
        on_bytes(got, total);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(())
}

async fn download_to_file(url: String, target: PathBuf, on_bytes: OnBytes) -> anyhow::Result<()> {
    // `AbortSignal.timeout`: the whole download, body included.
    match tokio::time::timeout(
        Duration::from_millis(DOWNLOAD_TIMEOUT_MS),
        download_to_file_inner(&url, &target, &on_bytes),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => anyhow::bail!("The operation was aborted due to timeout"),
    }
}

/// `${path}${suffix}`.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// The index file as it is read back: only as much is asked of it as the TS asked (a number for `version`, an array
/// for `games`).
#[derive(Deserialize)]
struct StoredIndex {
    #[serde(default)]
    version: serde_json::Value,
    #[serde(default, rename = "builtAt")]
    built_at: serde_json::Value,
    #[serde(default)]
    games: Option<Vec<StoredGame>>,
}

/// PORT-NOTE: the TS took the entries as they were; an entry that is no LaunchBox game (the file was edited by hand)
/// is left out here instead of being matched as one.
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredGame {
    Game(LaunchBoxGame),
    Other(serde::de::IgnoredAny),
}

struct State {
    lookup: Option<Arc<LaunchBoxLookup>>,
    /// The index in use has genres (version 2 and later).
    has_genres: bool,
    built_at: i64,
    failed_at: i64,
    running: bool,
    again: bool,
    disposed: bool,
    reported: bool,
    idle_timer: Option<tokio::task::JoinHandle<()>>,
    /// Tells a timer that was replaced or cleared while it was firing.
    idle_generation: u64,
    last_report: Option<Instant>,
    /// The LaunchBox platforms of the library's games: the ones the name lookup covers.
    lookup_platforms: HashSet<String>,
}

struct Inner {
    library: Arc<dyn LocalPlayersLibrary>,
    data_dir: PathBuf,
    log: Logger,
    on_changed: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    on_progress: Option<Arc<dyn Fn(PlayersProgress) + Send + Sync>>,
    download: LocalPlayersDownload,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    index_path: PathBuf,
    failed_path: PathBuf,
    state: Mutex<State>,
    running_tx: watch::Sender<bool>,
}

pub struct LocalPlayersService {
    inner: Arc<Inner>,
}

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    fn disposed(&self) -> bool {
        self.state.lock().disposed
    }

    fn report(&self, progress: PlayersProgress, force: bool) {
        {
            let mut state = self.state.lock();
            let at = Instant::now();
            if !force
                && state.last_report.is_some_and(|last| {
                    at.duration_since(last) < Duration::from_millis(PROGRESS_INTERVAL_MS)
                })
            {
                return;
            }
            state.last_report = Some(at);
            if state.disposed {
                return;
            }
        }
        if let Some(on_progress) = &self.on_progress {
            on_progress(progress);
        }
    }

    fn library_platforms(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        for game in self.library.games() {
            for platform in launch_box_platforms(&platform_key_for_game(&game)) {
                out.insert(platform);
            }
        }
        out
    }

    /// The lookup from a parsed index, for the library's platforms; the index itself is not kept.
    fn apply_index(&self, version: f64, built_at: &str, games: &[LaunchBoxGame]) {
        let platforms = self.library_platforms();
        let lookup = create_lookup(games, Some(&platforms));
        let mut state = self.state.lock();
        state.has_genres = version >= 2.0;
        state.lookup_platforms = platforms;
        state.lookup = Some(Arc::new(lookup));
        // `Date.parse(file.builtAt) || 0`.
        state.built_at = playout_shared::js_date::date_parse_ms(built_at).unwrap_or(0);
    }

    /// The index from disk, unless the lookup already covers every platform the library has now.
    async fn load_index(&self) {
        let wanted = self.library_platforms();
        {
            let state = self.state.lock();
            if state.lookup.is_some() && wanted.iter().all(|p| state.lookup_platforms.contains(p)) {
                return;
            }
        }
        let index_path = self.index_path.clone();
        // No index yet (or an unreadable one): built from a download.
        let parsed = crate::main_process::spawn_blocking(move || -> Option<StoredIndex> {
            let bytes = std::fs::read(index_path).ok()?;
            serde_json::from_slice::<StoredIndex>(&bytes).ok()
        })
        .await
        .ok()
        .flatten();
        let Some(file) = parsed else {
            return;
        };
        let Some(version) = file.version.as_f64() else {
            return;
        };
        let Some(stored) = file.games else {
            return;
        };
        if version < OLDEST_USABLE_INDEX_VERSION as f64 || version > INDEX_VERSION as f64 {
            return;
        }
        let games: Vec<LaunchBoxGame> = stored
            .into_iter()
            .filter_map(|game| match game {
                StoredGame::Game(game) => Some(game),
                StoredGame::Other(_) => None,
            })
            .collect();
        // `${file.builtAt}` in the log line below.
        let built_at = match &file.built_at {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Null => "undefined".to_string(),
            other => other.to_string(),
        };
        self.apply_index(version, &built_at, &games);
        let platforms = {
            let mut state = self.state.lock();
            // An older index (no genres) serves until a new one is built, which is due now.
            if version < INDEX_VERSION as f64 {
                state.built_at = 0;
            }
            state.lookup_platforms.len()
        };
        self.log.info(format!(
            "LaunchBox player counts: {} game(s) in the index from {}, {} platform(s) looked up",
            games.len(),
            built_at,
            platforms
        ));
    }

    async fn rebuild_inner(self: &Arc<Self>, zip_path: &Path) -> anyhow::Result<()> {
        self.report(
            PlayersProgress {
                stage: PlayersProgressStage::Download,
                done: 0,
                total: 0,
            },
            true,
        );
        let weak = Arc::downgrade(self);
        let on_bytes: OnBytes = Arc::new(move |got: u64, total: u64| {
            if let Some(inner) = weak.upgrade() {
                inner.report(
                    PlayersProgress {
                        stage: PlayersProgressStage::Download,
                        done: got as i64,
                        total: (if total != 0 { total } else { got }) as i64,
                    },
                    false,
                );
            }
        });
        (self.download)(
            LAUNCHBOX_METADATA_URL.to_string(),
            zip_path.to_path_buf(),
            on_bytes,
        )
        .await?;
        if self.disposed() {
            return Ok(());
        }
        self.report(
            PlayersProgress {
                stage: PlayersProgressStage::Reading,
                done: 0,
                total: 1,
            },
            true,
        );
        let weak = Arc::downgrade(self);
        let on_read: OnRead = Arc::new(move |read: u64, total: u64| {
            if let Some(inner) = weak.upgrade() {
                inner.report(
                    PlayersProgress {
                        stage: PlayersProgressStage::Reading,
                        done: read as i64,
                        total: total as i64,
                    },
                    false,
                );
            }
        });
        let mut file = build_index_from_zip(zip_path, Some(on_read)).await?;
        // Its age goes by the service's clock, like the check that it is due.
        file.built_at = iso_from_ms(self.now());
        if self.disposed() {
            return Ok(());
        }
        let tmp = with_suffix(&self.index_path, ".tmp");
        tokio::fs::write(&tmp, serde_json::to_string(&file)?).await?;
        tokio::fs::rename(&tmp, &self.index_path).await?;
        self.apply_index(file.version as f64, &file.built_at, &file.games);
        self.state.lock().failed_at = 0;
        let _ = tokio::fs::remove_file(&self.failed_path).await;
        self.log.info(format!(
            "LaunchBox player counts: index built with {} game(s)",
            file.games.len()
        ));
        Ok(())
    }

    async fn rebuild(self: &Arc<Self>) {
        let zip_path = self.data_dir.join("launchbox-metadata.zip.part");
        self.log.info(format!(
            "LaunchBox player counts: downloading {LAUNCHBOX_METADATA_URL}"
        ));
        if let Err(err) = self.rebuild_inner(&zip_path).await {
            let failed_at = self.now();
            self.state.lock().failed_at = failed_at;
            // On disk too: a start within the wait does not download the 110 MB again.
            let _ = tokio::fs::write(&self.failed_path, failed_at.to_string()).await;
            self.log.warn(format!(
                "LaunchBox player counts: could not download or read the database ({err}); tried again later"
            ));
        }
        let _ = tokio::fs::remove_file(&zip_path).await;
        self.report(
            PlayersProgress {
                stage: PlayersProgressStage::Reading,
                done: 0,
                total: 0,
            },
            true,
        );
    }

    fn match_all(&self) {
        let (lookup, has_genres) = {
            let state = self.state.lock();
            match &state.lookup {
                Some(lookup) => (lookup.clone(), state.has_genres),
                None => return,
            }
        };
        let now_iso = iso_from_ms(self.now());
        let mut found = 0usize;
        let mut with_genres = 0usize;
        let mut changed_ids: Vec<String> = Vec::new();
        for game in self.library.games() {
            if self.disposed() {
                return;
            }
            let mut update = GameMetadata::default();
            let mut any = false;
            let match_ = match_launch_box(&game, &lookup, Some(WITH_PLAYERS));
            if match_.is_some() {
                found += 1;
            }
            let current = game.metadata.local_players.as_ref();
            let record = local_players_record(match_.as_deref(), &now_iso);
            // Only a change is written: a new or different count shows on the game's page, a miss over nothing is
            // kept out of the library file.
            let unchanged = if match_.is_some() {
                same_record(current, &record)
            } else {
                !current.and_then(|c| c.max).is_some_and(|max| max != 0)
            };
            if !unchanged {
                update.local_players = Some(record);
                any = true;
            }
            // Genres only from an index that has them (one of version 1 does not: nothing changes until it is
            // rebuilt).
            if has_genres && wants_launch_box_genres(&game) {
                let genre_match = match_launch_box(&game, &lookup, Some(WITH_GENRES));
                if genre_match.is_some() {
                    with_genres += 1;
                }
                let current_genres = game.metadata.launchbox_genres.as_ref();
                let genres_record = launch_box_genres_record(genre_match.as_deref(), &now_iso);
                // A miss over nothing (or over a miss) is not written; a miss over genres is (the scraped ones show
                // again).
                let write = if genre_match.is_some() {
                    !same_genres(current_genres, &genres_record)
                } else {
                    current_genres
                        .and_then(|c| c.genres.as_ref())
                        .is_some_and(|genres| !genres.is_empty())
                };
                if write {
                    update.launchbox_genres = Some(genres_record);
                    any = true;
                }
            }
            if !any {
                continue;
            }
            // Quiet: one library:changed for the whole pass below, not one per game (4,000+ on a first pass).
            self.library.apply_metadata(
                &game.id,
                update,
                LocalPlayersApplyOptions {
                    overwrite: Some(true),
                    quiet: Some(true),
                },
            );
            changed_ids.push(game.id.clone());
        }
        let changed = changed_ids.len();
        if changed > 0 {
            if let Some(on_changed) = &self.on_changed {
                on_changed(changed_ids);
            }
        }
        // Run after every library change: said only when it changed something, and once a run.
        let say = {
            let mut state = self.state.lock();
            let say = changed > 0 || !state.reported;
            if say {
                state.reported = true;
            }
            say
        };
        if say {
            self.log.info(format!(
                "LaunchBox: {found} of {} game(s) with a player count, {with_genres} with genres, {changed} updated",
                self.library.games().len()
            ));
        }
    }

    /// Let the lookup go: the next pass reads the index file again (the stored counts and genres stay as they are).
    fn release_lookup(&self, state: &mut State) {
        if state.lookup.is_some() {
            self.log
                .debug("LaunchBox player counts: lookup released after a quiet spell");
        }
        state.lookup = None;
        state.lookup_platforms = HashSet::new();
    }

    fn clear_idle_timer(state: &mut State) {
        state.idle_generation += 1;
        if let Some(timer) = state.idle_timer.take() {
            timer.abort();
        }
    }

    /// (Re)starts the wait after which an unused lookup is let go; a pass still running (a download) puts it off.
    fn arm_idle_timer(self: &Arc<Self>, state: &mut State) {
        Self::clear_idle_timer(state);
        let generation = state.idle_generation;
        // `unref`: the timer does not keep the service alive.
        let weak: Weak<Inner> = Arc::downgrade(self);
        state.idle_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(LOOKUP_IDLE_MS)).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let mut state = inner.state.lock();
            if state.idle_generation != generation {
                return;
            }
            state.idle_timer = None;
            if state.disposed {
                return;
            }
            if state.running {
                inner.arm_idle_timer(&mut state);
            } else {
                inner.release_lookup(&mut state);
            }
        }));
    }

    // PORT-NOTE: every step answers its own failures, as in the TS, and the library calls return nothing to fail with:
    // what `kick` catches in the TS's catch-all is a panic (in the library or a listener).
    async fn pass(self: &Arc<Self>) {
        if self.state.lock().failed_at == 0 {
            let saved = tokio::fs::read_to_string(&self.failed_path)
                .await
                .ok()
                .and_then(|text| parse_int(&text));
            if let Some(saved) = saved.filter(|s| *s > 0) {
                self.state.lock().failed_at = saved;
            }
        }
        self.load_index().await;
        let (stale, failed_at) = {
            let state = self.state.lock();
            (
                state.lookup.is_none() || self.now() - state.built_at >= LAUNCHBOX_INDEX_TTL_MS,
                state.failed_at,
            )
        };
        if stale && self.now() - failed_at >= RETRY_AFTER_FAILURE_MS {
            self.rebuild().await;
        }
        if !self.disposed() {
            self.match_all();
        }
    }
}

impl LocalPlayersService {
    /// Make sure the index is there and current (downloading it when due), then match every game.
    pub fn kick(&self) {
        let inner = &self.inner;
        {
            let mut state = inner.state.lock();
            if state.disposed {
                return;
            }
            inner.arm_idle_timer(&mut state);
            if state.running {
                state.again = true;
                return;
            }
            state.running = true;
            inner.running_tx.send_replace(true);
        }
        let inner = inner.clone();
        tokio::spawn(async move {
            loop {
                inner.state.lock().again = false;
                // A pass that panics must not leave `running` set: no later kick would run, and `idle` never return.
                if let Err(panic) = catch_panic_async(inner.pass()).await {
                    let text = panic
                        .downcast_ref::<&str>()
                        .map(|text| (*text).to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "panic".to_string());
                    inner.log.error_with("LaunchBox player counts failed", text);
                }
                let mut state = inner.state.lock();
                if state.again && !state.disposed {
                    continue;
                }
                state.running = false;
                inner.running_tx.send_replace(false);
                break;
            }
        });
    }

    pub async fn idle(&self) {
        let mut running = self.inner.running_tx.subscribe();
        // The sender lives as long as the service: the wait cannot fail.
        let _ = running.wait_for(|running| !*running).await;
    }

    /// Let the lookup go now, unless a pass runs (the main window parked: main/window-park.ts); kick() builds it
    /// again.
    pub fn trim(&self) {
        let mut state = self.inner.state.lock();
        if state.running || state.disposed {
            return;
        }
        Inner::clear_idle_timer(&mut state);
        self.inner.release_lookup(&mut state);
    }

    pub fn dispose(&self) {
        let mut state = self.inner.state.lock();
        state.disposed = true;
        Inner::clear_idle_timer(&mut state);
        self.inner.release_lookup(&mut state);
    }

    /// Whether the wait that lets the lookup go is running (tests: `vi.getTimerCount()`).
    #[cfg(test)]
    pub(crate) fn idle_timer_armed(&self) -> bool {
        self.inner.state.lock().idle_timer.is_some()
    }
}

pub fn create_local_players(deps: LocalPlayersDeps) -> LocalPlayersService {
    let index_path = deps.data_dir.join(LAUNCHBOX_INDEX_FILE);
    let failed_path = deps.data_dir.join(format!("{LAUNCHBOX_INDEX_FILE}.failed"));
    let now = deps
        .now
        .unwrap_or_else(|| Arc::new(|| Utc::now().timestamp_millis()));
    let download = deps.download.unwrap_or_else(|| {
        Arc::new(|url: String, target: PathBuf, on_bytes: OnBytes| {
            download_to_file(url, target, on_bytes).boxed()
        })
    });
    let (running_tx, _) = watch::channel(false);
    LocalPlayersService {
        inner: Arc::new(Inner {
            library: deps.library,
            data_dir: deps.data_dir,
            log: deps.log,
            on_changed: deps.on_changed,
            on_progress: deps.on_progress,
            download,
            now,
            index_path,
            failed_path,
            state: Mutex::new(State {
                lookup: None,
                has_genres: false,
                built_at: 0,
                failed_at: 0,
                running: false,
                again: false,
                disposed: false,
                reported: false,
                idle_timer: None,
                idle_generation: 0,
                last_report: None,
                lookup_platforms: HashSet::new(),
            }),
            running_tx,
        }),
    }
}
