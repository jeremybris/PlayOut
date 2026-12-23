// RetroAchievements identifies a game by the MD5 of its ROM, computed the way rcheevos (rc_hash) does: the whole file
// for most cartridge systems, without the copier / container header for a few, in big-endian order for N64, a
// mix of header and code for Nintendo DS, and the file name for arcade sets. Disc images (PlayStation, Saturn,
// Sega CD, Dreamcast ...) need a CD reader; they are matched by title instead (achievements_service.rs).

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use md5::{Digest, Md5};
use regex::Regex;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use unicode_normalization::UnicodeNormalization;

pub use playout_shared::ra_consoles::{ra_console_for, RA_CONSOLE};

use super::gog::js::js_trim;

/// rcheevos hashes at most this much of a file.
const MAX_HASH_BYTES: usize = 64 * 1024 * 1024;
/// A zip larger than this is not opened (cartridge sets are small; this is a disc image or a full romset).
const MAX_ZIP_BYTES: u64 = 256 * 1024 * 1024;

/// Consoles whose games are disc images: rc_hash reads their file systems, which this module does not.
static DISC_CONSOLES: LazyLock<HashSet<u32>> = LazyLock::new(|| {
    HashSet::from([
        RA_CONSOLE.psx,
        RA_CONSOLE.ps2,
        RA_CONSOLE.psp,
        RA_CONSOLE.saturn,
        RA_CONSOLE.segacd,
        RA_CONSOLE.dreamcast,
        RA_CONSOLE.pcenginecd,
        RA_CONSOLE.threedo,
        RA_CONSOLE.pcfx,
        RA_CONSOLE.neogeocd,
        RA_CONSOLE.gamecube,
        RA_CONSOLE.wii,
        RA_CONSOLE.jaguarcd,
    ])
});

/// False for the consoles whose ROMs are matched by title only.
pub fn can_hash(console_id: u32) -> bool {
    !DISC_CONSOLES.contains(&console_id)
}

/// Containers and playlists that are not the ROM itself.
const UNHASHABLE_EXTENSIONS: [&str; 12] = [
    ".7z", ".rar", ".m3u", ".cue", ".chd", ".iso", ".gdi", ".cdi", ".ccd", ".mds", ".pbp", ".cso",
];
/// Files in a zip that are never the ROM.
const ZIP_SKIP_EXTENSIONS: [&str; 8] = [
    ".txt", ".nfo", ".diz", ".xml", ".dat", ".jpg", ".png", ".pdf",
];

/// FBNeo prefixes a non-arcade set's name with its folder ("nes_smb").
const ARCADE_FOLDER_PREFIXES: [&str; 24] = [
    "nes",
    "fds",
    "sms",
    "msx",
    "ngp",
    "pce",
    "chf",
    "sgx",
    "tg16",
    "msx1",
    "neocd",
    "coleco",
    "sg1000",
    "genesis",
    "gamegear",
    "megadriv",
    "pcengine",
    "channelf",
    "spectrum",
    "megadrive",
    "supergrafx",
    "zxspectrum",
    "mastersystem",
    "colecovision",
];

fn md5(parts: &[&[u8]]) -> String {
    let mut hash = Md5::new();
    for p in parts {
        hash.update(p);
    }
    hex::encode(hash.finalize())
}

/// Node's `path.basename` of a path text: what follows the last separator (trailing separators aside).
fn basename(path: &str) -> &str {
    let is_sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let trimmed = path.trim_end_matches(is_sep);
    match trimmed.rfind(is_sep) {
        Some(at) => &trimmed[at + 1..],
        None => {
            // A drive prefix is not part of the name ("C:game.zip").
            if cfg!(windows) && trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
                &trimmed[2..]
            } else {
                trimmed
            }
        }
    }
}

/// Node's `path.dirname` of a path text, as far as `basename(dirname(path))` needs it.
fn dirname(path: &str) -> &str {
    let is_sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let trimmed = path.trim_end_matches(is_sep);
    match trimmed.rfind(is_sep) {
        Some(at) => &trimmed[..at],
        None => ".",
    }
}

/// Node's `path.extname`: from the last dot of the name, "" when there is none or the name starts with it.
fn extname(path: &str) -> &str {
    let base = basename(path);
    if base == ".." {
        return "";
    }
    match base.rfind('.') {
        None | Some(0) => "",
        Some(at) => &base[at..],
    }
}

