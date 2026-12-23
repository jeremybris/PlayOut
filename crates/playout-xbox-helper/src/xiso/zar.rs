//! ZArchive (.zar, what Xenia and Cemu read): the files' bytes as independent 64 KiB zstd blocks, then the
//! block offset records, the name table, the file tree and a footer with a SHA-256 of everything
//! (the ZArchiveSharp library and XISOSharp's `XisoZarchive` in the original). All integers big-endian.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::reader::Xiso;
use super::writer::{
    check_component, entry_kind, file_time_now, group_thousands, name_key, write_image, DirRef, DirTree,
};
use super::*;
use crate::error::{remember_library_error, CancelToken, HelperError, Result};

const BLOCK_SIZE: usize = 64 * 1024;
const ENTRIES_PER_OFFSET_RECORD: usize = 16;
const OFFSET_RECORD_SIZE: usize = 8 + 2 * ENTRIES_PER_OFFSET_RECORD;
const FOOTER_SIZE: usize = 144;
const FOOTER_MAGIC: u32 = 0x169F_52D6;
const FOOTER_VERSION: u32 = 0x61BF_3A01;
const NODE_SIZE: usize = 16;
const FILE_FLAG: u32 = 0x8000_0000;
const ROOT_NAME: u32 = 0x7FFF_FFFF;
const COMPRESSION_LEVEL: i32 = 6;
/// "No child" in a directory table of an image.
const UNUSED_OFFSET: u16 = 0xFFFF;

/// The order of siblings in the file tree: bytes compared with ASCII letters folded to lower case.
pub fn compare_names(a: &[u8], b: &[u8]) -> Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        let (x, y) = (x.to_ascii_lowercase(), y.to_ascii_lowercase());
        if x != y {
            return x.cmp(&y);
        }
    }
    a.len().cmp(&b.len())
}

// ---------------------------------------------------------------- names

/// What the bytes 0x80..=0x9F of a name stand for (Windows-1252 as ZArchiveSharp maps it: the five bytes
/// Windows leaves undefined stand for the control characters of the same number).
const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D,
    0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A,
    0x0153, 0x009D, 0x017E, 0x0178,
];

/// A name as the archive stores it (ZArchiveSharp's `Encode1252`): what Windows-1252 cannot hold is a '?'.
pub fn encode_name(name: &str) -> Vec<u8> {
    name.encode_utf16()
        .map(|unit| match unit {
            0..=0x7F | 0xA0..=0xFF => unit as u8,
            _ => match CP1252_HIGH.iter().position(|&high| high == unit) {
                Some(index) => 0x80 + index as u8,
                None => b'?',
            },
        })
        .collect()
}

/// A stored name as text.
pub fn decode_name(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&byte| match byte {
            0x80..=0x9F => char::from_u32(CP1252_HIGH[(byte - 0x80) as usize] as u32).unwrap_or('?'),
            _ => byte as char,
        })
        .collect()
}

// ---------------------------------------------------------------- reading

/// One entry of an archive: path from the root with a leading slash.
pub struct ZarEntry {
    pub path: String,
    pub is_directory: bool,
    pub size: u64,
}

struct Node {
    name: String,
    is_file: bool,
    offset: u64,
    size: u64,
    first_child: usize,
    child_count: usize,
}

pub struct ZarReader {
    file: File,
    nodes: Vec<Node>,
    records: Vec<u8>,
    data_offset: u64,
    data_size: u64,
    /// The block last decompressed.
    cached: Option<u64>,
    block: Vec<u8>,
}

