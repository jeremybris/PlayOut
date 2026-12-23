//! CHD files through the `chd` crate (the original used the CHDSharp library): telling what a CHD holds,
//! reading its image as a stream, the full check of every hunk against the header's hashes, and writing an
//! Xbox DVD image as CHD v5 with chdman's `createdvd` settings.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use chd::header::{CodecType, Version};
use chd::map::{CompressionTypeV5, MapEntry};
use chd::metadata::Metadata;
use chd::write::{ChdWriteOptions, ChdWriter};
use chd::Chd;
use sha1::{Digest, Sha1};

use crate::error::{CancelToken, HelperError, Result};
use crate::xiso::{resolve_seek, Image};

pub type ChdFile = Chd<BufReader<File>>;

const fn tag(name: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*name)
}

const TAG_DVD: u32 = tag(b"DVD ");
const TAG_HARD_DISK: u32 = tag(b"GDDD");
const TAGS_CD: [u32; 3] = [tag(b"CHCD"), tag(b"CHTR"), tag(b"CHT2")];
const TAGS_GD_ROM: [u32; 2] = [tag(b"CHGT"), tag(b"CHGD")];
/// A CD frame in a CHD: 2352 bytes of sector and 96 of subcode.
const CD_FRAME_SIZE: u32 = 2448;

/// The text CHDSharp has for an error (the helper's messages quote it).
pub fn message(error: &chd::Error) -> &'static str {
    use chd::Error::*;
    match error {
        None => "No error",
        NoInterface => "No interface available",
        OutOfMemory => "Out of memory",
        InvalidFile => "Not a valid CHD file",
        InvalidParameter => "Invalid parameter",
        InvalidData => "Invalid or corrupt data",
        FileNotFound => "File not found",
        RequiresParent => "Child CHD requires a parent",
        FileNotWriteable => "File is not writable",
        ReadError => "Read error",
        WriteError => "Write error",
        CodecError => "Codec error",
        InvalidParent => "Invalid or incompatible parent CHD",
        HunkOutOfRange => "Hunk index out of range",
        DecompressionError => "Decompression failed",
        CompressionError => "Compression failed",
        CantCreateFile => "Cannot create file",
        CantVerify => "Cannot verify CHD",
        NotSupported => "Feature not supported",
        MetadataNotFound => "Metadata not found",
        InvalidMetadataSize => "Invalid metadata size",
        UnsupportedVersion => "Unsupported CHD version",
        VerifyIncomplete => "Verification incomplete",
        InvalidMetadata => "Invalid or corrupt metadata",
        InvalidState => "Invalid state",
        OperationPending => "Operation already pending",
        NoAsyncOperation => "No async operation in progress",
        UnsupportedFormat => "Unsupported format",
        Unknown => "Unknown error",
    }
}

/// Whether the file starts with a CHD header of a known version.
pub fn is_chd_file(path: &Path) -> bool {
    const HEADER_LENGTHS: [u32; 6] = [0, 76, 80, 120, 108, 124];
    let mut start = [0u8; 16];
    let read = File::open(path).and_then(|mut file| file.read_exact(&mut start));
    if read.is_err() || &start[..8] != b"MComprHD" {
        return false;
    }
    let length = u32::from_be_bytes([start[8], start[9], start[10], start[11]]);
    let version = u32::from_be_bytes([start[12], start[13], start[14], start[15]]);
    (1..=5).contains(&version) && HEADER_LENGTHS[version as usize] == length
}

/// Opens a CHD; the error is CHDSharp's text for it. A CHD that needs a parent is not opened.
pub fn open(path: &Path) -> std::result::Result<ChdFile, &'static str> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err("File not found"),
        Err(_) => return Err("Cannot open file"),
    };
    let chd = Chd::open(BufReader::with_capacity(1 << 16, file), None).map_err(|e| message(&e))?;
    if chd.header().has_parent() {
        return Err(message(&chd::Error::RequiresParent));
    }
    Ok(chd)
}