/// The RetroAchievements hash of the ROM at `path` for console `console_id`; `None` when it cannot be computed here
/// (a disc image, a directory, a 7z, an unreadable file). Zip files of cartridge systems are opened and their ROM
/// hashed, like RetroArch does.
pub async fn ra_hash_rom(
    path: impl AsRef<Path>,
    console_id: u32,
) -> anyhow::Result<Option<String>> {
    let path = path.as_ref();
    let path_text = path.to_string_lossy();
    if console_id == RA_CONSOLE.arcade {
        return Ok(arcade_hash(&path_text));
    }
    if !can_hash(console_id) {
        return Ok(None);
    }
    let info = tokio::fs::metadata(path).await?;
    if !info.is_file() {
        return Ok(None);
    }
    let ext = extname(&path_text).to_lowercase();
    if UNHASHABLE_EXTENSIONS.contains(&ext.as_str()) {
        return Ok(None);
    }
    let data = if ext == ".zip" {
        if info.len() > MAX_ZIP_BYTES {
            return Ok(None);
        }
        read_zip_rom(path).await?
    } else {
        Some(read_head(path, info.len().min(MAX_HASH_BYTES as u64) as usize).await?)
    };
    let Some(data) = data.filter(|d| !d.is_empty()) else {
        return Ok(None);
    };
    Ok(hash_buffer(
        &data[..data.len().min(MAX_HASH_BYTES)],
        console_id,
    ))
}

/// rc_hash's per-console rules for a ROM already in memory. Exported for tests.
pub fn hash_buffer(data: &[u8], console_id: u32) -> Option<String> {
    if console_id == RA_CONSOLE.nes || console_id == RA_CONSOLE.fds {
        let magic = &data[..data.len().min(4)];
        if data.len() > 16 && (magic == b"NES\x1a" || magic == b"FDS\x1a") {
            return Some(md5(&[&data[16..]]));
        }
        return Some(md5(&[data]));
    }
    if console_id == RA_CONSOLE.snes {
        // A copier header makes the size 512 bytes more than a multiple of 8 KiB.
        let whole = data.len() / 0x2000 * 0x2000;
        return Some(md5(&[if data.len() - whole == 512 {
            &data[512..]
        } else {
            data
        }]));
    }
    if console_id == RA_CONSOLE.lynx {
        if data.len() > 64 && &data[..5] == b"LYNX\0" {
            return Some(md5(&[&data[64..]]));
        }
        return Some(md5(&[data]));
    }
    if console_id == RA_CONSOLE.atari7800 {
        if data.len() > 128 && &data[1..10] == b"ATARI7800" {
            return Some(md5(&[&data[128..]]));
        }
        return Some(md5(&[data]));
    }
    if console_id == RA_CONSOLE.pcengine {
        // As SNES, in 128 KiB units: a header makes the size 512 bytes more than a multiple of 128 KiB.
        let whole = data.len() / 0x20000 * 0x20000;
        return Some(md5(&[if data.len() - whole == 512 {
            &data[512..]
        } else {
            data
        }]));
    }
    if console_id == RA_CONSOLE.n64 {
        return n64_hash(data);
    }
    if console_id == RA_CONSOLE.nds {
        return nds_hash(data);
    }
    Some(md5(&[data]))
}

/// N64 dumps come in three byte orders; RetroAchievements hashes the big-endian (.z64) one.
fn n64_hash(data: &[u8]) -> Option<String> {
    let first = data.first().copied();
    if matches!(first, Some(0x80) | Some(0xe8) | Some(0x22)) {
        return Some(md5(&[data]));
    }
    let mut copy = data.to_vec();
    if first == Some(0x37) {
        // .v64: 16-bit words byte-swapped.
        for pair in copy.chunks_exact_mut(2) {
            pair.swap(0, 1);
        }
        return Some(md5(&[&copy]));
    }
    if first == Some(0x40) {
        // .n64: 32-bit words reversed.
        for word in copy.chunks_exact_mut(4) {
            word.reverse();
        }
        return Some(md5(&[&copy]));
    }
    None
}

