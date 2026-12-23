//! A small reader for .tar.gz archives (port of `src/main/util/tar.ts`).
//!
//! The archive is gunzipped as a stream and read header by header, and only the regular files whose exact names are
//! asked for are written, each to the one path given for it. So an entry named `../x`, an absolute name or any
//! other name is never written anywhere (it is skipped), and a wanted name that arrives as a link, a device or
//! anything but a regular file fails the read. ustar, GNU (`L` long names) and pax (`x` path / size records)
//! headers are read; every header's checksum is checked, and the number and size of the entries are capped.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::MultiGzDecoder;
use indexmap::IndexMap;
use thiserror::Error;

use super::text::js_trim;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TarLimits {
    /// The largest entry (bytes, as its header says).
    pub max_entry_bytes: u64,
    /// All entries together (bytes, as their headers say).
    pub max_total_bytes: u64,
    /// The most entries, headers of long names and pax records included.
    pub max_entries: u64,
}

pub const DEFAULT_TAR_LIMITS: TarLimits = TarLimits {
    max_entry_bytes: 256 * 1024 * 1024,
    max_total_bytes: 512 * 1024 * 1024,
    max_entries: 64,
};

impl Default for TarLimits {
    fn default() -> Self {
        DEFAULT_TAR_LIMITS
    }
}

/// A pax record or a GNU long name is a few hundred bytes: anything larger is no such header.
const META_MAX_BYTES: u64 = 64 * 1024;
const BLOCK: usize = 512;
/// `Number.MAX_SAFE_INTEGER`: the largest number the TypeScript took from a header.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// The archive is not one PlayOut can read (its message says why).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct TarError {
    pub message: String,
}

impl TarError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Reads exact byte counts from a stream of chunks, without joining the whole stream.
struct ChunkReader<R: Read> {
    source: R,
    buffer: Vec<u8>,
    /// Where the unread bytes start in `buffer`.
    at: usize,
    ended: bool,
}

impl<R: Read> ChunkReader<R> {
    fn new(source: R) -> Self {
        Self {
            source,
            buffer: Vec::new(),
            at: 0,
            ended: false,
        }
    }

    fn have(&self) -> usize {
        self.buffer.len() - self.at
    }

