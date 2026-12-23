//! The Xbox disc file system (XDVDFS, "XISO") and the containers an image comes in: plain and Redump ISO,
//! split ISO, CSO, CCI and ZArchive. This is the part the original took from the XISOSharp, CCISharp and
//! ZArchiveSharp libraries (MIT, purelogiccode), re-implemented here from the formats themselves.

pub mod avl;
pub mod cci;
pub mod ciso;
pub mod names;
pub mod reader;
pub mod source;
pub mod title;
pub mod validate;
pub mod writer;
pub mod xgd;
pub mod zar;

use std::io::{self, Read, Seek, SeekFrom};

pub const SECTOR_SIZE: u64 = 2048;
/// Where the volume descriptor sits inside the game partition.
pub const HEADER_OFFSET: u64 = 0x10000;
/// An image's length is a multiple of this.
pub const FILE_MODULUS: u64 = 0x10000;
pub const ROOT_DIRECTORY_SECTOR: u32 = 0x108;
pub const HEADER_MAGIC: &[u8; 20] = b"MICROSOFT*XBOX*MEDIA";
pub const OPTIMIZED_TAG_OFFSET: u64 = 31337;
pub const OPTIMIZED_TAG: &[u8; 24] = b"in!xiso!2.7.1 (01.11.14)";
/// How much of the tag has to match for an image to count as optimized ("in!xiso").
pub const OPTIMIZED_TAG_MIN: usize = 7;
pub const PAD_BYTE: u8 = 0xFF;
/// Offset of the name inside a directory entry.
pub const FILENAME_OFFSET: usize = 14;
/// The unused bytes of the volume descriptor between the timestamp and the closing magic.
pub const UNUSED_SIZE: usize = 0x7C8;
pub const ATTRIBUTE_DIRECTORY: u8 = 0x10;
pub const ATTRIBUTE_ARCHIVE: u8 = 0x20;
pub const ATTRIBUTE_RESERVED_MASK: u8 = 0x48;
pub const ATTRIBUTE_VALID_MASK: u8 = 0xB7;
pub const COPY_BUFFER_SIZE: usize = 0x20_0000;
pub const MAX_TOC_ENTRIES_PER_TABLE: usize = 65536;
pub const MAX_TOC_DEPTH: usize = 64;
pub const MAX_TOC_STACK_FRAMES: usize = 100_000;

pub trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// A disc image as a seekable byte stream of known length, whatever container it comes from.
pub struct Image {
    inner: Box<dyn ReadSeek>,
    length: u64,
}

impl Image {
    pub fn new(inner: Box<dyn ReadSeek>, length: u64) -> Self {
        Image { inner, length }
    }

    /// A plain file.
    pub fn from_file(file: std::fs::File) -> io::Result<Self> {
        let length = file.metadata()?.len();
        Ok(Image { inner: Box::new(file), length })
    }

    pub fn len(&self) -> u64 {
        self.length
    }

    /// Reads at `offset` until `buf` is full or the image ends; returns the bytes read.
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.length || buf.is_empty() {
            return Ok(0);
        }
        self.inner.seek(SeekFrom::Start(offset))?;
        let mut done = 0;
        while done < buf.len() {
            match self.inner.read(&mut buf[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }

    pub fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let n = self.read_at(offset, buf)?;
        if n == buf.len() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Unable to read beyond the end of the stream.",
            ))
        }
    }
}

/// A read-only view of a stream from `offset` on: a Redump image's game partition then reads as a plain XISO.
pub struct OffsetStream<R: Read + Seek> {
    inner: R,
    offset: u64,
}

impl<R: Read + Seek> OffsetStream<R> {
    pub fn new(mut inner: R, offset: u64) -> io::Result<Self> {
        inner.seek(SeekFrom::Start(offset))?;
        Ok(OffsetStream { inner, offset })
    }
}

impl<R: Read + Seek> Read for OffsetStream<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl<R: Read + Seek> Seek for OffsetStream<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let absolute = match pos {
            SeekFrom::Start(p) => self.inner.seek(SeekFrom::Start(p + self.offset))?,
            other => self.inner.seek(other)?,
        };
        Ok(absolute.saturating_sub(self.offset))
    }
}

/// Several files read as one, end to end (a split ISO).
pub struct ConcatStream {
    parts: Vec<(std::fs::File, u64)>,
    position: u64,
    length: u64,
}

impl ConcatStream {
    pub fn new(files: Vec<std::fs::File>) -> io::Result<Self> {
        let mut parts = Vec::with_capacity(files.len());
        let mut length = 0u64;
        for file in files {
            let len = file.metadata()?.len();
            length += len;
            parts.push((file, len));
        }
        Ok(ConcatStream { parts, position: 0, length })
    }

    pub fn len(&self) -> u64 {
        self.length
    }
}

impl Read for ConcatStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut start = 0u64;
        for (file, len) in &mut self.parts {
            if self.position < start + *len {
                let inside = self.position - start;
                let take = buf.len().min((*len - inside) as usize);
                file.seek(SeekFrom::Start(inside))?;
                let n = file.read(&mut buf[..take])?;
                self.position += n as u64;
                return Ok(n);
            }
            start += *len;
        }
        Ok(0)
    }
}

impl Seek for ConcatStream {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.position = resolve_seek(pos, self.position, self.length)?;
        Ok(self.position)
    }
}

/// The new position of a seek on a stream of `length` bytes currently at `position`.
pub fn resolve_seek(pos: SeekFrom, position: u64, length: u64) -> io::Result<u64> {
    let target = match pos {
        SeekFrom::Start(p) => Some(p),
        SeekFrom::Current(d) => position.checked_add_signed(d),
        SeekFrom::End(d) => length.checked_add_signed(d),
    };
    target.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start of the stream"))
}

/// Latin-1 bytes (what XDVDFS stores names in) as text.
pub fn latin1_to_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

pub fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn le64(b: &[u8], at: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(v)
}

pub fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

pub fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn be64(b: &[u8], at: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[at..at + 8]);
    u64::from_be_bytes(v)
}

/// What a long operation tells its caller (the original's `ProgressInfo` events).
#[derive(Clone, Copy, Debug)]
pub enum ProgressEvent {
    /// The number of units that will follow (sectors of a CSO).
    FileCount { count: u64 },
    /// A file (or sector) is done: its size, and for containers the sector number reached.
    FileAdded { size: u64, sector: u64 },
    /// Part of the current file (or of the whole container) is done: `size` of `count` bytes.
    FileProgress { size: u64, count: u64 },
    /// So much of the image being written is on disk.
    ImageProgress { written: u64, length: u64 },
}

pub type Progress<'a> = &'a mut dyn FnMut(ProgressEvent);