fn metadata(chd: &mut ChdFile) -> std::result::Result<Vec<Metadata>, &'static str> {
    Vec::<Metadata>::try_from(chd.metadata_refs()).map_err(|e| message(&e))
}

fn classify_metadata(chd: &ChdFile, entries: &[Metadata]) -> Option<&'static str> {
    let has = |tags: &[u32]| entries.iter().any(|m| tags.contains(&m.metatag));
    if has(&TAGS_GD_ROM) {
        Some("gd-rom")
    } else if has(&TAGS_CD) {
        Some("cd")
    } else if has(&[TAG_DVD]) {
        Some("dvd")
    } else if has(&[TAG_HARD_DISK]) || matches!(chd.header().version(), Version::ChdV1 | Version::ChdV2) {
        // the first two versions are hard disks by definition (their geometry is in the header)
        Some("hdd")
    } else {
        None
    }
}

/// What the CHD holds, by its metadata: `gd-rom`, `cd`, `dvd`, `hdd`, or `None` when it does not say.
pub fn classify(path: &Path) -> std::result::Result<Option<&'static str>, &'static str> {
    let mut chd = open(path)?;
    let entries = metadata(&mut chd)?;
    Ok(classify_metadata(&chd, &entries))
}

/// The size of the units the CHD's image is made of. Before version 5 the header does not say: a hard
/// disk's geometry names it, a CD has frames of 2448 bytes, anything else counts in hunks.
pub fn unit_bytes(chd: &mut ChdFile) -> u32 {
    let header_units = chd.header().unit_bytes();
    if !matches!(chd.header().version(), Version::ChdV3 | Version::ChdV4) {
        return header_units;
    }
    let entries = metadata(chd).unwrap_or_default();
    if entries.iter().any(|m| m.metatag == TAG_HARD_DISK) {
        return header_units; // read from the geometry text when the header was parsed
    }
    if entries.iter().any(|m| TAGS_CD.contains(&m.metatag) || TAGS_GD_ROM.contains(&m.metatag)) {
        return CD_FRAME_SIZE;
    }
    chd.header().hunk_size()
}

/// How many decompressed hunks a stream keeps.
const CACHED_HUNKS: usize = 32;

/// A CHD's decompressed image as a seekable stream.
pub struct ChdStream {
    chd: ChdFile,
    hunk_size: usize,
    hunk_count: u32,
    length: u64,
    position: u64,
    /// Most recently used first.
    cache: Vec<(u32, Vec<u8>)>,
    compressed: Vec<u8>,
}

impl ChdStream {
    pub fn new(chd: ChdFile) -> Self {
        let header = chd.header();
        let (hunk_size, hunk_count, length) =
            (header.hunk_size() as usize, header.hunk_count(), header.logical_bytes());
        ChdStream { chd, hunk_size, hunk_count, length, position: 0, cache: Vec::new(), compressed: Vec::new() }
    }

    pub fn len(&self) -> u64 {
        self.length
    }

    fn hunk(&mut self, index: u32) -> std::result::Result<&[u8], chd::Error> {
        if let Some(at) = self.cache.iter().position(|(n, _)| *n == index) {
            let entry = self.cache.remove(at);
            self.cache.insert(0, entry);
        } else {
            if index >= self.hunk_count {
                return Err(chd::Error::HunkOutOfRange);
            }
            let mut data = if self.cache.len() >= CACHED_HUNKS {
                self.cache.pop().map(|(_, data)| data).unwrap_or_default()
            } else {
                Vec::new()
            };
            data.resize(self.hunk_size, 0);
            self.chd.hunk(index)?.read_hunk_in(&mut self.compressed, &mut data)?;
            self.cache.insert(0, (index, data));
        }
        Ok(&self.cache[0].1)
    }

