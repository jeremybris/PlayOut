//! CSO (CISO): an image stored as 2048-byte sectors, each raw, DEFLATE (version 1) or LZ4 (version 2), behind
//! an index of sector offsets. A split set (`name.1.cso`, `name.2.cso`...) keeps every byte at its position
//! in the whole: part n simply starts where part n-1 stopped.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::*;
use crate::error::{CancelToken, HelperError, Result};

pub const CISO_MAGIC: u32 = 0x4F53_4943; // "CISO"
const HEADER_SIZE: u64 = 24;
const SECTOR: usize = SECTOR_SIZE as usize;
/// No compressed sector is longer than this.
const MAX_SPAN: u64 = 8192;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Something that hands out an image sector by sector.
pub trait SectorSource {
    /// The image's length in bytes.
    fn image_len(&self) -> u64;
    fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> io::Result<()>;
}

/// A sector source as a seekable stream (one sector is kept decoded).
pub struct SectorStream<S: SectorSource> {
    source: S,
    position: u64,
    cached: Option<u64>,
    buffer: Vec<u8>,
}

impl<S: SectorSource> SectorStream<S> {
    pub fn new(source: S) -> Self {
        SectorStream { source, position: 0, cached: None, buffer: vec![0u8; SECTOR] }
    }

    pub fn len(&self) -> u64 {
        self.source.image_len()
    }
}

impl<S: SectorSource> Read for SectorStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let length = self.source.image_len();
        if self.position >= length || buf.is_empty() {
            return Ok(0);
        }
        let sector = self.position / SECTOR_SIZE;
        if self.cached != Some(sector) {
            self.cached = None;
            self.source.read_sector(sector, &mut self.buffer)?;
            self.cached = Some(sector);
        }
        let inside = (self.position % SECTOR_SIZE) as usize;
        let take = buf.len().min(SECTOR - inside).min((length - self.position) as usize);
        buf[..take].copy_from_slice(&self.buffer[inside..inside + take]);
        self.position += take as u64;
        Ok(take)
    }
}

impl<S: SectorSource> Seek for SectorStream<S> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.position = resolve_seek(pos, self.position, self.source.image_len())?;
        Ok(self.position)
    }
}

// ---------------------------------------------------------------- split sets

