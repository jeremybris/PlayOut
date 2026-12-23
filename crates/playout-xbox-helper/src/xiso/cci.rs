//! CCI ("CCIM"): an image stored as 2048-byte sectors, each raw or LZ4, with the index of sector offsets at
//! the end of the file. A split set (`name.1.cci`, `name.2.cci`...) is a row of complete CCI files, each
//! holding the next run of sectors (the CCISharp library in the original).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::ciso::{discover_contiguous, SectorSource, SectorStream};
use super::*;
use crate::error::{CancelToken, Result};

pub const CCI_MAGIC: u32 = 0x4D49_4343; // "CCIM"
const HEADER_SIZE: usize = 32;
const SECTOR: usize = SECTOR_SIZE as usize;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// `game.2.cci` -> (`game`, 2): the last numeric sub-extension, without leading zeros.
fn parse_part(path: &str) -> Option<(&str, u64)> {
    let lower = path.to_lowercase();
    let stem = &path[..lower.strip_suffix(".cci")?.len()];
    let dot = stem.rfind('.')?;
    let number = &stem[dot + 1..];
    if number.is_empty() || number.starts_with('0') || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((&stem[..dot], number.parse().ok()?))
}

pub fn is_split_path(path: &str) -> bool {
    parse_part(path).is_some()
}

/// The files of the set `path` belongs to: any numbered part leads to the whole set from `.1` on.
fn part_paths(path: &str) -> io::Result<Vec<PathBuf>> {
    match parse_part(path) {
        Some((base, _)) => discover_contiguous(base, ".cci", "Split CCI"),
        None => Ok(if Path::new(path).is_file() { vec![PathBuf::from(path)] } else { Vec::new() }),
    }
}

struct Part {
    file: File,
    index: Vec<u32>,
    first_sector: u64,
    sectors: u64,
}

fn read_full(file: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<bool> {
    file.seek(SeekFrom::Start(offset))?;
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            return Ok(false);
        }
        filled += n;
    }
    Ok(true)
}

/// The header of one CCI file: (image bytes, index offset), or `None` when it is not a CCI header.
fn read_header(file: &mut File) -> io::Result<Option<(u64, u64)>> {
    let mut header = [0u8; HEADER_SIZE];
    if !read_full(file, 0, &mut header)? {
        return Ok(None);
    }
    let size = le64(&header, 8);
    let ok = le32(&header, 0) == CCI_MAGIC
        && le32(&header, 4) == HEADER_SIZE as u32
        && le32(&header, 24) == SECTOR_SIZE as u32
        && header[28] == 1
        && header[29] == 2
        && size != 0
        && size % SECTOR_SIZE == 0;
    Ok(ok.then_some((size, le64(&header, 16))))
}

/// Whether `path` is a CCI (or a part of a split one) this reader can open.
pub fn try_detect(path: &str) -> io::Result<bool> {
    let parts = part_paths(path)?;
    let Some(first) = parts.first() else { return Ok(false) };
    if read_header(&mut File::open(first)?)?.is_none() {
        return Ok(false);
    }
    for (index, part) in parts.iter().enumerate().skip(1) {
        if read_header(&mut File::open(part)?)?.is_none() {
            return Err(invalid(format!(
                "Split CCI part {} is not a CCI file (mixed split parts): '{}'.",
                index + 1,
                part.display()
            )));
        }
    }
    Ok(true)
}

pub struct CciSource {
    parts: Vec<Part>,
    length: u64,
}