    /// Reads exactly `buf.len()` bytes at `offset` (CHDSharp's `ChdFile.Read`).
    pub fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), chd::Error> {
        if offset > self.length || buf.len() as u64 > self.length - offset {
            return Err(chd::Error::InvalidParameter);
        }
        let hunk_size = self.hunk_size as u64;
        let mut position = offset;
        let mut done = 0;
        while done < buf.len() {
            let inside = (position % hunk_size) as usize;
            let take = (buf.len() - done).min(self.hunk_size - inside);
            let hunk = self.hunk((position / hunk_size) as u32)?;
            buf[done..done + take].copy_from_slice(&hunk[inside..inside + take]);
            done += take;
            position += take as u64;
        }
        Ok(())
    }
}

impl Read for ChdStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.length || buf.is_empty() {
            return Ok(0);
        }
        let inside = (self.position % self.hunk_size as u64) as usize;
        let take = buf.len().min(self.hunk_size - inside).min((self.length - self.position) as usize);
        let index = (self.position / self.hunk_size as u64) as u32;
        let hunk = self.hunk(index).map_err(|e| io::Error::other(format!("CHD read failed: {}", message(&e))))?;
        buf[..take].copy_from_slice(&hunk[inside..inside + take]);
        self.position += take as u64;
        Ok(take)
    }
}

impl Seek for ChdStream {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.position = resolve_seek(pos, self.position, self.length)?;
        Ok(self.position)
    }
}

/// The image of a CHD that holds a DVD (what an Xbox image is stored as).
pub fn open_dvd(path: &Path) -> Result<Image> {
    let invalid = |text: &str| HelperError::user(format!("not a valid CHD: {text}"));
    let mut chd = open(path).map_err(invalid)?;
    let entries = metadata(&mut chd).map_err(invalid)?;
    let classification = classify_metadata(&chd, &entries);
    if classification != Some("dvd") {
        return Err(HelperError::user(format!(
            "the CHD holds a {} image, not an Xbox DVD",
            classification.unwrap_or("unknown")
        )));
    }
    let stream = ChdStream::new(chd);
    let length = stream.len();
    Ok(Image::new(Box::new(stream), length))
}

/// The full check (CHDSharp's deep `CheckFile`): every hunk decompressed, and the image's SHA-1 (and MD5,
/// where the header has one) compared with the header. `Ok(Err(text))` is a CHD that fails it.
pub fn check_file(
    path: &Path,
    cancel: &CancelToken,
    percent: &mut dyn FnMut(f64),
) -> Result<std::result::Result<(), &'static str>> {
    let mut chd = match open(path) {
        Ok(chd) => chd,
        Err(text) => return Ok(Err(text)),
    };
    let header = chd.header();
    let (hunk_size, hunk_count, logical) = (header.hunk_size() as usize, header.hunk_count(), header.logical_bytes());
    let expected_md5 = header.md5().filter(|md5| md5.iter().any(|&b| b != 0));
    // The hash of the image alone: `raw_sha1` where the header has both, the only SHA-1 of a version 3.
    let expected_sha1 = match header.version() {
        Version::ChdV3 => header.sha1(),
        _ => header.raw_sha1(),
    }
    .filter(|sha1| sha1.iter().any(|&b| b != 0));

    let mut sha1 = Sha1::new();
    let mut md5 = md5::Md5::new();
    let mut hunk = vec![0u8; hunk_size];
    let mut compressed = Vec::new();
    let mut left = logical;
    for index in 0..hunk_count {
        cancel.check()?;
        let read = chd.hunk(index).and_then(|mut h| h.read_hunk_in(&mut compressed, &mut hunk));
        if let Err(error) = read {
            return Ok(Err(message(&error)));
        }
        let take = (left.min(hunk_size as u64)) as usize;
        sha1.update(&hunk[..take]);
        if expected_md5.is_some() {
            md5.update(&hunk[..take]);
        }
        left -= take as u64;
        percent((index as f64 + 1.0) * 100.0 / hunk_count as f64);
    }
    if let Some(expected) = expected_md5 {
        let actual: [u8; 16] = md5.finalize().into();
        if actual != expected {
            return Ok(Err(message(&chd::Error::DecompressionError)));
        }
    }
    if let Some(expected) = expected_sha1 {
        let actual: [u8; 20] = sha1.finalize().into();
        if actual != expected {
            return Ok(Err(message(&chd::Error::DecompressionError)));
        }
    }
    if let Err(text) = metadata(&mut chd) {
        return Ok(Err(text));
    }
    Ok(Ok(()))
}