/// The parts `base.1.ext`, `base.2.ext`... that exist, in order, stopping at the first gap. A part beyond
/// a gap means the set is incomplete, which is an error rather than a shorter image.
pub fn discover_contiguous(base: &str, extension: &str, what: &str) -> io::Result<Vec<PathBuf>> {
    let base_path = Path::new(base);
    let folder = match base_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let stem = base_path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let extension = extension.to_lowercase();
    // number -> path, for every "<stem>.<n><ext>" in the folder (names matched without regard to case)
    let mut numbered: Vec<(u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(&folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        let Some(rest) = name.strip_prefix(&format!("{stem}.")) else { continue };
        let Some(number) = rest.strip_suffix(&extension) else { continue };
        if number.is_empty() || number.starts_with('0') || !number.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(n) = number.parse::<u64>() {
            if entry.path().is_file() {
                numbered.push((n, entry.path()));
            }
        }
    }
    numbered.sort_by_key(|(n, _)| *n);
    let mut parts = Vec::new();
    let mut expected = 1u64;
    for (n, path) in numbered {
        if n == expected {
            parts.push(path);
            expected += 1;
        } else if n > expected {
            return Err(invalid(format!(
                "{what} part {expected} is missing but part {n} exists (incomplete split set): '{}'.",
                path.display()
            )));
        }
    }
    Ok(parts)
}

pub fn is_split_path(path: &str) -> bool {
    path.to_lowercase().ends_with(".1.cso")
}

fn part_paths(path: &str) -> io::Result<Vec<PathBuf>> {
    if !is_split_path(path) {
        return Ok(if Path::new(path).is_file() { vec![PathBuf::from(path)] } else { Vec::new() });
    }
    discover_contiguous(&path[..path.len() - 6], &path[path.len() - 4..], "Split CISO")
}

/// The length of the whole set: the last part's length, every part longer than the one before it.
fn validate_part_sizes(parts: &[PathBuf]) -> io::Result<u64> {
    let (mut previous, mut length) = (0u64, 0u64);
    for (index, part) in parts.iter().enumerate() {
        length = std::fs::metadata(part)?.len();
        if length == 0 {
            return Err(invalid(format!(
                "Split CISO part {} is empty (missing, truncated or mixed split parts?): '{}'.",
                index + 1,
                part.display()
            )));
        }
        if index > 0 && length <= previous {
            return Err(invalid(format!(
                "Split CISO part {} length {length} is not larger than part {index} length {previous} (corrupt or mixed split parts): '{}'.",
                index + 1,
                part.display()
            )));
        }
        previous = length;
    }
    Ok(length)
}

/// The image length a CSO header claims, when the header is one this reader takes.
fn read_header_length(path: &Path) -> io::Result<Option<u64>> {
    let mut header = [0u8; HEADER_SIZE as usize];
    let mut file = File::open(path)?;
    let mut filled = 0;
    while filled < header.len() {
        let n = file.read(&mut header[filled..])?;
        if n == 0 {
            return Ok(None);
        }
        filled += n;
    }
    let length = le64(&header, 8);
    let ok = le32(&header, 0) == CISO_MAGIC
        && le32(&header, 4) == HEADER_SIZE as u32
        && le32(&header, 16) == SECTOR_SIZE as u32
        && matches!(header[20], 1 | 2)
        && length != 0
        && length <= i64::MAX as u64;
    Ok(ok.then_some(length))
}

/// Whether `path` is a CSO (or the first part of a split one) this reader can open. An index that cannot
/// fit the file is an error: the set is truncated or mixed.
pub fn try_detect(path: &str) -> io::Result<bool> {
    let parts = part_paths(path)?;
    let Some(first) = parts.first() else { return Ok(false) };
    let Some(length) = read_header_length(first)? else { return Ok(false) };
    let composite = validate_part_sizes(&parts)?;
    let entries = length.div_ceil(SECTOR_SIZE) + 1;
    if entries > i32::MAX as u64 {
        return Err(invalid(format!("CISO index too large ({entries} entries) for claimed size {length}: '{path}'.")));
    }
    if composite < HEADER_SIZE + entries * 4 {
        return Err(invalid(format!(
            "CISO index table ({} bytes) does not fit the {composite}-byte image (truncated, missing or mixed split parts): '{path}'.",
            entries * 4
        )));
    }
    Ok(true)
}

// ---------------------------------------------------------------- reading

pub struct CisoSource {
    /// Each part with the composite offset it ends at.
    parts: Vec<(File, u64)>,
    index: Vec<u32>,
    length: u64,
    version: u8,
    align: u8,
}

impl CisoSource {
    pub fn open(path: &str) -> io::Result<Self> {
        let paths = part_paths(path)?;
        if paths.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("Image not found: {path}")));
        }
        let composite = validate_part_sizes(&paths)?;
        let mut parts = Vec::with_capacity(paths.len());
        for part in &paths {
            let file = File::open(part)?;
            let end = file.metadata()?.len();
            parts.push((file, end));
        }
        let mut source = CisoSource { parts, index: Vec::new(), length: 0, version: 0, align: 0 };
        let mut header = [0u8; HEADER_SIZE as usize];
        source.read_composite(0, &mut header).map_err(|_| invalid("Not a CISO file (bad magic)"))?;
        if le32(&header, 0) != CISO_MAGIC {
            return Err(invalid("Not a CISO file (bad magic)"));
        }
        if le32(&header, 4) != HEADER_SIZE as u32 {
            return Err(invalid(format!("Unsupported CISO header size {}", le32(&header, 4))));
        }
        let (version, align) = (header[20], header[21]);
        if !matches!(version, 1 | 2) {
            return Err(invalid(format!("Unsupported CISO version {version}")));
        }
        if le32(&header, 16) != SECTOR_SIZE as u32 {
            return Err(invalid(format!("Unsupported CISO block size {}", le32(&header, 16))));
        }
        if align > 2 {
            return Err(invalid(format!("Unsupported CISO index alignment {align} (expected 0..2)")));
        }
        let length = le64(&header, 8);
        let entries = length.div_ceil(SECTOR_SIZE) + 1;
        if entries > i32::MAX as u64 || HEADER_SIZE + entries * 4 > composite {
            return Err(invalid("CISO index table exceeds stream length"));
        }
        let mut raw = vec![0u8; (entries * 4) as usize];
        source.read_composite(HEADER_SIZE, &mut raw)?;
        source.index = raw.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        source.length = length;
        source.version = version;
        source.align = align;
        Ok(source)
    }

    fn composite_len(&self) -> u64 {
        self.parts.last().map_or(0, |(_, end)| *end)
    }

    /// Reads at a position of the whole set: each part holds its bytes at their global position.
    fn read_composite(&mut self, mut offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let Some((file, end)) = self.parts.iter_mut().find(|(_, end)| offset < *end) else {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "CISO data ends before its index says"));
            };
            let take = (buf.len() - done).min((*end - offset) as usize);
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut buf[done..done + take])?;
            done += take;
            offset += take as u64;
        }
        Ok(())
    }

    fn inflate(payload: &[u8]) -> Option<Vec<u8>> {
        let mut out = vec![0u8; SECTOR];
        let mut decoder = flate2::Decompress::new(false);
        match decoder.decompress(payload, &mut out, flate2::FlushDecompress::Finish) {
            Ok(_) if decoder.total_out() == SECTOR as u64 => Some(out),
            _ => None,
        }
    }

    fn unlz4(payload: &[u8]) -> Option<Vec<u8>> {
        match lz4_flex::block::decompress(payload, SECTOR) {
            Ok(out) if out.len() == SECTOR => Some(out),
            _ => None,
        }
    }

    /// A compressed sector's bytes. Version 2 payloads start with a size word (its top bit: stored raw);
    /// writers disagree on padding, so a payload that does not decode as told is retried without its
    /// trailing zero padding and with the other codec.
    fn decode(&self, payload: &[u8]) -> Option<Vec<u8>> {
        if self.version == 2 && payload.len() >= 4 {
            let word = le32(payload, 0);
            let claimed = (word & 0x7FFF_FFFF) as usize;
            if let Some(body) = payload.get(4..4 + claimed) {
                if word & 0x8000_0000 != 0 {
                    if claimed == SECTOR {
                        return Some(body.to_vec());
                    }
                } else if let Some(out) = Self::unlz4(body) {
                    return Some(out);
                }
            }
        }
        let max_trim = ((1usize << self.align) - 1).max(3);
        for trim in 0..=max_trim.min(payload.len().saturating_sub(1)) {
            if trim > 0 && payload[payload.len() - trim] != 0 {
                break;
            }
            let candidate = &payload[..payload.len() - trim];
            let decoded = if self.version == 2 {
                Self::unlz4(candidate).or_else(|| Self::inflate(candidate))
            } else {
                Self::inflate(candidate).or_else(|| Self::unlz4(candidate))
            };
            if decoded.is_some() {
                return decoded;
            }
        }
        None
    }
}