fn u32_be(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn u32_le(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn u16_le(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

/// Nintendo DS: the header, the ARM9 and ARM7 code and the icon / title block, in that order.
fn nds_hash(input: &[u8]) -> Option<String> {
    let mut data = input;
    // A SuperCard dump carries a 512-byte loader in front of the ROM.
    if data.len() > 0x200 + 0x160
        && u32_be(data, 0) == 0x2e00_00ea
        && u32_be(data, 0xb0) == 0x4446_9600
    {
        data = &data[0x200..];
    }
    if data.len() < 0x160 {
        return None;
    }
    let arm9_offset = u32_le(data, 0x20) as usize;
    let arm9_size = u32_le(data, 0x2c) as usize;
    let arm7_offset = u32_le(data, 0x30) as usize;
    let arm7_size = u32_le(data, 0x3c) as usize;
    let icon_offset = u32_le(data, 0x68) as usize;
    if arm9_size as u64 + arm7_size as u64 > 16 * 1024 * 1024 {
        return None;
    }
    let slice = |offset: usize, size: usize| -> Vec<u8> {
        let mut out = vec![0u8; size];
        if offset < data.len() {
            let end = data.len().min(offset.saturating_add(size));
            out[..end - offset].copy_from_slice(&data[offset..end]);
        }
        out
    };
    Some(md5(&[
        &data[..0x160],
        &slice(arm9_offset, arm9_size),
        &slice(arm7_offset, arm7_size),
        &slice(icon_offset, 0xa00),
    ]))
}

/// Arcade: the set's name, not its contents ("galaga.zip" -> md5("galaga")).
fn arcade_hash(path: &str) -> Option<String> {
    let ext = extname(path);
    let base = basename(path);
    // `basename(path, ext)`: the name without its extension (a name that is all extension stays whole).
    let name = if !ext.is_empty() && base.len() > ext.len() && base.ends_with(ext) {
        &base[..base.len() - ext.len()]
    } else {
        base
    };
    if name.is_empty() {
        return None;
    }
    let folder = basename(dirname(path)).to_lowercase();
    let text = if ARCADE_FOLDER_PREFIXES.contains(&folder.as_str()) {
        format!("{folder}_{name}")
    } else {
        name.to_string()
    };
    Some(md5(&[text.as_bytes()]))
}

/// As much of `buffer` as the file has from `position` on; the rest stays zero (a short read, as `handle.read`).
async fn read_at(file: &mut File, buffer: &mut [u8], position: u64) -> std::io::Result<usize> {
    file.seek(SeekFrom::Start(position)).await?;
    let mut read = 0;
    while read < buffer.len() {
        let n = file.read(&mut buffer[read..]).await?;
        if n == 0 {
            break;
        }
        read += n;
    }
    Ok(read)
}

async fn read_head(path: &Path, bytes: usize) -> anyhow::Result<Vec<u8>> {
    let mut handle = File::open(path).await?;
    let mut buffer = vec![0u8; bytes];
    let read = read_at(&mut handle, &mut buffer, 0).await?;
    buffer.truncate(read);
    Ok(buffer)
}

/// The first ROM of a zip (stored or deflated entries; no zip64, no encryption): what RetroArch loads from it.
/// `None` when the archive holds nothing usable.
pub async fn read_zip_rom(path: impl AsRef<Path>) -> anyhow::Result<Option<Vec<u8>>> {
    let path = path.as_ref();
    let mut handle = File::open(path).await?;
    let size = handle.metadata().await?.len();
    let tail_size = size.min(0xffff + 22) as usize;
    let mut tail = vec![0u8; tail_size];
    read_at(&mut handle, &mut tail, size - tail_size as u64).await?;
    let mut eocd: Option<usize> = None;
    if tail.len() >= 22 {
        for i in (0..=tail.len() - 22).rev() {
            if u32_le(&tail, i) == 0x0605_4b50 {
                eocd = Some(i);
                break;
            }
        }
    }
    let Some(eocd) = eocd else {
        return Ok(None);
    };
    let entries = u16_le(&tail, eocd + 10) as usize;
    let dir_size = u32_le(&tail, eocd + 12) as u64;
    let dir_offset = u32_le(&tail, eocd + 16) as u64;
    if dir_offset + dir_size > size {
        return Ok(None);
    }
    let mut dir = vec![0u8; dir_size as usize];
    read_at(&mut handle, &mut dir, dir_offset).await?;
    let mut at = 0usize;
    let mut n = 0usize;
    while n < entries && at + 46 <= dir.len() {
        n += 1;
        if u32_le(&dir, at) != 0x0201_4b50 {
            return Ok(None);
        }
        let flags = u16_le(&dir, at + 8);
        let method = u16_le(&dir, at + 10);
        let compressed = u32_le(&dir, at + 20) as u64;
        let uncompressed = u32_le(&dir, at + 24) as u64;
        let name_length = u16_le(&dir, at + 28) as usize;
        let extra_length = u16_le(&dir, at + 30) as usize;
        let comment_length = u16_le(&dir, at + 32) as usize;
        let local_offset = u32_le(&dir, at + 42) as u64;
        let name_end = (at + 46 + name_length).min(dir.len());
        let name = String::from_utf8_lossy(&dir[at + 46..name_end]).into_owned();
        at += 46 + name_length + extra_length + comment_length;
        if name.ends_with('/')
            || ZIP_SKIP_EXTENSIONS.contains(&extname(&name).to_lowercase().as_str())
        {
            continue;
        }
        if flags & 1 != 0 || (method != 0 && method != 8) {
            return Ok(None);
        }
        if uncompressed > MAX_ZIP_BYTES || compressed > MAX_ZIP_BYTES {
            return Ok(None);
        }
        let mut local = [0u8; 30];
        read_at(&mut handle, &mut local, local_offset).await?;
        if u32_le(&local, 0) != 0x0403_4b50 {
            return Ok(None);
        }
        let data_offset = local_offset + 30 + u16_le(&local, 26) as u64 + u16_le(&local, 28) as u64;
        if data_offset + compressed > size || compressed == 0 {
            return Ok(None);
        }
        if method == 0 {
            let mut raw = vec![0u8; (compressed as usize).min(MAX_HASH_BYTES)];
            read_at(&mut handle, &mut raw, data_offset).await?;
            return Ok(Some(raw));
        }
        return Ok(Some(
            inflate_head(path.to_path_buf(), data_offset, compressed).await?,
        ));
    }
    Ok(None)
}

/// Inflate a deflated zip entry off the async threads (streamed, on a blocking thread) and stop at MAX_HASH_BYTES,
/// whatever size the archive claims: rcheevos hashes no more than that.
async fn inflate_head(path: PathBuf, offset: u64, length: u64) -> anyhow::Result<Vec<u8>> {
    let inflated = crate::main_process::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let mut input = std::fs::File::open(&path)?;
        input.seek(SeekFrom::Start(offset))?;
        inflate_raw(&mut input.take(length), MAX_HASH_BYTES)
    })
    .await??;
    Ok(inflated)
}

/// Raw deflate data, inflated up to `limit` bytes. Data that ends before the deflate stream does is an error, as in
/// Node ("unexpected end of file"): flate2's own readers give the part they could read as if it were everything, which
/// would be hashed as another ROM.
fn inflate_raw(input: &mut impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    use flate2::{Decompress, FlushDecompress, Status};
    use std::io::{Error, ErrorKind};

    let mut inflate = Decompress::new(false);
    let mut out: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut window = vec![0u8; 64 * 1024];
    let (mut at, mut end) = (0usize, 0usize);
    loop {
        if at == end {
            at = 0;
            end = input.read(&mut chunk)?;
        }
        let (read_before, written_before) = (inflate.total_in(), inflate.total_out());
        let status = inflate
            .decompress(&chunk[at..end], &mut window, FlushDecompress::None)
            .map_err(|err| Error::new(ErrorKind::InvalidData, err))?;
        let read = (inflate.total_in() - read_before) as usize;
        let written = (inflate.total_out() - written_before) as usize;
        at += read;
        out.extend_from_slice(&window[..written]);
        if out.len() >= limit {
            out.truncate(limit);
            return Ok(out);
        }
        if status == Status::StreamEnd {
            return Ok(out);
        }
        // Nothing left to read and nothing more came out: the stream is cut off.
        if read == 0 && written == 0 && at == end && end == 0 {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "unexpected end of file",
            ));
        }
        // No progress on data that is there cannot happen with an empty window; never loop on it.
        if read == 0 && written == 0 && at < end {
            return Err(Error::new(ErrorKind::InvalidData, "invalid deflate data"));
        }
    }
}