    fn fill(&mut self, n: usize) -> Result<(), TarError> {
        let mut chunk = [0u8; 64 * 1024];
        while self.have() < n && !self.ended {
            match self.source.read(&mut chunk) {
                Ok(0) => self.ended = true,
                Ok(got) => {
                    if self.at > 0 && self.at == self.buffer.len() {
                        self.buffer.clear();
                        self.at = 0;
                    }
                    self.buffer.extend_from_slice(&chunk[..got]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => {
                    return Err(TarError::new(format!(
                        "the archive could not be unpacked: {err}"
                    )))
                }
            }
        }
        Ok(())
    }

    fn take(&mut self, n: usize) -> Vec<u8> {
        let out = self.buffer[self.at..self.at + n].to_vec();
        self.at += n;
        if self.at == self.buffer.len() {
            self.buffer.clear();
            self.at = 0;
        } else if self.at > 1024 * 1024 {
            self.buffer.drain(..self.at);
            self.at = 0;
        }
        out
    }

    /// Exactly `n` bytes, or `None` when the stream ends first.
    fn read(&mut self, n: usize) -> Result<Option<Vec<u8>>, TarError> {
        self.fill(n)?;
        Ok(if self.have() < n {
            None
        } else {
            Some(self.take(n))
        })
    }

    /// 1 to `max` bytes, or `None` at the end of the stream.
    fn read_some(&mut self, max: usize) -> Result<Option<Vec<u8>>, TarError> {
        self.fill(1)?;
        if self.have() == 0 {
            return Ok(None);
        }
        let n = self.have().min(max);
        Ok(Some(self.take(n)))
    }

    /// Whether the stream ends here.
    fn at_end(&mut self) -> Result<bool, TarError> {
        self.fill(1)?;
        Ok(self.have() == 0)
    }
}

/// A NUL-terminated field as text.
fn field(block: &[u8], start: usize, length: usize) -> String {
    let end = (start + length).min(block.len());
    let raw = &block[start.min(end)..end];
    let raw = match raw.iter().position(|b| *b == 0) {
        Some(nul) => &raw[..nul],
        None => raw,
    };
    String::from_utf8_lossy(raw).into_owned()
}

/// A numeric field: octal text, or GNU's base-256 (high bit set) for large values.
fn number_field(block: &[u8], start: usize, length: usize) -> Result<u64, TarError> {
    let raw = &block[start..start + length];
    if raw[0] & 0x80 != 0 {
        let mut n = u64::from(raw[0] & 0x7f);
        for byte in &raw[1..] {
            // `n` is at most 2^53 here, so this cannot overflow.
            n = n * 256 + u64::from(*byte);
            if n > MAX_SAFE_INTEGER {
                return Err(TarError::new("a header has a number too large"));
            }
        }
        return Ok(n);
    }
    let text = field(block, start, length);
    let text = js_trim(&text);
    if text.is_empty() {
        return Ok(0);
    }
    if !text.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(TarError::new("a header has a malformed number"));
    }
    // At most 12 octal digits: 36 bits.
    u64::from_str_radix(text, 8).map_err(|_| TarError::new("a header has a malformed number"))
}

/// Whether the header's stored checksum is the sum of its bytes (the checksum field counted as spaces).
fn checksum_ok(block: &[u8]) -> bool {
    let sum: u64 = block
        .iter()
        .take(BLOCK)
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                0x20
            } else {
                u64::from(*b)
            }
        })
        .sum();
    matches!(number_field(block, 148, 8), Ok(stored) if stored == sum)
}

/// A tar entry name as compared with the wanted names: no leading `./`.
pub fn normalize_tar_name(name: &str) -> String {
    let mut n = name;
    while let Some(rest) = n.strip_prefix("./") {
        n = rest;
    }
    n.to_string()
}

/// JS `Number(text)` where the answer is a safe integer above zero (a pax record's length); `None` otherwise.
fn positive_safe_integer(text: &str) -> Option<u64> {
    let t = js_trim(text);
    let radix_literal = [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ]
    .iter()
    .find_map(|(prefix, radix)| t.strip_prefix(prefix).map(|digits| (digits, *radix)));
    let n: f64 = match radix_literal {
        Some((digits, radix)) => {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return None;
            }
            digits.chars().fold(0f64, |n, c| {
                n * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            })
        }
        None => {
            // A decimal literal: digits, an optional fraction and exponent (no "inf" / "nan", which Rust reads).
            let literal = t.strip_prefix(['+', '-']).unwrap_or(t);
            if !literal.starts_with(|c: char| c.is_ascii_digit() || c == '.')
                || !literal
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
            {
                return None;
            }
            t.parse::<f64>().ok()?
        }
    };
    (n.fract() == 0.0 && n > 0.0 && n <= MAX_SAFE_INTEGER as f64).then_some(n as u64)
}

#[derive(Debug, Default)]
struct PaxRecords {
    path: Option<String>,
    size: Option<u64>,
}