impl SectorSource for CisoSource {
    fn image_len(&self) -> u64 {
        self.length
    }

    fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> io::Result<()> {
        let n = sector as usize;
        if n + 1 >= self.index.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "sector beyond the end of the CISO image"));
        }
        let (entry, next) = (self.index[n], self.index[n + 1]);
        let offset = ((entry & 0x7FFF_FFFF) as u64) << self.align;
        let end = ((next & 0x7FFF_FFFF) as u64) << self.align;
        let flagged = entry & 0x8000_0000 != 0;
        // Version 1 flags the sectors stored as they are; version 2 flags the LZ4 ones.
        let plain = if self.version == 2 { !flagged } else { flagged };
        if plain {
            return self.read_composite(offset, &mut out[..SECTOR]);
        }
        let mut span = end.saturating_sub(offset);
        if n + 2 == self.index.len() {
            // the last sector's end marker may stop short of the alignment padding
            span = (span + (1u64 << self.align) - 1).min(self.composite_len().saturating_sub(offset));
        }
        if span == 0 || span > MAX_SPAN {
            return Err(invalid(format!(
                "Failed to decompress CISO sector ({span}-byte payload, version {}, expected {SECTOR} bytes)",
                self.version
            )));
        }
        let mut payload = vec![0u8; span as usize];
        self.read_composite(offset, &mut payload)?;
        match self.decode(&payload) {
            Some(data) => {
                out[..SECTOR].copy_from_slice(&data);
                Ok(())
            }
            None => Err(invalid(format!(
                "Failed to decompress CISO sector ({span}-byte payload, version {}, expected {SECTOR} bytes)",
                self.version
            ))),
        }
    }
}

/// Opens a CSO as an image.
pub fn open(path: &str) -> io::Result<Image> {
    let stream = SectorStream::new(CisoSource::open(path)?);
    let length = stream.len();
    Ok(Image::new(Box::new(stream), length))
}

/// Writes the image a CSO holds as a plain ISO of exactly the length the header claims.
pub fn decompress_to_iso(input: &str, out: &Path, cancel: &CancelToken, progress: Progress<'_>) -> Result<()> {
    let mut source = CisoSource::open(input)?;
    let length = source.image_len();
    let sectors = length.div_ceil(SECTOR_SIZE);
    let mut target = io::BufWriter::with_capacity(1 << 20, File::create(out)?);
    progress(ProgressEvent::FileCount { count: sectors });
    let mut buffer = vec![0u8; SECTOR];
    let mut written = 0u64;
    for sector in 0..sectors {
        cancel.check()?;
        source.read_sector(sector, &mut buffer)?;
        let take = (length - written).min(SECTOR_SIZE) as usize;
        target.write_all(&buffer[..take])?;
        written += take as u64;
        progress(ProgressEvent::FileAdded { size: take as u64, sector: sector + 1 });
    }
    target.flush()?;
    if written != length {
        return Err(HelperError::invalid_data(format!(
            "CISO payload truncated: decoded {written} of {length} claimed bytes"
        )));
    }
    Ok(())
}