/// JavaScript's `\s`.
const JS_SPACE: &str = r"[\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

struct TitlePatterns {
    marks: Regex,
    tags: Regex,
    hack: Regex,
    ampersand: Regex,
    trailing_article: Regex,
    leading_article: Regex,
    punctuation: Regex,
}

static TITLE_PATTERNS: LazyLock<TitlePatterns> = LazyLock::new(|| {
    let re = |pattern: String| Regex::new(&pattern).expect("a valid pattern");
    TitlePatterns {
        marks: re(r"\p{M}".to_string()),
        tags: re(format!(r"{JS_SPACE}*[(\[][^)\]]*[)\]]")),
        hack: re(format!(r"^~[^~]*~{JS_SPACE}*")),
        ampersand: re("&".to_string()),
        trailing_article: re(format!(r",{JS_SPACE}*(the|a|an)(?-u:\b)")),
        leading_article: re(format!(r"^(the|a|an){JS_SPACE}+")),
        punctuation: re(r"[^\p{L}\p{N}]+".to_string()),
    }
});

/// A title reduced for matching ROM names to RetroAchievements titles: no region / revision tags, no articles,
/// no punctuation, lower case. "Legend of Zelda, The - A Link to the Past (USA)" -> "legend of zelda a link to the past".
pub fn match_title(title: &str) -> String {
    let p = &*TITLE_PATTERNS;
    let text: String = title.nfkd().collect();
    let text = p.marks.replace_all(&text, "");
    let text = p.tags.replace_all(&text, " ");
    let text = p.hack.replace(&text, "");
    let text = text.to_lowercase();
    let text = p.ampersand.replace_all(&text, " and ");
    let text = p.trailing_article.replace_all(&text, " ");
    let text = p.leading_article.replace(&text, "");
    let text = p.punctuation.replace_all(&text, " ");
    js_trim(&text).to_string()
}