/// The `path` and `size` of a pax extended header's records (`<len> <key>=<value>\n`).
fn pax_records(data: &[u8]) -> Result<PaxRecords, TarError> {
    let mut out = PaxRecords::default();
    let mut at = 0usize;
    while at < data.len() {
        let Some(space) = data[at..].iter().position(|b| *b == 0x20).map(|i| at + i) else {
            break;
        };
        // `toString('ascii')`: the high bit is dropped.
        let len_text: String = data[at..space].iter().map(|b| (b & 0x7f) as char).collect();
        let len = positive_safe_integer(&len_text)
            .and_then(|len| usize::try_from(len).ok())
            .filter(|len| at.checked_add(*len).is_some_and(|end| end <= data.len()))
            .ok_or_else(|| TarError::new("a pax header is malformed"))?;
        let end = at + len;
        let record = String::from_utf8_lossy(&data[(space + 1).min(end)..end]);
        let record = record.strip_suffix('\n').unwrap_or(&record);
        if let Some(eq) = record.find('=').filter(|eq| *eq > 0) {
            let key = &record[..eq];
            let value = &record[eq + 1..];
            if key == "path" {
                out.path = Some(value.to_string());
            } else if key == "size" {
                let size = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                    // Past u64: far past a safe integer too.
                    value.parse::<u64>().ok().filter(|n| *n <= MAX_SAFE_INTEGER)
                } else {
                    None
                };
                out.size =
                    Some(size.ok_or_else(|| TarError::new("a pax header has a malformed size"))?);
            }
        }
        at = end;
    }
    Ok(out)
}

/// Entry types that are links, devices or FIFOs: never written, and a failure at a wanted name.
const NOT_REGULAR: [u8; 5] = [b'1', b'2', b'3', b'4', b'6'];
/// Regular files: '0', the old NUL, and '7' (contiguous).
const REGULAR: [u8; 3] = [b'0', 0, b'7'];

/// What was written for one wanted name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TarWritten {
    pub size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ReadTarGzEntriesOptions {
    /// Default: [`DEFAULT_TAR_LIMITS`].
    pub limits: Option<TarLimits>,
    /// Wanted names whose absence from the archive is no failure.
    pub optional: Option<HashSet<String>>,
}

fn padding(size: u64) -> u64 {
    let block = BLOCK as u64;
    (block - (size % block)) % block
}

fn skip<R: Read>(reader: &mut ChunkReader<R>, n: u64) -> Result<(), TarError> {
    let mut left = n;
    while left > 0 {
        let got = reader
            .read_some(left.min(1024 * 1024) as usize)?
            .ok_or_else(|| TarError::new("the archive is truncated"))?;
        left -= got.len() as u64;
    }
    Ok(())
}