impl ZarReader {
    /// Opens an archive. What is wrong with a file that is none is named as ZArchiveSharp's
    /// `ZArchiveOpenFailure` names it, in the message XISOSharp gave.
    pub fn open(path: &Path) -> Result<ZarReader> {
        let bad = |failure: &str| HelperError::invalid_data(format!("Invalid ZArchive '{}': {failure}.", path.display()));
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(HelperError::other("FileNotFoundException", format!("ZArchive not found: {}", path.display())));
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(HelperError::other(
                    "UnauthorizedAccessException",
                    format!("Access denied reading ZArchive: {}", path.display()),
                ));
            }
            Err(_) => return Err(bad("ReadError")),
        };
        let length = file.metadata().map_err(|_| bad("ReadError"))?.len();
        if length <= FOOTER_SIZE as u64 {
            return Err(bad("TooSmall"));
        }
        let mut footer = [0u8; FOOTER_SIZE];
        file.seek(SeekFrom::Start(length - FOOTER_SIZE as u64))
            .and_then(|_| file.read_exact(&mut footer))
            .map_err(|_| bad("ReadError"))?;
        if be32(&footer, 140) != FOOTER_MAGIC {
            return Err(bad("BadMagic"));
        }
        if be32(&footer, 136) != FOOTER_VERSION {
            return Err(bad("UnsupportedVersion"));
        }
        if be64(&footer, 128) != length {
            return Err(bad("LengthMismatch"));
        }
        let section = |index: usize| (be64(&footer, index * 16), be64(&footer, index * 16 + 8));
        for index in 0..6 {
            let (offset, size) = section(index);
            if offset > length || size > length - offset {
                return Err(bad("SectionOutOfRange"));
            }
        }
        let (data_offset, data_size) = section(0);
        let (records_offset, records_size) = section(1);
        let (names_offset, names_size) = section(2);
        let (tree_offset, tree_size) = section(3);
        if records_size > u32::MAX as u64 {
            return Err(bad("BadOffsetRecords"));
        }
        if names_size > 0x7FFF_FFFF {
            return Err(bad("BadNameTable"));
        }
        if tree_size > u32::MAX as u64 {
            return Err(bad("BadFileTree"));
        }
        // An archive without a single data block has no offset record: the original does not open it.
        if records_size % OFFSET_RECORD_SIZE as u64 != 0 || records_size == 0 || records_size > i32::MAX as u64 {
            return Err(bad("BadOffsetRecords"));
        }
        if tree_size % NODE_SIZE as u64 != 0 || tree_size == 0 {
            return Err(bad("BadFileTree"));
        }
        let mut read_section = |offset: u64, size: u64| -> Result<Vec<u8>> {
            let mut bytes = vec![0u8; size as usize];
            file.seek(SeekFrom::Start(offset))
                .and_then(|_| file.read_exact(&mut bytes))
                .map_err(|_| bad("ReadError"))?;
            Ok(bytes)
        };
        let records = read_section(records_offset, records_size)?;
        let names = read_section(names_offset, names_size)?;
        let tree = read_section(tree_offset, tree_size)?;

        // A name of 128 bytes or more has a two-byte length. The original reads the high bits of that
        // length from the first byte again (as the reference ZArchive reader does), which never gives a
        // length inside the table: such a name reads as none, and an entry without a name is an invalid
        // one wherever it is met. The same is done here so the same archives are refused.
        let name_at = |offset: u32| -> String {
            let at = offset as usize;
            if offset == ROOT_NAME || at >= names.len() {
                return String::new();
            }
            let first = names[at] as usize;
            let (start, length) = if first & 0x80 != 0 {
                if at + 1 >= names.len() {
                    return String::new();
                }
                (at + 2, (first & 0x7F) | (first << 7))
            } else {
                (at + 1, first)
            };
            match names.get(start..start + length) {
                Some(bytes) => decode_name(bytes),
                None => String::new(),
            }
        };
        let count = tree.len() / NODE_SIZE;
        let mut nodes = Vec::with_capacity(count);
        for index in 0..count {
            let at = index * NODE_SIZE;
            let (word, a, b, c) = (be32(&tree, at), be32(&tree, at + 4), be32(&tree, at + 8), be32(&tree, at + 12));
            let name = name_at(word & !FILE_FLAG);
            if word & FILE_FLAG != 0 {
                nodes.push(Node {
                    name,
                    is_file: true,
                    offset: a as u64 | ((c & 0xFFFF) as u64) << 32,
                    size: b as u64 | ((c >> 16) as u64) << 32,
                    first_child: 0,
                    child_count: 0,
                });
            } else {
                // A range that leaves the tree is cut to what the tree has; one that leads back up is
                // stopped by the depth limit of every walk.
                let first = a as usize;
                let children = if first > count { 0 } else { (b as usize).min(count - first) };
                nodes.push(Node { name, is_file: false, offset: 0, size: 0, first_child: first, child_count: children });
            }
        }
        if nodes[0].is_file || !nodes[0].name.is_empty() {
            return Err(bad("BadFileTree"));
        }
        Ok(ZarReader { file, nodes, records, data_offset, data_size, cached: None, block: vec![0u8; BLOCK_SIZE] })
    }

    fn children(&self, node: usize) -> std::ops::Range<usize> {
        let n = &self.nodes[node];
        if n.is_file {
            0..0
        } else {
            n.first_child..n.first_child + n.child_count
        }
    }

    /// Every entry, each directory followed by what is in it, siblings in stored order (XISOSharp's
    /// `ListZar`).
    pub fn list(&self) -> Result<Vec<ZarEntry>> {
        let mut out = Vec::new();
        self.walk(0, "", 0, &mut out)?;
        Ok(out)
    }

    fn walk(&self, node: usize, parent: &str, depth: usize, out: &mut Vec<ZarEntry>) -> Result<()> {
        if depth > MAX_TOC_DEPTH {
            return Err(HelperError::invalid_data(format!(
                "ZArchive directory depth exceeds {MAX_TOC_DEPTH} at '{parent}'."
            )));
        }
        for child in self.children(node) {
            let entry = &self.nodes[child];
            if entry.name.is_empty() {
                return Err(HelperError::invalid_data(format!("Invalid ZArchive directory entry in '{parent}'.")));
            }
            let path = format!("{parent}/{}", entry.name);
            out.push(ZarEntry { path: path.clone(), is_directory: !entry.is_file, size: entry.size });
            if !entry.is_file {
                self.walk(child, &path, depth + 1, out)?;
            }
        }
        Ok(())
    }

    /// The node at `path` (XISOSharp's `TryResolveZarFile`): each part is the first entry of that name,
    /// compared without regard to case; `None` when there is none or a file stands where a folder should.
    pub fn lookup(&self, path: &str) -> Result<Option<usize>> {
        let mut node = 0usize;
        for segment in path.split(['/', '\\']).filter(|s| !s.is_empty()) {
            let wanted = names::ordinal_ignore_case_key(segment);
            let mut found = None;
            for child in self.children(node) {
                let name = &self.nodes[child].name;
                if name.is_empty() {
                    return Err(HelperError::invalid_data(format!(
                        "Invalid ZArchive directory entry under '{path}'."
                    )));
                }
                if names::ordinal_ignore_case_key(name) == wanted {
                    found = Some(child);
                    break;
                }
            }
            match found {
                Some(child) => node = child,
                None => return Ok(None),
            }
        }
        Ok(Some(node))
    }

    fn load_block(&mut self, block: u64) -> Result<()> {
        if self.cached == Some(block) {
            return Ok(());
        }
        self.cached = None;
        let damaged = || HelperError::invalid_data("The ZArchive is damaged: a data block could not be read.");
        let record = (block as usize / ENTRIES_PER_OFFSET_RECORD) * OFFSET_RECORD_SIZE;
        let slot = block as usize % ENTRIES_PER_OFFSET_RECORD;
        if record + OFFSET_RECORD_SIZE > self.records.len() {
            return Err(damaged());
        }
        let mut offset = be64(&self.records, record);
        for earlier in 0..slot {
            offset += be16(&self.records, record + 8 + earlier * 2) as u64 + 1;
        }
        let size = be16(&self.records, record + 8 + slot * 2) as usize + 1;
        if offset + size as u64 > self.data_size {
            return Err(damaged());
        }
        self.file.seek(SeekFrom::Start(self.data_offset + offset))?;
        if size == BLOCK_SIZE {
            self.file.read_exact(&mut self.block)?;
        } else {
            let mut packed = vec![0u8; size];
            self.file.read_exact(&mut packed)?;
            let data = zstd::bulk::decompress(&packed, BLOCK_SIZE).map_err(|_| damaged())?;
            if data.len() != BLOCK_SIZE {
                return Err(damaged());
            }
            self.block.copy_from_slice(&data);
        }
        self.cached = Some(block);
        Ok(())
    }

    /// Reads `buf.len()` bytes of a file from `position` on.
    pub fn read_file(&mut self, node: usize, position: u64, buf: &mut [u8]) -> Result<()> {
        let (start, size) = (self.nodes[node].offset, self.nodes[node].size);
        if position + buf.len() as u64 > size {
            return Err(HelperError::io_message("Unable to read beyond the end of the archived file."));
        }
        let mut offset = start + position;
        let mut done = 0;
        while done < buf.len() {
            self.load_block(offset / BLOCK_SIZE as u64)?;
            let inside = (offset % BLOCK_SIZE as u64) as usize;
            let take = (buf.len() - done).min(BLOCK_SIZE - inside);
            buf[done..done + take].copy_from_slice(&self.block[inside..inside + take]);
            done += take;
            offset += take as u64;
        }
        Ok(())
    }

    /// Copies a whole file to `out`.
    fn copy_file(&mut self, node: usize, out: &mut dyn Write, cancel: &CancelToken, progress: Progress<'_>) -> Result<()> {
        let total = self.nodes[node].size;
        let mut buffer = vec![0u8; (total as usize).clamp(1, 1 << 20)];
        let mut done = 0u64;
        while done < total {
            cancel.check()?;
            let take = ((total - done) as usize).min(buffer.len());
            self.read_file(node, done, &mut buffer[..take])?;
            out.write_all(&buffer[..take])?;
            done += take as u64;
            if done < total {
                progress(ProgressEvent::FileProgress { size: done, count: total });
            }
        }
        Ok(())
    }

    /// SHA-256 of the file at `path`; `None` when the archive has no such entry.
    pub fn hash_file(&mut self, path: &str) -> Result<Option<[u8; 32]>> {
        if path.split(['/', '\\']).all(|segment| segment.is_empty()) {
            return Ok(None);
        }
        let Some(node) = self.lookup(path)? else { return Ok(None) };
        if !self.nodes[node].is_file {
            return Err(HelperError::invalid_data(format!("Cannot hash a directory: {path}")));
        }
        let total = self.nodes[node].size;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; (total as usize).clamp(1, 2 << 20)];
        let mut done = 0u64;
        while done < total {
            let take = ((total - done) as usize).min(buffer.len());
            if self.read_file(node, done, &mut buffer[..take]).is_err() {
                return Err(HelperError::invalid_data(format!(
                    "Truncated ZArchive file data for {path}: expected {total}, remaining {}.",
                    total - done
                )));
            }
            hasher.update(&buffer[..take]);
            done += take as u64;
        }
        Ok(Some(hasher.finalize().into()))
    }
}