fn codec_name(codec: Option<CodecType>) -> &'static str {
    match codec {
        Some(CodecType::LzmaV5) => "lzma",
        Some(CodecType::ZLibV5) => "zlib",
        Some(CodecType::HuffV5) => "huff",
        Some(CodecType::FlacV5) => "flac",
        Some(CodecType::ZstdV5) => "zstd",
        Some(CodecType::LzmaCdV5) => "cdlz",
        Some(CodecType::ZLibCdV5) => "cdzl",
        Some(CodecType::FlacCdV5) => "cdfl",
        Some(CodecType::ZstdCdV5) => "cdzs",
        Some(CodecType::AVHuffV5) => "avhu",
        _ => "none",
    }
}

fn encode_error(error: chd::Error) -> HelperError {
    HelperError::other("ChdException", message(&error))
}

/// Writes the raw image at `source` as a CHD v5 the way `chdman createdvd` does (hunks of two 2048-byte
/// sectors; each hunk LZMA, Deflate, Huffman or FLAC, whichever is smallest, or stored), with the DVD tag.
/// Returns how many hunks ended up with each codec.
pub fn encode_dvd(
    source: &Path,
    out: &Path,
    cancel: &CancelToken,
    hunk_done: &mut dyn FnMut(u64, u64),
) -> Result<BTreeMap<String, u64>> {
    let mut input = BufReader::with_capacity(1 << 20, File::open(source)?);
    let length = input.get_ref().metadata()?.len();
    let options = ChdWriteOptions::dvd();
    let (hunk_bytes, _) = options.sizes();
    let hunk_count = length.div_ceil(hunk_bytes as u64);
    let target = File::options().read(true).write(true).create(true).truncate(true).open(out)?;
    let mut writer = ChdWriter::new(target, options.logical_bytes(length)).map_err(encode_error)?;
    writer.add_metadata(TAG_DVD, &[0u8][..], true).map_err(encode_error)?;

    let mut hunk = vec![0u8; hunk_bytes as usize];
    for index in 0..hunk_count {
        cancel.check()?;
        let mut filled = 0;
        while filled < hunk.len() {
            let n = input.read(&mut hunk[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        hunk[filled..].fill(0);
        writer.write_hunk(&hunk).map_err(encode_error)?;
        hunk_done(index, hunk_count);
    }
    let mut file = writer.finish().map_err(encode_error)?;
    file.flush()?;
    drop(file);

    // PORT-NOTE: the original counted codecs as its encoder finished each hunk; this writer does not say
    // which codec won, so the count is read back from the finished file's hunk map.
    let chd = open(out).map_err(|text| HelperError::other("ChdException", text))?;
    let codecs = chd.header().codecs();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for index in 0..chd.header().hunk_count() as usize {
        let name = match chd.map().get_entry(index) {
            Some(MapEntry::V5Compressed(entry)) => match entry.hunk_type() {
                Ok(CompressionTypeV5::CompressionType0) => codec_name(codecs[0]),
                Ok(CompressionTypeV5::CompressionType1) => codec_name(codecs[1]),
                Ok(CompressionTypeV5::CompressionType2) => codec_name(codecs[2]),
                Ok(CompressionTypeV5::CompressionType3) => codec_name(codecs[3]),
                Ok(CompressionTypeV5::CompressionSelf) => "self",
                Ok(CompressionTypeV5::CompressionParent) => "parent",
                _ => "none",
            },
            _ => "none",
        };
        *counts.entry(name.to_string()).or_insert(0) += 1;
    }
    Ok(counts)
}