/// [`read_tar_gz_entries`] on the calling thread.
pub fn read_tar_gz_entries_sync<P: AsRef<Path>>(
    file: &Path,
    wanted: &IndexMap<String, P>,
    options: &ReadTarGzEntriesOptions,
) -> anyhow::Result<IndexMap<String, TarWritten>> {
    let limits = options.limits.unwrap_or(DEFAULT_TAR_LIMITS);
    // PORT-NOTE: an archive that cannot be opened was an unhandled stream error in the TypeScript (the read
    // stream's error is not passed on by `pipe`); here it is the TarError every other unreadable archive gives.
    let source = File::open(file)
        .map_err(|err| TarError::new(format!("the archive could not be unpacked: {err}")))?;
    // Every member of the file, as Node's gunzip reads them (a .gz may be several, one after the other).
    let mut reader = ChunkReader::new(MultiGzDecoder::new(source));
    let mut written: IndexMap<String, TarWritten> = IndexMap::new();
    let mut entries: u64 = 0;
    let mut total: u64 = 0;
    let mut long_name: Option<String> = None;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;

    loop {
        let Some(header) = reader.read(BLOCK)? else {
            if reader.at_end()? {
                return Err(TarError::new("the archive is truncated (no end marker)").into());
            }
            return Err(TarError::new("the archive is truncated").into());
        };
        // The end: a block of zeros (two of them, by the standard; one is enough to stop).
        if header.iter().all(|b| *b == 0) {
            break;
        }
        if !checksum_ok(&header) {
            return Err(TarError::new("a header checksum is wrong").into());
        }
        entries += 1;
        if entries > limits.max_entries {
            return Err(TarError::new("the archive has too many entries").into());
        }
        let type_ = header[156];
        let mut size = number_field(&header, 124, 12)?;
        if let Some(pax_size) = pax_size {
            if REGULAR.contains(&type_) {
                size = pax_size;
            }
        }
        if size > limits.max_entry_bytes {
            return Err(TarError::new("an entry in the archive is too large").into());
        }
        total = total.saturating_add(size);
        if total > limits.max_total_bytes {
            return Err(TarError::new("the archive is too large").into());
        }

        // Headers that describe the next entry.
        if matches!(type_, b'L' | b'x' | b'g' | b'K') {
            if size > META_MAX_BYTES {
                return Err(TarError::new("an extended header is too large").into());
            }
            let data = reader
                .read(size as usize)?
                .ok_or_else(|| TarError::new("the archive is truncated"))?;
            skip(&mut reader, padding(size))?;
            if type_ == b'L' {
                long_name = Some(field(&data, 0, data.len()));
            } else if type_ == b'x' {
                let pax = pax_records(&data)?;
                if pax.path.is_some() {
                    pax_path = pax.path;
                }
                if pax.size.is_some() {
                    pax_size = pax.size;
                }
            }
            // 'g' (global records) and 'K' (a long link name) change nothing PlayOut reads.
            continue;
        }

        let prefix = if &header[257..263] == b"ustar\0" {
            field(&header, 345, 155)
        } else {
            String::new()
        };
        let short_name = field(&header, 0, 100);
        let raw_name = pax_path.take().or(long_name.take()).unwrap_or_else(|| {
            if prefix.is_empty() {
                short_name
            } else {
                format!("{prefix}/{short_name}")
            }
        });
        long_name = None;
        pax_size = None;
        let name = normalize_tar_name(&raw_name);
        let dest = wanted.get(&name);

        if dest.is_some() && NOT_REGULAR.contains(&type_) {
            return Err(TarError::new(format!(
                "{name} in the archive is a link or a device, not a file"
            ))
            .into());
        }
        let Some(dest) = dest.filter(|_| REGULAR.contains(&type_)) else {
            // Directories, links (size 0) and every file not asked for: skipped, never written.
            skip(&mut reader, size.saturating_add(padding(size)))?;
            continue;
        };
        if written.contains_key(&name) {
            return Err(TarError::new(format!("{name} is in the archive twice")).into());
        }

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o644);
        }
        let mut handle = options.open(dest.as_ref())?;
        let mut left = size;
        while left > 0 {
            let got = reader
                .read_some(left.min(1024 * 1024) as usize)?
                .ok_or_else(|| TarError::new("the archive is truncated"))?;
            handle.write_all(&got)?;
            left -= got.len() as u64;
        }
        handle.flush()?;
        drop(handle);
        written.insert(name, TarWritten { size });
        skip(&mut reader, padding(size))?;
    }

    let missing: Vec<&str> = wanted
        .keys()
        .filter(|n| {
            !written.contains_key(*n) && !options.optional.as_ref().is_some_and(|o| o.contains(*n))
        })
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(TarError::new(format!("the archive has no {}", missing.join(", "))).into());
    }
    Ok(written)
}

/// Writes the archive's regular files named in `wanted` (normalized name -> destination path) to their
/// destinations, and returns each one's size. Fails with a [`TarError`] (`err.downcast_ref::<TarError>()`) for a
/// bad header checksum, a truncated archive, a limit passed, a wanted name that is not a regular file or comes
/// twice, or a wanted name missing from the archive (unless it is `optional`). Destinations already written are
/// left for the caller to remove.
pub async fn read_tar_gz_entries<P: AsRef<Path>>(
    file: impl AsRef<Path>,
    wanted: &IndexMap<String, P>,
    options: ReadTarGzEntriesOptions,
) -> anyhow::Result<IndexMap<String, TarWritten>> {
    let file = file.as_ref().to_path_buf();
    let wanted: IndexMap<String, PathBuf> = wanted
        .iter()
        .map(|(name, dest)| (name.clone(), dest.as_ref().to_path_buf()))
        .collect();
    // Gunzipping and writing are blocking calls: off the async threads.
    crate::main_process::spawn_blocking(move || read_tar_gz_entries_sync(&file, &wanted, &options))
        .await?
}