impl CciSource {
    pub fn open(path: &str) -> io::Result<Self> {
        let paths = part_paths(path)?;
        if paths.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("Image not found: {path}")));
        }
        let mut parts = Vec::with_capacity(paths.len());
        let mut first_sector = 0u64;
        for path in &paths {
            let mut file = File::open(path)?;
            let Some((size, index_offset)) = read_header(&mut file)? else {
                return Err(invalid(format!("Not a CCI file (bad header): '{}'.", path.display())));
            };
            let sectors = size / SECTOR_SIZE;
            let file_length = file.metadata()?.len();
            let index_bytes = (sectors + 1) * 4;
            if index_offset < HEADER_SIZE as u64 || index_offset.saturating_add(index_bytes) > file_length {
                return Err(invalid(format!("CCI index table exceeds file length: '{}'.", path.display())));
            }
            let mut raw = vec![0u8; index_bytes as usize];
            if !read_full(&mut file, index_offset, &mut raw)? {
                return Err(invalid(format!("CCI index table exceeds file length: '{}'.", path.display())));
            }
            let index = raw.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
            parts.push(Part { file, index, first_sector, sectors });
            first_sector += sectors;
        }
        Ok(CciSource { parts, length: first_sector * SECTOR_SIZE })
    }
}

impl SectorSource for CciSource {
    fn image_len(&self) -> u64 {
        self.length
    }

    fn read_sector(&mut self, sector: u64, out: &mut [u8]) -> io::Result<()> {
        let Some(part) = self.parts.iter_mut().find(|p| sector >= p.first_sector && sector < p.first_sector + p.sectors)
        else {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "sector beyond the end of the CCI image"));
        };
        let n = (sector - part.first_sector) as usize;
        let (entry, next) = (part.index[n], part.index[n + 1]);
        let position = ((entry & 0x7FFF_FFFF) as u64) << 2;
        let end = ((next & 0x7FFF_FFFF) as u64) << 2;
        if entry & 0x8000_0000 == 0 {
            if !read_full(&mut part.file, position, &mut out[..SECTOR])? {
                return Err(invalid(format!("CCI sector {sector} lies beyond the end of the file")));
            }
            return Ok(());
        }
        // LZ4: one byte saying how much padding follows the block, the block, the padding.
        let span = end.saturating_sub(position) as usize;
        if span < 2 || span > SECTOR + 64 {
            return Err(invalid(format!("CCI sector {sector} has an invalid compressed size ({span} bytes)")));
        }
        let mut payload = vec![0u8; span];
        if !read_full(&mut part.file, position, &mut payload)? {
            return Err(invalid(format!("CCI sector {sector} lies beyond the end of the file")));
        }
        let padding = payload[0] as usize;
        if padding + 1 >= span {
            return Err(invalid(format!("CCI sector {sector} has an invalid padding length ({padding})")));
        }
        match lz4_flex::block::decompress(&payload[1..span - padding], SECTOR) {
            Ok(data) if data.len() == SECTOR => {
                out[..SECTOR].copy_from_slice(&data);
                Ok(())
            }
            _ => Err(invalid(format!("CCI sector {sector} could not be decompressed"))),
        }
    }
}

/// Opens a CCI as an image.
pub fn open(path: &str) -> io::Result<Image> {
    let stream = SectorStream::new(CciSource::open(path)?);
    let length = stream.len();
    Ok(Image::new(Box::new(stream), length))
}

/// Writes the image a CCI holds as a plain ISO.
pub fn decompress_to_iso(input: &str, out: &Path, cancel: &CancelToken, progress: Progress<'_>) -> Result<()> {
    let mut source = CciSource::open(input)?;
    let length = source.image_len();
    let mut target = io::BufWriter::with_capacity(1 << 20, File::create(out)?);
    let mut buffer = vec![0u8; SECTOR];
    let mut written = 0u64;
    for sector in 0..length / SECTOR_SIZE {
        cancel.check()?;
        source.read_sector(sector, &mut buffer)?;
        target.write_all(&buffer)?;
        written += SECTOR_SIZE;
        if sector % 64 == 63 || written == length {
            progress(ProgressEvent::FileProgress { size: written, count: length });
        }
    }
    target.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbered_parts_are_recognised() {
        assert_eq!(parse_part("C:/games/halo.2.CCI"), Some(("C:/games/halo", 2)));
        assert_eq!(parse_part("halo.cci"), None);
        assert_eq!(parse_part("halo.01.cci"), None);
        assert_eq!(parse_part("halo.v2.cci"), None);
    }
}