/// Writes every file and folder of the archive under `out_dir`, names made safe for the host
/// (XISOSharp's `ExtractZar` with `ExtractNamePolicy.Sanitize`).
pub fn extract(reader: &mut ZarReader, out_dir: &Path, cancel: &CancelToken, progress: Progress<'_>) -> Result<()> {
    cancel.check()?;
    fs::create_dir_all(out_dir)?;
    extract_directory(reader, 0, out_dir, "", 0, cancel, progress)
}

/// One directory: its entries in stored order, a folder's content right when the folder is met. `parent`
/// is the folder's path under the output folder, as it was created.
fn extract_directory(
    reader: &mut ZarReader,
    dir: usize,
    out_dir: &Path,
    parent: &str,
    depth: usize,
    cancel: &CancelToken,
    progress: Progress<'_>,
) -> Result<()> {
    if depth > MAX_TOC_DEPTH {
        return Err(HelperError::invalid_data(format!(
            "ZArchive directory depth exceeds {MAX_TOC_DEPTH} at '{parent}'."
        )));
    }
    let mut used = names::UsedNames::new();
    for child in reader.children(dir) {
        cancel.check()?;
        let name = reader.nodes[child].name.clone();
        if name.is_empty() {
            return Err(HelperError::invalid_data(format!("Invalid ZArchive directory entry in '{parent}'.")));
        }
        let resolved = names::resolve_extraction_name(&name, &mut used);
        if resolved != name {
            let logical = if parent.is_empty() { name.clone() } else { format!("{parent}/{name}") };
            remember_library_error(&format!("warning: renamed unsafe ZArchive entry '{logical}' to '{resolved}'"));
        }
        let relative =
            if parent.is_empty() { resolved } else { format!("{parent}{}{resolved}", std::path::MAIN_SEPARATOR) };
        let target: PathBuf = out_dir.join(&relative);
        if reader.nodes[child].is_file {
            let mut file = File::create(&target)?;
            reader.copy_file(child, &mut file, cancel, progress)?;
            file.flush()?;
            progress(ProgressEvent::FileAdded { size: reader.nodes[child].size, sector: 0 });
        } else {
            fs::create_dir_all(&target)?;
            extract_directory(reader, child, out_dir, &relative, depth + 1, cancel, progress)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- writing

struct WriteNode {
    name: Vec<u8>,
    name_offset: u32,
    is_file: bool,
    offset: u64,
    size: u64,
    children: Vec<usize>,
}

/// Writes an archive: directories and files are declared (which fixes the order of the name table), then
/// each file's bytes are appended.
pub struct ZarWriter {
    out: BufWriter<File>,
    hasher: Sha256,
    written: u64,
    /// Bytes waiting for a full block.
    pending: Vec<u8>,
    /// Uncompressed bytes taken so far.
    input: u64,
    records: Vec<(u64, [u16; ENTRIES_PER_OFFSET_RECORD])>,
    blocks: usize,
    nodes: Vec<WriteNode>,
    names: Vec<u8>,
    name_lookup: HashMap<Vec<u8>, u32>,
    current: Option<usize>,
}

impl ZarWriter {
    pub fn create(path: &Path) -> Result<ZarWriter> {
        Ok(ZarWriter {
            out: BufWriter::with_capacity(1 << 20, File::create(path)?),
            hasher: Sha256::new(),
            written: 0,
            pending: Vec::with_capacity(BLOCK_SIZE),
            input: 0,
            records: Vec::new(),
            blocks: 0,
            nodes: vec![WriteNode {
                name: Vec::new(),
                name_offset: ROOT_NAME,
                is_file: false,
                offset: 0,
                size: 0,
                children: Vec::new(),
            }],
            names: Vec::new(),
            name_lookup: HashMap::new(),
            current: None,
        })
    }

    fn output(&mut self, data: &[u8]) -> Result<()> {
        self.out.write_all(data)?;
        self.hasher.update(data);
        self.written += data.len() as u64;
        Ok(())
    }

    fn name_entry(&mut self, name: &[u8]) -> Result<u32> {
        if let Some(&offset) = self.name_lookup.get(name) {
            return Ok(offset);
        }
        if name.len() > 0x7FFF {
            return Err(HelperError::invalid_data("A name is too long for a ZArchive."));
        }
        let offset = self.names.len() as u32;
        if name.len() >= 0x80 {
            self.names.push((name.len() & 0x7F) as u8 | 0x80);
            self.names.push((name.len() >> 7) as u8);
        } else {
            self.names.push(name.len() as u8);
        }
        self.names.extend_from_slice(name);
        if self.names.len() as u64 >= ROOT_NAME as u64 {
            return Err(HelperError::invalid_data("The name table of the ZArchive is full."));
        }
        self.name_lookup.insert(name.to_vec(), offset);
        Ok(offset)
    }

    /// Puts a name into the name table ahead of the entries (the order of the table is the order names
    /// are first met in).
    pub fn seed_name(&mut self, name: &str) -> Result<()> {
        self.name_entry(&encode_node_name(name)).map(|_| ())
    }

    fn find_subnode(&self, parent: usize, name: &[u8]) -> Option<usize> {
        self.nodes[parent].children.iter().copied().find(|&c| compare_names(&self.nodes[c].name, name) == Ordering::Equal)
    }

    /// The directory a path leads to; `None` when a part of it is missing or is a file.
    fn node_by_path(&self, path: &str) -> Option<usize> {
        let mut node = 0usize;
        for part in path.split(['/', '\\']).filter(|part| !part.is_empty()) {
            let found = self.find_subnode(node, &encode_node_name(part))?;
            if self.nodes[found].is_file {
                return None;
            }
            node = found;
        }
        Some(node)
    }

    fn add(&mut self, parent: usize, name: &[u8], is_file: bool) -> Result<usize> {
        let name_offset = self.name_entry(name)?;
        self.nodes.push(WriteNode { name: name.to_vec(), name_offset, is_file, offset: 0, size: 0, children: Vec::new() });
        let node = self.nodes.len() - 1;
        self.nodes[parent].children.push(node);
        Ok(node)
    }

    /// Declares the directory at `path` (ZArchiveSharp's `MakeDir`, not recursive): `false` when its
    /// parent is missing or the parent already has an entry of that name.
    pub fn make_dir(&mut self, path: &str) -> Result<bool> {
        let (parent, name) = split_filename(path.trim_end_matches(['/', '\\']));
        let Some(parent) = self.node_by_path(parent) else { return Ok(false) };
        let name = encode_node_name(name);
        if self.find_subnode(parent, &name).is_some() {
            return Ok(false);
        }
        self.add(parent, &name, false)?;
        Ok(true)
    }

    /// Declares the file at `path` (ZArchiveSharp's `StartNewFile`); the bytes appended from here on are
    /// the file's. `false` when its folder is missing or already has an entry of that name.
    pub fn start_file(&mut self, path: &str) -> Result<bool> {
        self.current = None;
        let (parent, name) = split_filename(path);
        let Some(parent) = self.node_by_path(parent) else { return Ok(false) };
        let name = encode_node_name(name);
        if self.find_subnode(parent, &name).is_some() {
            return Ok(false);
        }
        let node = self.add(parent, &name, true)?;
        self.nodes[node].offset = self.input;
        self.current = Some(node);
        Ok(true)
    }

    fn store_block(&mut self, block: &[u8]) -> Result<()> {
        let offset = self.written;
        let packed = zstd::bulk::compress(block, COMPRESSION_LEVEL)?;
        let stored = if packed.len() >= BLOCK_SIZE {
            self.output(block)?;
            BLOCK_SIZE
        } else {
            self.output(&packed)?;
            packed.len()
        };
        if self.blocks % ENTRIES_PER_OFFSET_RECORD == 0 {
            self.records.push((offset, [0u16; ENTRIES_PER_OFFSET_RECORD]));
        }
        if let Some(record) = self.records.last_mut() {
            record.1[self.blocks % ENTRIES_PER_OFFSET_RECORD] = (stored - 1) as u16;
        }
        self.blocks += 1;
        Ok(())
    }

    pub fn append(&mut self, mut data: &[u8]) -> Result<()> {
        if let Some(node) = self.current {
            self.nodes[node].size += data.len() as u64;
        }
        self.input += data.len() as u64;
        while !data.is_empty() {
            let take = data.len().min(BLOCK_SIZE - self.pending.len());
            self.pending.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.pending.len() == BLOCK_SIZE {
                let block = std::mem::take(&mut self.pending);
                self.store_block(&block)?;
                self.pending = block;
                self.pending.clear();
            }
        }
        Ok(())
    }

    /// Writes the tables and the footer.
    pub fn finalize(mut self) -> Result<()> {
        self.current = None;
        if !self.pending.is_empty() {
            let padding = vec![0u8; BLOCK_SIZE - self.pending.len()];
            self.append(&padding)?;
        }
        let mut sections = [(0u64, 0u64); 6];
        sections[0] = (0, self.written);
        while self.written % 8 != 0 {
            self.output(&[0])?;
        }

        let start = self.written;
        let mut records = Vec::with_capacity(self.records.len() * OFFSET_RECORD_SIZE);
        for (base, sizes) in &self.records {
            records.extend_from_slice(&base.to_be_bytes());
            for size in sizes {
                records.extend_from_slice(&size.to_be_bytes());
            }
        }
        self.output(&records)?;
        sections[1] = (start, self.written - start);

        let start = self.written;
        let names = std::mem::take(&mut self.names);
        self.output(&names)?;
        sections[2] = (start, self.written - start);

        // The tree breadth-first: a directory's children are stored next to each other, sorted.
        let start = self.written;
        let mut order: Vec<usize> = vec![0];
        let mut first_child: HashMap<usize, u32> = HashMap::new();
        let mut next = 0usize;
        while next < order.len() {
            let node = order[next];
            next += 1;
            if !self.nodes[node].is_file {
                let mut children = self.nodes[node].children.clone();
                children.sort_by(|&a, &b| compare_names(&self.nodes[a].name, &self.nodes[b].name));
                first_child.insert(node, order.len() as u32);
                order.extend(children);
            }
        }
        let mut tree = Vec::with_capacity(order.len() * NODE_SIZE);
        for &index in &order {
            let node = &self.nodes[index];
            if node.is_file {
                tree.extend_from_slice(&(node.name_offset | FILE_FLAG).to_be_bytes());
                tree.extend_from_slice(&(node.offset as u32).to_be_bytes());
                tree.extend_from_slice(&(node.size as u32).to_be_bytes());
                let high = (((node.size >> 32) as u32 & 0xFFFF) << 16) | ((node.offset >> 32) as u32 & 0xFFFF);
                tree.extend_from_slice(&high.to_be_bytes());
            } else {
                tree.extend_from_slice(&node.name_offset.to_be_bytes());
                tree.extend_from_slice(&first_child.get(&index).copied().unwrap_or(0).to_be_bytes());
                tree.extend_from_slice(&(node.children.len() as u32).to_be_bytes());
                tree.extend_from_slice(&0u32.to_be_bytes());
            }
        }
        self.output(&tree)?;
        sections[3] = (start, self.written - start);
        sections[4] = (self.written, 0); // no meta directory
        sections[5] = (self.written, 0); // no meta data

        let mut footer = [0u8; FOOTER_SIZE];
        for (index, (offset, size)) in sections.iter().enumerate() {
            footer[index * 16..index * 16 + 8].copy_from_slice(&offset.to_be_bytes());
            footer[index * 16 + 8..index * 16 + 16].copy_from_slice(&size.to_be_bytes());
        }
        footer[128..136].copy_from_slice(&(self.written + FOOTER_SIZE as u64).to_be_bytes());
        footer[136..140].copy_from_slice(&FOOTER_VERSION.to_be_bytes());
        footer[140..144].copy_from_slice(&FOOTER_MAGIC.to_be_bytes());
        // The hash covers the whole file with the hash field itself zero.
        let mut hasher = self.hasher.clone();
        hasher.update(footer);
        let hash: [u8; 32] = hasher.finalize().into();
        footer[96..128].copy_from_slice(&hash);
        self.out.write_all(&footer)?;
        self.out.flush()?;
        Ok(())
    }
}

/// A name as the writer stores it: at most 32767 characters, in Windows-1252.
fn encode_node_name(name: &str) -> Vec<u8> {
    let mut bytes = encode_name(name);
    bytes.truncate(0x7FFF);
    bytes
}

/// A path's last part and what leads to it (ZArchiveSharp's `SplitFilenameFromPath`): (folder, name).
fn split_filename(path: &str) -> (&str, &str) {
    match path.rfind(['/', '\\']) {
        Some(at) => (&path[..at + 1], &path[at + 1..]),
        None => ("", path),
    }
}

/// What the packer does with every entry in turn (ZArchiveSharp's `PackEntries`).
enum PackFailure {
    /// "Failed to create directory {path}" (an InvalidOperationException in the original).
    Directory(String),
    /// "Failed to create archive file {path}" (a ZarEntryCreateException, which is one too).
    File(String),
}

impl PackFailure {
    fn into_error(self) -> HelperError {
        match self {
            PackFailure::Directory(path) => {
                HelperError::other("InvalidOperationException", format!("Failed to create directory {path}"))
            }
            PackFailure::File(path) => {
                HelperError::other("ZarEntryCreateException", format!("Failed to create archive file {path}"))
            }
        }
    }
}

/// A folder into an archive (ZArchiveSharp's `ZarPipeline.Pack`): folders and files in ordinal order of
/// their paths, empty folders kept. `ratio` is told how far the work is, 0 to 1.
pub fn pack_folder(input: &Path, out: &Path, cancel: &CancelToken, ratio: &mut dyn FnMut(f64)) -> Result<()> {
    // (sort key: the path with the host's separator between its parts, path in the archive, host path)
    let mut found: Vec<(Vec<u16>, String, PathBuf)> = Vec::new();
    let mut pending: Vec<(PathBuf, Vec<String>)> = vec![(input.to_path_buf(), Vec::new())];
    while let Some((folder, parts)) = pending.pop() {
        for entry in fs::read_dir(&folder)? {
            cancel.check()?;
            let entry = entry?;
            let path = entry.path();
            let mut child = parts.clone();
            child.push(entry.file_name().to_string_lossy().into_owned());
            let key: Vec<u16> = child.join(std::path::MAIN_SEPARATOR_STR).encode_utf16().collect();
            found.push((key, child.join("/"), path.clone()));
            // A link or junction to a folder is listed, as an empty folder, and not followed.
            let (is_directory, is_link) = entry_kind(&fs::symlink_metadata(&path)?, &path);
            if is_directory && !is_link {
                pending.push((path, child));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));

    // (path in the archive, the file's host path and size; `None` for a folder)
    let mut entries: Vec<(String, Option<(PathBuf, u64)>)> = Vec::with_capacity(found.len());
    for (_, relative, path) in found {
        cancel.check()?;
        let link = fs::symlink_metadata(&path)?;
        if entry_kind(&link, &path).0 {
            entries.push((relative, None));
        } else if let Ok(meta) = fs::metadata(&path) {
            // a link to a file is packed as the file it leads to; one that leads nowhere is left out
            entries.push((relative, Some((path, meta.len()))));
        }
    }

    let total: u64 = entries.iter().filter_map(|(_, file)| file.as_ref().map(|(_, size)| *size)).sum();
    let result = (|| -> Result<()> {
        let mut writer = ZarWriter::create(out)?;
        let mut done = 0u64;
        let mut buffer = vec![0u8; BLOCK_SIZE];
        for (relative, file) in &entries {
            cancel.check()?;
            let Some((path, _)) = file else {
                if !writer.make_dir(relative)? {
                    return Err(PackFailure::Directory(relative.clone()).into_error());
                }
                continue;
            };
            if !writer.start_file(relative)? {
                return Err(PackFailure::File(relative.clone()).into_error());
            }
            let mut source = File::open(path)?;
            loop {
                cancel.check()?;
                let n = source.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                writer.append(&buffer[..n])?;
                done += n as u64;
                if total > 0 {
                    ratio((done as f64 / total as f64).min(1.0));
                }
            }
        }
        writer.finalize()
    })();
    if result.is_err() {
        let _ = fs::remove_file(out);
    }
    result?;
    ratio(1.0);
    Ok(())
}

// ---------------------------------------------------------------- image -> archive

/// One entry of the image as the archive will hold it.
struct PathNode {
    /// Index into the names in the order they were first met.
    name: usize,
    is_file: bool,
    /// Where the file's bytes are, from the start of the partition.
    offset: u64,
    size: u64,
    children: Vec<PathNode>,
}

/// One entry of a directory table, as far as the archive needs it.
struct ParseEntry {
    right: u16,
    offset: u64,
    size: u32,
    is_directory: bool,
    name: Vec<u8>,
}

/// Why an image cannot become an archive: the original's packer returned "no" for all of these (a damaged
/// table, an image that ends early, two entries of one name) and the command reported that one thing.
struct CannotPack;

type Parsed<T> = std::result::Result<T, ParseStop>;

enum ParseStop {
    CannotPack,
    Error(HelperError),
}

impl From<CannotPack> for ParseStop {
    fn from(_: CannotPack) -> Self {
        ParseStop::CannotPack
    }
}

impl From<std::io::Error> for ParseStop {
    fn from(error: std::io::Error) -> Self {
        ParseStop::Error(error.into())
    }
}

impl From<HelperError> for ParseStop {
    fn from(error: HelperError) -> Self {
        ParseStop::Error(error)
    }
}

/// The image's tables as XISOSharp's archive packer reads them (`ParseNode`): a walk of its own that takes
/// a child offset outside the table as the end of that branch and does not look at the names.
struct TableParser<'a> {
    image: &'a mut Image,
    /// Where the partition starts in the image.
    lseek: u64,
    /// Names (Latin-1 bytes) in the order they were first met: the order of the archive's name table.
    names: Vec<Vec<u8>>,
    lookup: HashMap<Vec<u8>, usize>,
    cancel: &'a CancelToken,
}

impl TableParser<'_> {
    /// Reads all of `buf` at `position`; the image ending first is the end of the attempt.
    fn read(&mut self, position: u64, buf: &mut [u8]) -> Parsed<()> {
        if self.image.read_at(position, buf)? == buf.len() {
            Ok(())
        } else {
            Err(ParseStop::CannotPack)
        }
    }

    fn table(&mut self, dir_offset: u64, dir_size: u32, parent: &mut PathNode, depth: usize, is_root: bool) -> Parsed<()> {
        self.cancel.check()?;
        if dir_size == 0 {
            // a root table of no size somewhere on the disc is damage; anywhere else it is an empty folder
            return if is_root && dir_offset != 0 { Err(ParseStop::CannotPack) } else { Ok(()) };
        }
        if depth > MAX_TOC_DEPTH {
            return Err(ParseStop::CannotPack);
        }
        let mut visited: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut stack: Vec<ParseEntry> = Vec::new();
        let mut next: Option<u64> = Some(0);
        loop {
            // An offset outside the table ends the branch like "no child" does.
            while let Some(offset) = next.take().filter(|&offset| offset < dir_size as u64) {
                if !visited.insert(offset) || visited.len() > MAX_TOC_ENTRIES_PER_TABLE {
                    return Err(ParseStop::CannotPack);
                }
                let position = self.lseek + dir_offset + offset;
                let mut word = [0u8; 2];
                self.read(position, &mut word)?;
                let left = u16::from_le_bytes(word);
                if offset == 0 && self.is_empty_table(position + 2, left)? {
                    return Ok(());
                }
                let mut fixed = [0u8; 12];
                self.read(position + 2, &mut fixed)?;
                let mut name = vec![0u8; fixed[11] as usize];
                self.read(position + 14, &mut name)?;
                let entry = ParseEntry {
                    right: le16(&fixed, 0),
                    offset: le32(&fixed, 2) as u64 * SECTOR_SIZE,
                    size: le32(&fixed, 6),
                    is_directory: fixed[10] & ATTRIBUTE_DIRECTORY != 0,
                    name,
                };
                if left != 0 && left != UNUSED_OFFSET {
                    stack.push(entry);
                    if stack.len() > MAX_TOC_STACK_FRAMES {
                        return Err(ParseStop::CannotPack);
                    }
                    next = Some(left as u64 * 4);
                } else {
                    let right = entry.right;
                    self.add(parent, entry, depth)?;
                    if right != 0 && right != UNUSED_OFFSET {
                        next = Some(right as u64 * 4);
                    }
                }
            }
            // back up to the entries whose left side is done
            loop {
                let Some(entry) = stack.pop() else { return Ok(()) };
                let right = entry.right;
                self.add(parent, entry, depth)?;
                if right != 0 && right != UNUSED_OFFSET {
                    next = Some(right as u64 * 4);
                    break;
                }
            }
        }
    }

    /// A table that starts with "no entry": the padding byte pair, or a first entry that is all zeros.
    fn is_empty_table(&mut self, after_left: u64, left: u16) -> Parsed<bool> {
        if left == UNUSED_OFFSET {
            return Ok(true);
        }
        if left != 0 {
            return Ok(false);
        }
        let mut rest = [0u8; 12];
        let read = self.image.read_at(after_left, &mut rest)?;
        Ok(read == rest.len() && rest.iter().all(|&byte| byte == 0))
    }

    fn add(&mut self, parent: &mut PathNode, entry: ParseEntry, depth: usize) -> Parsed<()> {
        let name = match self.lookup.get(&entry.name) {
            Some(&index) => index,
            None => {
                self.names.push(entry.name.clone());
                self.lookup.insert(entry.name.clone(), self.names.len() - 1);
                self.names.len() - 1
            }
        };
        let mut node = PathNode { name, is_file: !entry.is_directory, offset: 0, size: 0, children: Vec::new() };
        if entry.is_directory {
            self.table(entry.offset, entry.size, &mut node, depth + 1, false)?;
            self.sort(&mut node);
        } else {
            node.offset = entry.offset;
            node.size = entry.size as u64;
        }
        parent.children.push(node);
        Ok(())
    }

    fn sort(&self, node: &mut PathNode) {
        node.children.sort_by(|a, b| compare_names(&self.names[a.name], &self.names[b.name]));
    }
}

/// The entries in the order they are packed: each folder, then what is in it.
fn walk_pack_order<'a>(names: &[Vec<u8>], dir: &'a PathNode, path: &str, entries: &mut Vec<(String, Option<&'a PathNode>)>) {
    for child in &dir.children {
        let name = latin1_to_string(&names[child.name]);
        let child_path = if path.is_empty() { name } else { format!("{path}/{name}") };
        if child.is_file {
            entries.push((child_path, Some(child)));
        } else {
            entries.push((child_path.clone(), None));
            walk_pack_order(names, child, &child_path, entries);
        }
    }
}

/// An image's files into an archive (XISOSharp's `CreateZar`): the names in the order the image's own
/// directory tables give them, the data in the archive's order. `Ok(false)`, and no output, when the image
/// cannot be packed (see [`CannotPack`]).
pub fn create_from_image(xiso: &mut Xiso, out: &Path, cancel: &CancelToken, ratio: &mut dyn FnMut(f64)) -> Result<bool> {
    cancel.check()?;
    let lseek = xiso.volume.disc_lseek;
    let (root_sector, root_size) = (xiso.volume.root_sector, xiso.volume.root_size);
    let result = pack_image(&mut xiso.image, lseek, root_sector, root_size, out, cancel, ratio);
    match result {
        Ok(()) => {
            ratio(1.0);
            Ok(true)
        }
        Err(stop) => {
            let _ = fs::remove_file(out);
            match stop {
                ParseStop::CannotPack => Ok(false),
                ParseStop::Error(error) => Err(error),
            }
        }
    }
}

fn pack_image(
    image: &mut Image,
    lseek: u64,
    root_sector: u32,
    root_size: u32,
    out: &Path,
    cancel: &CancelToken,
    ratio: &mut dyn FnMut(f64),
) -> Parsed<()> {
    let mut root = PathNode { name: 0, is_file: false, offset: 0, size: 0, children: Vec::new() };
    let mut parser = TableParser { image, lseek, names: Vec::new(), lookup: HashMap::new(), cancel };
    parser.table(root_sector as u64 * SECTOR_SIZE, root_size, &mut root, 0, true)?;
    parser.sort(&mut root);
    let names = std::mem::take(&mut parser.names);
    let image = parser.image;

    let mut entries: Vec<(String, Option<&PathNode>)> = Vec::new();
    walk_pack_order(&names, &root, "", &mut entries);
    let total: u64 = entries.iter().filter_map(|(_, file)| file.map(|node| node.size)).sum();

    let mut writer = ZarWriter::create(out)?;
    for name in &names {
        writer.seed_name(&latin1_to_string(name))?;
    }
    let mut done = 0u64;
    let mut buffer = vec![0u8; BLOCK_SIZE];
    for (path, file) in &entries {
        cancel.check()?;
        let Some(node) = file else {
            if !writer.make_dir(path)? {
                return Err(CannotPack.into());
            }
            continue;
        };
        if !writer.start_file(path)? {
            return Err(CannotPack.into());
        }
        let mut position = lseek + node.offset;
        let mut left = node.size;
        while left > 0 {
            cancel.check()?;
            let take = (left as usize).min(buffer.len());
            let read = image.read_at(position, &mut buffer[..take])?;
            if read == 0 {
                return Err(CannotPack.into()); // the image ends inside the file
            }
            writer.append(&buffer[..read])?;
            position += read as u64;
            left -= read as u64;
            done += read as u64;
            if total > 0 {
                ratio((done as f64 / total as f64).min(1.0));
            }
        }
    }
    writer.finalize()?;
    Ok(())
}

/// The checks the original's extraction made on every entry before anything was packed: entries in stored
/// order, a folder's content right when the folder is met.
fn check_entries(reader: &ZarReader, dir: usize, parent: &str, depth: usize, cancel: &CancelToken) -> Result<()> {
    if depth > MAX_TOC_DEPTH {
        return Err(HelperError::invalid_data(format!(
            "ZArchive directory depth exceeds {MAX_TOC_DEPTH} at '{parent}'."
        )));
    }
    for child in reader.children(dir) {
        cancel.check()?;
        let name = &reader.nodes[child].name;
        if name.is_empty() {
            return Err(HelperError::invalid_data(format!("Invalid ZArchive directory entry in '{parent}'.")));
        }
        if names::is_invalid_entry_name(name) {
            remember_library_error(&format!("filename '{name}' contains invalid character(s), aborting."));
            return Err(HelperError::invalid_data(format!("Filename '{name}' contains invalid character(s).")));
        }
        if !reader.nodes[child].is_file {
            let path = if parent.is_empty() { name.clone() } else { format!("{parent}{}{name}", std::path::MAIN_SEPARATOR) };
            check_entries(reader, child, &path, depth + 1, cancel)?;
        }
    }
    Ok(())
}

/// The names as the packer checked them: each folder in the order an image sorts it, a folder's content
/// right after the folder.
fn check_names(reader: &ZarReader, dir: usize, parent_path: &str) -> Result<()> {
    let mut children: Vec<usize> = reader.children(dir).collect();
    children.sort_by_key(|&child| name_key(&reader.nodes[child].name));
    for child in children {
        let node = &reader.nodes[child];
        let path = if parent_path.is_empty() { node.name.clone() } else { format!("{parent_path}/{}", node.name) };
        check_component(&node.name, &path)?;
        if !node.is_file {
            check_names(reader, child, &path)?;
        }
    }
    Ok(())
}

/// An archive back into an XISO (XISOSharp's `ConvertZarToIso`): the same layout a packed folder gets.
// PORT-NOTE: the original extracted the archive into a temporary folder and packed that folder; here the
// files go from the archive straight into the image. The image is the same (entries enter each directory
// in ordinal order of their names, as a folder's listing gave them) and nothing is written to the
// temporary folder of the system. The original's checks on the names are made in the same order with the
// same messages; a name that passes them but that the host's file system would not take (a '<' or a
// control character on Windows) made the original fail on the temporary file - here it is converted.
pub fn convert_to_iso(reader: &mut ZarReader, out: &Path, cancel: &CancelToken, progress: Progress<'_>) -> Result<()> {
    cancel.check()?;
    check_entries(reader, 0, "", 0, cancel)?;
    check_names(reader, 0, "")?;
    cancel.check()?;

    let mut tree = DirTree::new();
    // (archive directory, its directory in the tree, path)
    let mut pending: Vec<(usize, DirRef, String)> = vec![(0, None, "/".to_string())];
    while let Some((dir, target, path)) = pending.pop() {
        cancel.check()?;
        let mut children: Vec<usize> = reader.children(dir).collect();
        children.sort_by(|&a, &b| {
            reader.nodes[a].name.encode_utf16().cmp(reader.nodes[b].name.encode_utf16())
        });
        for child in children {
            let node = &reader.nodes[child];
            let name = &node.name;
            let child_path = if path == "/" { format!("/{name}") } else { format!("{path}/{name}") };
            if name.chars().count() > 255 || name == "." || name == ".." {
                return Err(HelperError::invalid_data(format!(
                    "ZArchive entry '{child_path}' is not a valid XISO filename."
                )));
            }
            let encoded: Vec<u8> = name.chars().map(|c| c as u32 as u8).collect();
            let duplicate = || {
                HelperError::invalid_data(format!(
                    "Cannot pack '{}': a case-insensitive duplicate of '{name}' is already in the image.",
                    child_path.trim_start_matches('/')
                ))
            };
            if node.is_file {
                if node.size > u32::MAX as u64 {
                    return Err(HelperError::other(
                        "XisoFileTooLargeException",
                        format!(
                            "File '{name}' is too large for XISO ({} bytes exceeds the 4 GB limit).",
                            group_thousands(node.size)
                        ),
                    ));
                }
                tree.add(target, encoded, false, node.size as u32, child).ok_or_else(duplicate)?;
            } else {
                let added = tree.add(target, encoded, true, 0, 0).ok_or_else(duplicate)?;
                pending.push((child, Some(added), child_path));
            }
        }
    }

    // The container's progress: bytes of the image written.
    let mut report = |event: ProgressEvent| {
        if let ProgressEvent::ImageProgress { written, length } = event {
            progress(ProgressEvent::FileProgress { size: written, count: length });
        }
    };
    write_image(&mut tree, out, file_time_now(), cancel, &mut report, &mut |node: usize,
                                                                          target: &mut dyn Write,
                                                                          progress: Progress<'_>| {
        reader.copy_file(node, target, cancel, progress)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_stored_in_windows_1252() {
        assert_eq!(encode_name("a\u{20ac}\u{e9}.txt"), b"a\x80\xe9.txt");
        // what the code page cannot hold is a question mark, as in the original
        assert_eq!(encode_name("\u{65e5}.txt"), b"?.txt");
        assert_eq!(encode_name("\u{80}"), b"?");
        assert_eq!(encode_name("\u{81}"), b"\x81");
        assert_eq!(decode_name(b"a\x80\xe9\x81"), "a\u{20ac}\u{e9}\u{81}");
    }

    #[test]
    fn entries_are_declared_by_path_as_the_original_declared_them() {
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("a.zar");
        let mut writer = ZarWriter::create(&out).unwrap();
        assert!(writer.make_dir("media").unwrap());
        assert!(!writer.make_dir("MEDIA").unwrap(), "one name per folder, whatever its case");
        assert!(!writer.make_dir("nowhere/sub").unwrap(), "the parent has to be there");
        assert!(writer.start_file("media/a.txt").unwrap());
        writer.append(b"hello").unwrap();
        assert!(!writer.start_file("media/A.TXT").unwrap());
        assert!(!writer.start_file("media/a.txt/b").unwrap(), "a file is no folder");
        assert!(writer.start_file("\u{65e5}.txt").unwrap());
        writer.append(b"sun").unwrap();
        assert!(!writer.start_file("\u{6708}.txt").unwrap(), "both names are stored as ?.txt");
        writer.finalize().unwrap();

        let mut reader = ZarReader::open(&out).unwrap();
        let listed: Vec<(String, bool, u64)> =
            reader.list().unwrap().into_iter().map(|e| (e.path, e.is_directory, e.size)).collect();
        assert_eq!(
            listed,
            [("/?.txt".to_string(), false, 3), ("/media".to_string(), true, 0), ("/media/a.txt".to_string(), false, 5)]
        );
        assert!(reader.hash_file("/MEDIA/A.TXT").unwrap().is_some());
        assert!(reader.hash_file("/media/missing.txt").unwrap().is_none());
        assert!(reader.hash_file("/").unwrap().is_none());
        // (a message of this kind ends with what the library logged, which other tests add to)
        assert!(reader
            .hash_file("/media")
            .unwrap_err()
            .describe()
            .starts_with("InvalidDataException: Cannot hash a directory: /media"));
    }

    #[test]
    fn a_name_of_128_bytes_or_more_reads_as_no_name() {
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("long.zar");
        let mut writer = ZarWriter::create(&out).unwrap();
        assert!(writer.start_file(&"n".repeat(130)).unwrap());
        writer.append(b"x").unwrap();
        writer.finalize().unwrap();
        // the original cannot read such a name back either: it refuses the entry where it meets it
        let reader = ZarReader::open(&out).unwrap();
        let refusal = reader.list().err().map(|error| error.describe()).unwrap_or_default();
        assert!(refusal.starts_with("InvalidDataException: Invalid ZArchive directory entry in ''."), "{refusal}");
    }

    #[test]
    fn what_is_no_archive_is_named_as_the_original_named_it() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bad.zar");
        let failure = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            let text = ZarReader::open(&path).err().map(|error| error.describe()).unwrap_or_default();
            let named = text.split("bad.zar': ").nth(1).unwrap_or_default();
            named.split('.').next().unwrap_or_default().to_string() + "."
        };
        assert_eq!(failure(&[0u8; 100]), "TooSmall.");
        assert_eq!(failure(&[0u8; 200]), "BadMagic.");
        let mut footer = vec![0u8; 200];
        footer[196..200].copy_from_slice(&FOOTER_MAGIC.to_be_bytes());
        assert_eq!(failure(&footer), "UnsupportedVersion.");
        footer[192..196].copy_from_slice(&FOOTER_VERSION.to_be_bytes());
        assert_eq!(failure(&footer), "LengthMismatch.");
        footer[184..192].copy_from_slice(&200u64.to_be_bytes());
        // sound so far, but without a single offset record
        assert_eq!(failure(&footer), "BadOffsetRecords.");
    }

    #[test]
    fn a_path_splits_into_folder_and_name() {
        assert_eq!(split_filename("a/b/c.txt"), ("a/b/", "c.txt"));
        assert_eq!(split_filename("c.txt"), ("", "c.txt"));
        assert_eq!(split_filename("a/"), ("a/", ""));
        assert_eq!(split_filename(""), ("", ""));
    }

    #[test]
    fn siblings_sort_with_ascii_case_folded_to_lower() {
        assert_eq!(compare_names(b"_under.bin", b"a.txt"), Ordering::Less);
        assert_eq!(compare_names(b"media", b"media-x.bin"), Ordering::Less);
        assert_eq!(compare_names(b"media.txt", b"Media2.bin"), Ordering::Less);
        assert_eq!(compare_names(b"B.txt", b"b.TXT"), Ordering::Equal);
    }
}
