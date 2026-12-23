//! Reading XDVDFS: finding the volume, walking directory tables, hashing and extracting files, and the
//! integrity audit run on every image the helper writes (XISOSharp's `XisoReader`).

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::*;
use crate::error::{remember_library_error, CancelToken, HelperError, Result};

/// Where the game partition can start in a full disc dump, in the order they are tried.
const PROBES: [(u64, &str); 5] = [
    (0, "RAW"),
    (0x0FD9_0000, "GLOBAL (XGD2)"),
    (0x0208_0000, "XGD3"),
    (0x89D8_0000, "XGD2 Hybrid"),
    (0x1830_0000, "XGD1"),
];

/// The XDVDFS volume of an image.
#[derive(Clone, Debug)]
pub struct VolumeInfo {
    pub is_valid: bool,
    /// Offset of the game partition in the image (0 for a plain XISO).
    pub disc_lseek: u64,
    /// Offset of the volume descriptor in the image.
    pub header_offset: u64,
    pub root_sector: u32,
    pub root_size: u32,
    pub file_time: u64,
    pub disc_format: &'static str,
}

impl VolumeInfo {
    fn invalid() -> Self {
        VolumeInfo {
            is_valid: false,
            disc_lseek: 0,
            header_offset: 0,
            root_sector: 0,
            root_size: 0,
            file_time: 0,
            disc_format: "Unknown",
        }
    }
}

fn format_of(lseek: u64) -> &'static str {
    PROBES.iter().find(|(offset, _)| *offset == lseek).map(|(_, name)| *name).unwrap_or("Unknown")
}

fn magic_at(image: &mut Image, offset: u64) -> std::io::Result<bool> {
    if offset.checked_add(HEADER_MAGIC.len() as u64).map_or(true, |end| end > image.len()) {
        return Ok(false);
    }
    let mut magic = [0u8; 20];
    Ok(image.read_at(offset, &mut magic)? == 20 && &magic == HEADER_MAGIC)
}

/// Finds the volume descriptor: at the given partition offset (in sectors) only, or else at every known one.
pub fn get_volume_info(image: &mut Image, skip_sectors: Option<u32>) -> std::io::Result<VolumeInfo> {
    if image.len() < HEADER_MAGIC.len() as u64 {
        return Ok(VolumeInfo::invalid());
    }
    let mut found: Option<(u64, u64)> = None; // (partition offset, header offset)
    if let Some(skip) = skip_sectors {
        let lseek = skip as u64 * SECTOR_SIZE;
        if magic_at(image, lseek + HEADER_OFFSET)? {
            found = Some((lseek, lseek + HEADER_OFFSET));
        }
    } else {
        for (lseek, _) in PROBES {
            if magic_at(image, lseek + HEADER_OFFSET)? {
                found = Some((lseek, lseek + HEADER_OFFSET));
                break;
            }
        }
        // A rebuilt image whose descriptor is the first thing in the file.
        if found.is_none() && magic_at(image, 0)? {
            found = Some((0, 0));
        }
    }
    let Some((lseek, header)) = found else { return Ok(VolumeInfo::invalid()) };
    let mut fields = [0u8; 16];
    if image.read_at(header + 20, &mut fields)? != fields.len() {
        return Ok(VolumeInfo::invalid());
    }
    Ok(VolumeInfo {
        is_valid: true,
        disc_lseek: lseek,
        header_offset: header,
        root_sector: le32(&fields, 0),
        root_size: le32(&fields, 4),
        file_time: le64(&fields, 8),
        disc_format: format_of(lseek),
    })
}

/// Whether the image carries the tag of an optimized (rebuilt) XISO.
pub fn is_optimized_image(image: &mut Image, skip_sectors: Option<u32>) -> std::io::Result<bool> {
    let lseek = match skip_sectors {
        Some(skip) => skip as u64 * SECTOR_SIZE,
        None => {
            let volume = get_volume_info(image, None)?;
            if !volume.is_valid {
                return Ok(false);
            }
            volume.disc_lseek
        }
    };
    let mut tag = [0u8; 24];
    if image.read_at(lseek + OPTIMIZED_TAG_OFFSET, &mut tag)? != tag.len() {
        return Ok(false);
    }
    Ok(tag[..OPTIMIZED_TAG_MIN] == OPTIMIZED_TAG[..OPTIMIZED_TAG_MIN])
}

/// One entry of a directory table.
#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: String,
    pub is_directory: bool,
    pub start_sector: u32,
    /// Bytes of a file; bytes of the table for a directory.
    pub size: u32,
}

/// The longest directory entry: 14 bytes of fields and a name of up to 255 bytes.
const ENTRY_WINDOW: usize = FILENAME_OFFSET + 255;

/// The bytes at one entry's position, as far as the image has them. The original read an entry field by
/// field (`ReadExact`), failing with "Read error: expected N bytes, got M" at the field the image ends in;
/// `take` gives the same failure for the same field from one read.
struct EntryBytes {
    data: [u8; ENTRY_WINDOW],
    got: usize,
}

impl EntryBytes {
    fn read(image: &mut Image, position: u64) -> std::io::Result<EntryBytes> {
        let mut data = [0u8; ENTRY_WINDOW];
        let got = image.read_at(position, &mut data)?;
        Ok(EntryBytes { data, got })
    }

    /// The field of `length` bytes at `at` (the fields before it were taken already).
    fn take(&self, at: usize, length: usize) -> Result<&[u8]> {
        if at + length <= self.got {
            Ok(&self.data[at..at + length])
        } else {
            Err(HelperError::io_message(format!(
                "Read error: expected {length} bytes, got {}",
                self.got.saturating_sub(at)
            )))
        }
    }
}

/// `ReadExact` of the original for one plain read.
fn read_exact(image: &mut Image, offset: u64, buffer: &mut [u8]) -> Result<()> {
    let got = image.read_at(offset, buffer)?;
    if got == buffer.len() {
        Ok(())
    } else {
        Err(HelperError::io_message(format!("Read error: expected {} bytes, got {got}", buffer.len())))
    }
}

/// The entries of the directory table at `dir_start`, in listing order: each entry, then its left subtree,
/// then its right one (XISOSharp's `ReadDirectoryEntries`). "." and ".." are left out.
pub fn read_directory_entries(image: &mut Image, dir_start: u64, table_size: u64, context: &str) -> Result<Vec<DirEntry>> {
    let mut entries = Vec::new();
    if table_size == 0 {
        return Ok(entries);
    }
    let length = image.len();
    let bad = |detail: String| HelperError::format(format!("invalid TOC entry at '{context}': {detail}"));
    let mut pending: Vec<u64> = vec![0];
    let mut visited: HashSet<u64> = HashSet::new();
    while let Some(offset) = pending.pop() {
        let position = dir_start + offset;
        if position >= length || position >= dir_start + table_size {
            let place = if position < length { "outside the directory table" } else { "outside the image" };
            return Err(bad(format!(
                "child offset {offset} (seek {position}) points {place} (table at {dir_start}, size {table_size}, image length {length})."
            )));
        }
        if !visited.insert(position) {
            return Err(bad(format!(
                "directory cycle detected \u{2014} entry at offset {position} was already visited."
            )));
        }
        if visited.len() > MAX_TOC_ENTRIES_PER_TABLE {
            return Err(bad(format!(
                "too many entries in one directory table (>{MAX_TOC_ENTRIES_PER_TABLE}, possible corrupt offset chain)."
            )));
        }
        let bytes = EntryBytes::read(image, position)?;
        let left = le16(bytes.take(0, 2)?, 0);
        // An empty directory: its table starts with padding, or with an entry of nothing but zeros.
        if left == 0xFFFF && offset == 0 {
            continue;
        }
        if left == 0 && offset == 0 && bytes.take(2, 12).is_ok_and(|fields| fields.iter().all(|&b| b == 0)) {
            continue;
        }
        let right = le16(bytes.take(2, 2)?, 0);
        let start_sector = le32(bytes.take(4, 4)?, 0);
        let size = le32(bytes.take(8, 4)?, 0);
        let attributes = bytes.take(12, 1)?[0] & ATTRIBUTE_VALID_MASK;
        let name_length = bytes.take(13, 1)?[0] as usize;
        let name = latin1_to_string(bytes.take(FILENAME_OFFSET, name_length)?);
        if names::is_structurally_invalid_entry_name(&name) {
            return Err(bad(format!("filename '{name}' is empty or contains a path separator.")));
        }
        if name != "." && name != ".." {
            entries.push(DirEntry {
                name,
                is_directory: attributes & ATTRIBUTE_DIRECTORY != 0,
                start_sector,
                size,
            });
        }
        if right != 0 && right != 0xFFFF {
            pending.push(right as u64 * 4);
        }
        if left != 0 && left != 0xFFFF {
            pending.push(left as u64 * 4);
        }
    }
    Ok(entries)
}

/// An image with its volume found: the file system as the commands use it.
pub struct Xiso {
    pub image: Image,
    pub name: String,
    pub volume: VolumeInfo,
}

impl Xiso {
    /// Probes the image for its volume.
    pub fn open(mut image: Image, name: &str) -> Result<Xiso> {
        let volume = get_volume_info(&mut image, None)?;
        if !volume.is_valid {
            return Err(HelperError::format(format!("Not a valid XISO: {name}")));
        }
        Ok(Xiso { image, name: name.to_string(), volume })
    }

    pub fn with_volume(image: Image, name: &str, volume: VolumeInfo) -> Xiso {
        Xiso { image, name: name.to_string(), volume }
    }

    /// The entries of the table at `sector`, in listing order; "." and ".." are left out.
    pub fn read_table(&mut self, sector: u32, size: u32, context: &str) -> Result<Vec<DirEntry>> {
        let start = sector as u64 * SECTOR_SIZE + self.volume.disc_lseek;
        read_directory_entries(&mut self.image, start, size as u64, context)
    }

    pub fn root(&mut self) -> Result<Vec<DirEntry>> {
        self.list_directory("/")
    }

    /// The directory at `path` ("/" is the root), found from the root down: every segment is the first
    /// directory entry of that name, compared without regard to case (XISOSharp's `ListDirectory`).
    pub fn list_directory(&mut self, path: &str) -> Result<Vec<DirEntry>> {
        let (mut sector, mut size) = (self.volume.root_sector, self.volume.root_size);
        if sector == 0 && size == 0 {
            return Ok(Vec::new()); // an image without files
        }
        if path != "/" {
            for segment in path.trim_start_matches('/').split('/').filter(|s| !s.is_empty()) {
                let found = self
                    .read_table(sector, size, path)?
                    .into_iter()
                    .find(|e| e.is_directory && same_name(&e.name, segment))
                    .ok_or_else(|| HelperError::invalid_data(format!("Path not found: {path}")))?;
                (sector, size) = (found.start_sector, found.size);
            }
        }
        self.read_table(sector, size, path)
    }

    /// The entry at `path`, or `None` when its directory has no such entry (XISOSharp's `GetEntryInfo`).
    pub fn entry(&mut self, path: &str) -> Result<Option<DirEntry>> {
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').filter(|s| !s.is_empty()).collect();
        let Some((last, parents)) = segments.split_last() else { return Ok(None) };
        let parent = format!("/{}", parents.join("/"));
        Ok(self.list_directory(&parent)?.into_iter().find(|e| same_name(&e.name, last)))
    }

    pub fn file_offset(&self, entry: &DirEntry) -> u64 {
        entry.start_sector as u64 * SECTOR_SIZE + self.volume.disc_lseek
    }

    /// Reads the start of a file: at most `limit` bytes.
    pub fn read_file_start(&mut self, entry: &DirEntry, limit: usize) -> Result<Vec<u8>> {
        let mut data = vec![0u8; (entry.size as usize).min(limit)];
        let offset = self.file_offset(entry);
        self.image.read_exact_at(offset, &mut data)?;
        Ok(data)
    }

    /// SHA-256 of the file at `path`; `None` when the image has no such entry (XISOSharp's `ComputeFileHash`).
    pub fn hash_file(&mut self, path: &str) -> Result<Option<[u8; 32]>> {
        let Some(entry) = self.entry(path)? else { return Ok(None) };
        if entry.is_directory {
            return Err(HelperError::invalid_data(format!("Cannot hash a directory: {path}")));
        }
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; (entry.size as usize).clamp(1, 1 << 20)];
        let mut offset = self.file_offset(&entry);
        let mut left = entry.size as u64;
        while left > 0 {
            let take = (left as usize).min(buffer.len());
            if self.image.read_at(offset, &mut buffer[..take])? != take {
                return Err(HelperError::io_message(format!(
                    "Unexpected end of file data at sector {}",
                    entry.start_sector
                )));
            }
            hasher.update(&buffer[..take]);
            offset += take as u64;
            left -= take as u64;
        }
        Ok(Some(hasher.finalize().into()))
    }
}

/// Copies `total` bytes of the image from `offset` on to `out`, reporting each chunk but the last.
fn copy_bytes(
    image: &mut Image,
    mut offset: u64,
    total: u64,
    out: &mut dyn Write,
    cancel: &CancelToken,
    progress: Progress<'_>,
) -> Result<()> {
    let mut buffer = vec![0u8; (total as usize).clamp(1, COPY_BUFFER_SIZE)];
    let mut done = 0u64;
    while done < total {
        cancel.check()?;
        let take = ((total - done) as usize).min(buffer.len());
        image.read_exact_at(offset, &mut buffer[..take])?;
        out.write_all(&buffer[..take])?;
        offset += take as u64;
        done += take as u64;
        if done < total {
            progress(ProgressEvent::FileProgress { size: done, count: total });
        }
    }
    Ok(())
}

/// XDVDFS names compare without regard to case (`OrdinalIgnoreCase`).
pub fn same_name(a: &str, b: &str) -> bool {
    a == b || names::ordinal_ignore_case_key(a) == names::ordinal_ignore_case_key(b)
}

// ---------------------------------------------------------------- checks before a conversion

fn has_trailing_magic(image: &mut Image, volume: &VolumeInfo) -> std::io::Result<bool> {
    magic_at(image, volume.header_offset + 20 + 16 + UNUSED_SIZE as u64)
}

/// Whether the optimized tag is at its place, and whether it could not be read at all
/// (XISOSharp's `ProbeOptimizedTag`).
fn probe_optimized_tag(image: &mut Image, lseek: u64) -> (bool, bool) {
    let mut tag = [0u8; 24];
    match image.read_at(lseek + OPTIMIZED_TAG_OFFSET, &mut tag) {
        Ok(got) if got == tag.len() => (tag[..OPTIMIZED_TAG_MIN] == OPTIMIZED_TAG[..OPTIMIZED_TAG_MIN], false),
        _ => (false, true),
    }
}

/// The checks XISOSharp's `VerifyXiso` runs before an image is extracted or rewritten. `name` is how the
/// messages call the image. A failure is logged as the library logged it and returned.
pub fn verify_xiso(xiso: &mut Xiso, name: &str) -> Result<()> {
    let fail = |log: String, message: String| -> Result<()> {
        remember_library_error(&log);
        Err(HelperError::format(message))
    };
    let mut magic = [0u8; 20];
    read_exact(&mut xiso.image, xiso.volume.header_offset + 20 + 16 + UNUSED_SIZE as u64, &mut magic)?;
    if &magic != HEADER_MAGIC {
        return fail(format!("{name} appears to be corrupt"), format!("Corrupt XISO: {name}"));
    }
    let (sector, size) = (xiso.volume.root_sector, xiso.volume.root_size);
    if sector == 0 && size == 0 {
        // XisoEmptyException is not an XisoFormatException: the helper did not report it as a refusal.
        return Err(HelperError::other("XisoEmptyException", format!("xbox image {name} contains no files.")));
    }
    let length = xiso.image.len();
    let total_sectors = length / SECTOR_SIZE;
    let root_start = sector as u64 * SECTOR_SIZE + xiso.volume.disc_lseek;
    if sector as u64 >= total_sectors || root_start >= length {
        return fail(
            format!("{name}: root directory sector {sector} exceeds total sectors {total_sectors}"),
            format!(
                "Corrupt XISO: {name} \u{2014} root directory sector {sector} is beyond end of image ({total_sectors} sectors)."
            ),
        );
    }
    if size == 0 {
        return fail(
            format!("{name}: root directory size is zero but sector is non-zero"),
            format!("Corrupt XISO: {name} \u{2014} root directory size is zero with non-zero sector pointer."),
        );
    }
    let available = length - root_start;
    if size as u64 > available {
        return fail(
            format!("{name}: root directory size {size} exceeds available space {available}"),
            format!(
                "Corrupt XISO: {name} \u{2014} root directory size {size} bytes exceeds available space ({available} bytes from sector {sector})."
            ),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- the walk of extraction and rewriting

/// One entry as the tree walk of extraction and rewriting reads it (XISOSharp's `TocEntry`).
pub struct TocEntry {
    pub left: u16,
    pub right: u16,
    pub start_sector: u32,
    pub size: u32,
    /// The attribute byte without its reserved bits.
    pub attributes: u8,
    pub name: String,
    /// Where the entry ends in the image.
    end_position: u64,
    /// "." or "..": read, never processed.
    structural: bool,
    /// What the handler attached when the entry was read (rewriting: its node in the new tree).
    pub tag: Option<usize>,
}

impl TocEntry {
    pub fn is_directory(&self) -> bool {
        self.attributes & ATTRIBUTE_DIRECTORY != 0
    }
}

/// What a walk does with the entries: extraction writes them to the host, rewriting collects them into the
/// tree of the new image. Directories are told apart by the number the handler gave them (0 is the root).
pub trait TocHandler {
    /// Extraction takes any name (it makes them host-safe); everything else refuses a name that is empty
    /// or holds a path separator the moment it is read.
    fn extracts(&self) -> bool;
    /// An entry was read. Entries are read before they are processed: an entry, its left children, and only
    /// then - in sorted order - each is processed and its right children are read.
    fn entry_read(&mut self, dir: usize, entry: &mut TocEntry, path: &str) -> Result<()>;
    /// A directory entry is processed under `name`; the answer is the number its own entries are given.
    fn directory(&mut self, dir: usize, entry: &TocEntry, name: &str) -> Result<usize>;
    /// A file entry is processed under `name`; `path` is the display path of its directory.
    fn file(&mut self, image: &mut Image, lseek: u64, dir: usize, entry: &TocEntry, name: &str, path: &str) -> Result<()>;
}

/// The walk of a directory tree in each table's sorted order (XISOSharp's `TraverseXiso`).
pub struct Traversal<'a> {
    pub image: &'a mut Image,
    pub lseek: u64,
    pub cancel: &'a CancelToken,
    pub handler: &'a mut dyn TocHandler,
}

impl Traversal<'_> {
    /// Walks the tree whose root table is at `dir_start`. `path` is how messages call the root, with a
    /// trailing separator. `ll_compat` reads the right-child offsets as older, unoptimized images need.
    pub fn run(&mut self, dir_start: u64, table_size: u64, path: &str, ll_compat: bool) -> Result<()> {
        self.traverse(dir_start, table_size, path, 0, ll_compat, 0)
    }

    fn in_table(&self, position: u64, dir_start: u64, table_size: u64) -> bool {
        position >= dir_start && position < self.image.len() && position < dir_start + table_size
    }

    /// Reads the entry at `read_pos`, stepping over sector padding (`ReadTocEntry`); `None` for an empty table.
    fn read_entry(
        &mut self,
        dir_start: u64,
        read_pos: &mut u64,
        visited: &mut HashSet<u64>,
        table_size: u64,
        path: &str,
        dir: usize,
    ) -> Result<Option<TocEntry>> {
        let length = self.image.len();
        let bad = |detail: String| HelperError::format(format!("invalid TOC entry at '{path}': {detail}"));
        loop {
            let position = *read_pos;
            if !self.in_table(position, dir_start, table_size) {
                return Err(bad(format!(
                    "entry offset {position} lies outside the directory table (table at {dir_start}, size {table_size}, image length {length})."
                )));
            }
            if !visited.insert(position) {
                return Err(bad(format!(
                    "directory cycle detected \u{2014} entry at offset {position} was already visited."
                )));
            }
            if visited.len() > MAX_TOC_ENTRIES_PER_TABLE {
                return Err(bad(format!(
                    "too many entries in one directory table (>{MAX_TOC_ENTRIES_PER_TABLE}, possible corrupt offset chain)."
                )));
            }
            let bytes = EntryBytes::read(self.image, position)?;
            let left = le16(bytes.take(0, 2)?, 0);
            // Padding (0xFFFF) or an entry of nothing but zeros: the table is empty, or the next entry was
            // pushed to the next sector.
            let empty = left == 0xFFFF || {
                let fields = bytes.take(2, 12)?;
                left == 0 && fields.iter().all(|&b| b == 0)
            };
            if empty {
                if position == dir_start {
                    return Ok(None);
                }
                let relative = position - dir_start;
                let padded = relative + (SECTOR_SIZE - relative % SECTOR_SIZE);
                let next = dir_start + padded;
                if !self.in_table(next, dir_start, table_size) {
                    return Err(bad(format!(
                        "padded table offset {padded} points outside the directory table (table at {dir_start}, size {table_size}, image length {length})."
                    )));
                }
                *read_pos = next;
                continue;
            }
            let fields = bytes.take(2, 12)?;
            let name_length = fields[11] as usize;
            let name = latin1_to_string(bytes.take(FILENAME_OFFSET, name_length)?);
            if !self.handler.extracts() && names::is_structurally_invalid_entry_name(&name) {
                remember_library_error(&format!("filename '{name}' contains invalid character(s), aborting."));
                return Err(HelperError::format(format!("Filename '{name}' contains invalid character(s).")));
            }
            let structural = name == "." || name == "..";
            let mut entry = TocEntry {
                left,
                right: le16(fields, 0),
                start_sector: le32(fields, 2),
                size: le32(fields, 6),
                attributes: fields[10] & ATTRIBUTE_VALID_MASK,
                name,
                end_position: position + (FILENAME_OFFSET + name_length) as u64,
                structural,
                tag: None,
            };
            if !structural {
                self.handler.entry_read(dir, &mut entry, path)?;
            }
            return Ok(Some(entry));
        }
    }

    fn traverse(
        &mut self,
        dir_start: u64,
        table_size: u64,
        path: &str,
        dir: usize,
        mut ll_compat: bool,
        depth: usize,
    ) -> Result<()> {
        self.cancel.check()?;
        if depth > MAX_TOC_DEPTH {
            return Err(HelperError::format(format!(
                "invalid TOC entry at '{path}': maximum directory depth {MAX_TOC_DEPTH} exceeded (possible directory cycle)."
            )));
        }
        let length = self.image.len();
        let table = format!("(table at {dir_start}, size {table_size}, image length {length})");
        let mut visited: HashSet<u64> = HashSet::new();
        let mut used = names::UsedNames::new();
        // The entries whose left children are being read; each is processed when they are done.
        let mut stack: Vec<TocEntry> = Vec::new();
        let mut read_pos = dir_start;
        loop {
            self.cancel.check()?;
            let Some(entry) = self.read_entry(dir_start, &mut read_pos, &mut visited, table_size, path, dir)? else {
                return Ok(());
            };
            if entry.left != 0 {
                let left_pos = dir_start + entry.left as u64 * 4;
                if !self.in_table(left_pos, dir_start, table_size) {
                    return Err(HelperError::format(format!(
                        "invalid TOC entry at '{path}{}': left child offset {} (seek {left_pos}) points outside the directory table {table}.",
                        entry.name, entry.left
                    )));
                }
                ll_compat = false;
                stack.push(entry);
                if stack.len() > MAX_TOC_STACK_FRAMES {
                    return Err(HelperError::format(format!(
                        "invalid TOC entry at '{path}': intra-table traversal stack exceeded {MAX_TOC_STACK_FRAMES} frames (possible corrupt offset chain)."
                    )));
                }
                read_pos = left_pos;
                continue;
            }
            let mut current = entry;
            loop {
                self.process(&current, path, dir, ll_compat, depth, &mut used)?;
                if current.right != 0 {
                    let mut right = current.right;
                    if ll_compat {
                        // An unoptimized image of an old tool can carry a right offset that skips the
                        // rest of the sector: the next entry then starts the next sector.
                        let end_sector = (current.end_position - dir_start) / SECTOR_SIZE;
                        if right as u64 * 4 / SECTOR_SIZE > end_sector {
                            right = (end_sector * 512 + 512) as u16;
                        }
                    }
                    let right_pos = dir_start + right as u64 * 4;
                    if !self.in_table(right_pos, dir_start, table_size) {
                        return Err(HelperError::format(format!(
                            "invalid TOC entry at '{path}': right child offset {right} (seek {right_pos}) points outside the directory table {table}."
                        )));
                    }
                    read_pos = right_pos;
                    break;
                }
                match stack.pop() {
                    Some(parent) => current = parent,
                    None => return Ok(()),
                }
            }
        }
    }

    /// One entry in its turn (`ProcessTocEntry`): a directory is walked right here, a file handed on.
    fn process(
        &mut self,
        entry: &TocEntry,
        path: &str,
        dir: usize,
        ll_compat: bool,
        depth: usize,
        used: &mut names::UsedNames,
    ) -> Result<()> {
        self.cancel.check()?;
        if entry.structural {
            return Ok(());
        }
        let mut name = entry.name.clone();
        if self.handler.extracts() {
            let resolved = names::resolve_extraction_name(&name, used);
            if resolved != name {
                remember_library_error(&format!("warning: renamed unsafe entry '{name}' to '{resolved}'"));
            }
            name = resolved;
        }
        if !entry.is_directory() {
            return self.handler.file(self.image, self.lseek, dir, entry, &name, path);
        }
        let child_path = format!("{path}{name}{}", std::path::MAIN_SEPARATOR);
        let child = self.handler.directory(dir, entry, &name)?;
        if entry.size == 0 {
            return Ok(()); // an empty directory without a table
        }
        let length = self.image.len();
        let table_start = entry.start_sector as u64 * SECTOR_SIZE + self.lseek;
        if table_start >= length {
            return Err(HelperError::format(format!(
                "invalid TOC entry at '{child_path}': directory start sector {} (seek {table_start}) points outside the image (length {length}).",
                entry.start_sector
            )));
        }
        if entry.size as u64 > length - table_start {
            // The stray ")" is the original's.
            return Err(HelperError::format(format!(
                "invalid TOC entry at '{child_path}': directory size {} (ends at {}) exceeds image length {length}).",
                entry.size,
                table_start + entry.size as u64
            )));
        }
        self.traverse(table_start, entry.size as u64, &child_path, child, ll_compat, depth + 1)
    }
}

// ---------------------------------------------------------------- extraction

/// Writes the walked entries under a host folder.
struct Extractor<'a> {
    /// The host folder of each directory number.
    dirs: Vec<PathBuf>,
    cancel: &'a CancelToken,
    progress: Progress<'a>,
}

impl TocHandler for Extractor<'_> {
    fn extracts(&self) -> bool {
        true
    }

    fn entry_read(&mut self, _dir: usize, _entry: &mut TocEntry, _path: &str) -> Result<()> {
        Ok(())
    }

    fn directory(&mut self, dir: usize, _entry: &TocEntry, name: &str) -> Result<usize> {
        let target = self.dirs[dir].join(name);
        fs::create_dir_all(&target)?;
        self.dirs.push(target);
        Ok(self.dirs.len() - 1)
    }

    fn file(&mut self, image: &mut Image, lseek: u64, dir: usize, entry: &TocEntry, name: &str, path: &str) -> Result<()> {
        let offset = entry.start_sector as u64 * SECTOR_SIZE + lseek;
        let size = entry.size as u64;
        if size > 0 && offset + size > image.len() {
            // Told before anything is written: no partial file is left behind.
            return Err(HelperError::other(
                "ExtractFileException",
                format!(
                    "Failed to extract \"{path}{name}\" (sector {}, {size} bytes) -> \"{name}\": image data ends before the reported file size (read {} of {size} bytes)",
                    entry.start_sector,
                    image.len().saturating_sub(offset)
                ),
            ));
        }
        let mut file = fs::File::create(self.dirs[dir].join(name))?;
        copy_bytes(image, offset, size, &mut file, self.cancel, self.progress)?;
        file.flush()?;
        (self.progress)(ProgressEvent::FileAdded { size, sector: 0 });
        Ok(())
    }
}

/// Writes every file and folder of the image under `out_dir`, names made safe for the host
/// (XISOSharp's `UnpackImage` with `ExtractNamePolicy.Sanitize`, one file at a time).
pub fn unpack(xiso: &mut Xiso, out_dir: &Path, cancel: &CancelToken, progress: Progress<'_>) -> Result<()> {
    let lseek = xiso.volume.disc_lseek;
    let ll_compat = !probe_optimized_tag(&mut xiso.image, lseek).0;
    let name = xiso.name.clone();
    verify_xiso(xiso, &name)?;
    fs::create_dir_all(out_dir)?;
    let root_start = xiso.volume.root_sector as u64 * SECTOR_SIZE + lseek;
    let root_size = xiso.volume.root_size as u64;
    let display = format!("{}{}", out_dir.display(), std::path::MAIN_SEPARATOR);
    let mut extractor = Extractor { dirs: vec![out_dir.to_path_buf()], cancel, progress };
    Traversal { image: &mut xiso.image, lseek, cancel, handler: &mut extractor }.run(root_start, root_size, &display, ll_compat)
}

// ---------------------------------------------------------------- audit

/// The result of the integrity audit (XISOSharp's `XisoAuditResult`). The commands read whether the image
/// is valid and what is wrong with it; the rest is what the original's result carried as well.
#[cfg_attr(not(test), allow(dead_code))]
pub struct AuditResult {
    pub is_valid: bool,
    pub is_optimized: bool,
    pub files_checked: u64,
    pub dirs_checked: u64,
    pub issues: Vec<String>,
}

/// The most issues an audit collects.
// PORT-NOTE: the original has no such limit. A table whose directories lead back to themselves makes its
// audit walk every path down to the depth limit, which with two such directories does not end in any
// useful time; only the first five issues are ever shown, so the audit stops walking at this many.
const MAX_AUDIT_ISSUES: usize = 10_000;

/// Checks the volume descriptor and every directory entry against the image's length
/// (XISOSharp's `AuditXiso`). With `require_optimized` a missing optimized tag is an issue too.
pub fn audit(image: &mut Image, require_optimized: bool) -> Result<AuditResult> {
    let failed = |issue: &str| AuditResult {
        is_valid: false,
        is_optimized: false,
        files_checked: 0,
        dirs_checked: 0,
        issues: vec![issue.to_string()],
    };
    let volume = get_volume_info(image, None)?;
    if !volume.is_valid {
        return Ok(failed("Header magic not found at any known disc offset."));
    }
    if !has_trailing_magic(image, &volume).unwrap_or(false) {
        return Ok(failed("Corrupt XISO: trailing header magic not found."));
    }
    let length = image.len();
    let lseek = volume.disc_lseek;
    let (is_optimized, tag_unreadable) = probe_optimized_tag(image, lseek);
    if volume.root_sector == 0 && volume.root_size == 0 {
        // an image without files: nothing to walk
        return Ok(AuditResult { is_valid: true, is_optimized, files_checked: 0, dirs_checked: 0, issues: Vec::new() });
    }

    let mut walk = AuditWalk { image, length, lseek, issues: Vec::new(), files: 0, dirs: 0 };
    if !is_optimized && require_optimized {
        walk.issues.push(if tag_unreadable {
            "Could not read optimized tag (file too short).".to_string()
        } else {
            format!("Optimized tag not found at offset {OPTIMIZED_TAG_OFFSET}.")
        });
    }
    let root_start = volume.root_sector as u64 * SECTOR_SIZE + lseek;
    if root_start >= length {
        walk.issues.push(format!(
            "Root directory sector {} (offset {root_start}) exceeds file length {length}.",
            volume.root_sector
        ));
        return Ok(AuditResult { is_valid: false, is_optimized, files_checked: 0, dirs_checked: 0, issues: walk.issues });
    }
    if volume.root_size as u64 > length - root_start {
        walk.issues.push(format!(
            "Root directory size {} at offset {root_start} exceeds available space {}.",
            volume.root_size,
            length - root_start
        ));
    }
    walk.table(root_start, volume.root_size as u64, "/", 0)?;
    Ok(AuditResult {
        is_valid: walk.issues.is_empty(),
        is_optimized,
        files_checked: walk.files,
        dirs_checked: walk.dirs,
        issues: walk.issues,
    })
}

/// An entry as the audit reads it: the attribute byte as stored, so reserved bits show.
struct AuditEntry {
    right: u16,
    start_sector: u32,
    size: u32,
    raw_attributes: u8,
    name: String,
}

struct AuditWalk<'a> {
    image: &'a mut Image,
    length: u64,
    lseek: u64,
    issues: Vec<String>,
    files: u64,
    dirs: u64,
}

impl AuditWalk<'_> {
    fn outside(&self, position: u64, table_start: u64, table_size: u64) -> bool {
        position >= self.length || position >= table_start + table_size
    }

    /// One directory table in sorted order (`AuditWalk`): the first problem of a table ends its walk.
    fn table(&mut self, table_start: u64, table_size: u64, path: &str, depth: usize) -> Result<()> {
        if self.issues.len() >= MAX_AUDIT_ISSUES {
            return Ok(());
        }
        if depth > MAX_TOC_DEPTH {
            self.issues.push(format!(
                "Invalid TOC entry at '{path}': maximum directory depth {MAX_TOC_DEPTH} exceeded."
            ));
            return Ok(());
        }
        let mut count = 0usize;
        let mut visited: HashSet<u64> = HashSet::new();
        let mut stack: Vec<AuditEntry> = Vec::new();
        let mut position = table_start;
        loop {
            count += 1;
            if count > MAX_TOC_ENTRIES_PER_TABLE {
                self.issues.push(format!(
                    "Invalid TOC entry at '{path}': too many entries in one directory table (possible corrupt offset chain)."
                ));
                return Ok(());
            }
            if self.outside(position, table_start, table_size) {
                self.issues.push(format!(
                    "Directory offset {position} ({path}) exceeds the directory table (table at {table_start}, size {table_size}, image length {}).",
                    self.length
                ));
                return Ok(());
            }
            if !visited.insert(position) {
                self.issues.push(format!(
                    "Cycle detected: directory entry at offset {position} ({path}) was already visited on this path."
                ));
                return Ok(());
            }
            let bytes = EntryBytes::read(self.image, position)?;
            let left = le16(bytes.take(0, 2)?, 0);
            if position == table_start {
                // an empty directory: padding, or an entry of nothing but zeros
                if left == 0xFFFF {
                    return Ok(());
                }
                if left == 0 && bytes.take(2, 12).is_ok_and(|fields| fields.iter().all(|&b| b == 0)) {
                    return Ok(());
                }
            }
            let mut left_pos = None;
            if left != 0 && left != 0xFFFF {
                let target = table_start + left as u64 * 4;
                if self.outside(target, table_start, table_size) {
                    self.issues.push(format!(
                        "Left child offset {left} (seek {target}) exceeds the directory table in {path} (table at {table_start}, size {table_size})."
                    ));
                } else {
                    left_pos = Some(target);
                }
            }
            let right = le16(bytes.take(2, 2)?, 0);
            let start_sector = le32(bytes.take(4, 4)?, 0);
            let size = le32(bytes.take(8, 4)?, 0);
            let raw_attributes = bytes.take(12, 1)?[0];
            let name_length = bytes.take(13, 1)?[0] as usize;
            let name = latin1_to_string(bytes.take(FILENAME_OFFSET, name_length)?);
            let entry = AuditEntry { right, start_sector, size, raw_attributes, name };
            if let Some(target) = left_pos {
                stack.push(entry);
                if stack.len() > MAX_TOC_STACK_FRAMES {
                    self.issues.push(format!(
                        "Invalid TOC entry at '{path}': intra-table traversal stack exceeded {MAX_TOC_STACK_FRAMES} frames (possible corrupt offset chain)."
                    ));
                    return Ok(());
                }
                position = target;
                continue;
            }
            // The entry, then its right child; with none, the entries waiting for their left children.
            let mut current = entry;
            loop {
                self.entry(&current, path, depth)?;
                if current.right != 0 && current.right != 0xFFFF {
                    let target = table_start + current.right as u64 * 4;
                    if self.outside(target, table_start, table_size) {
                        self.issues.push(format!(
                            "Right child offset {} (seek {target}) exceeds the directory table in {path} (table at {table_start}, size {table_size}).",
                            current.right
                        ));
                        return Ok(());
                    }
                    position = target;
                    break;
                }
                match stack.pop() {
                    Some(parent) => current = parent,
                    None => return Ok(()),
                }
            }
        }
    }

    /// One entry (`AuditParsedEntry`): its name, where it points, its attributes; a directory is walked.
    fn entry(&mut self, entry: &AuditEntry, path: &str, depth: usize) -> Result<()> {
        let name = &entry.name;
        if name == "." || name == ".." {
            return Ok(());
        }
        if name.contains(['/', '\\']) {
            self.issues.push(format!("Filename '{name}' contains path separator in {path}."));
        } else if names::is_invalid_entry_name(name) {
            self.issues.push(format!("Filename '{name}' contains invalid character(s) in {path}."));
        }
        let is_directory = entry.raw_attributes & ATTRIBUTE_VALID_MASK & ATTRIBUTE_DIRECTORY != 0;
        let offset = entry.start_sector as u64 * SECTOR_SIZE + self.lseek;
        // PORT-NOTE: the original reports every entry whose sector is at or past the end of the image, an
        // empty file included. Its own writer (and this one) gives an empty file the next free sector, which
        // for the last file of an image that ends on a 64 KiB boundary is the end of the image: the
        // original then failed its own output. An empty file right at the end is not reported here.
        let empty_file_at_end = !is_directory && entry.size == 0 && offset == self.length;
        if offset >= self.length && !empty_file_at_end {
            self.issues.push(format!(
                "Sector {} (offset {offset}) for '{path}{name}' exceeds file length {}.",
                entry.start_sector, self.length
            ));
        }
        if entry.raw_attributes & ATTRIBUTE_RESERVED_MASK != 0 {
            self.issues.push(format!(
                "Reserved attribute bits set in '{path}{name}': 0x{:02X}.",
                entry.raw_attributes
            ));
        }
        if !is_directory {
            // a file that merely ends past the image is not reported: the conversions check the data itself
            self.files += 1;
            return Ok(());
        }
        self.dirs += 1;
        if entry.size == 0 || offset >= self.length {
            return Ok(());
        }
        let end = offset + entry.size as u64;
        if end > self.length {
            self.issues.push(format!(
                "Directory '{path}{name}' size {} (ends at {end}) exceeds file length {}.",
                entry.size, self.length
            ));
        }
        self.table(offset, entry.size as u64, &format!("{path}{name}/"), depth + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A directory entry as stored: children in 4-byte units.
    fn entry(left: u16, right: u16, sector: u32, size: u32, attributes: u8, name: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&left.to_le_bytes());
        bytes.extend_from_slice(&right.to_le_bytes());
        bytes.extend_from_slice(&sector.to_le_bytes());
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes.push(attributes);
        bytes.push(name.len() as u8);
        bytes.extend_from_slice(name.as_bytes());
        while bytes.len() % 4 != 0 {
            bytes.push(0xFF);
        }
        bytes
    }

    /// An image of `sectors` sectors whose table sits in sector 1.
    fn image_with_table(table: &[u8], sectors: usize) -> Image {
        let mut data = vec![0xFFu8; sectors * SECTOR_SIZE as usize];
        data[2048..2048 + table.len()].copy_from_slice(table);
        let length = data.len() as u64;
        Image::new(Box::new(Cursor::new(data)), length)
    }

    #[test]
    fn a_table_lists_each_entry_then_its_left_then_its_right_children() {
        // "m" with "a" to its left (at byte 20) and "z" to its right (at byte 40)
        let mut table = entry(5, 10, 3, 7, ATTRIBUTE_ARCHIVE, "m.bin");
        table.resize(20, 0xFF);
        table.extend(entry(0, 0, 4, 1, ATTRIBUTE_DIRECTORY, "a"));
        table.resize(40, 0xFF);
        table.extend(entry(0, 0, 5, 2, ATTRIBUTE_ARCHIVE, "z.bin"));
        let mut image = image_with_table(&table, 8);
        let entries = read_directory_entries(&mut image, 2048, 2048, "/").expect("a sound table");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["m.bin", "a", "z.bin"]);
        assert!(entries[1].is_directory && !entries[0].is_directory);
        assert_eq!((entries[2].start_sector, entries[2].size), (5, 2));
    }

    #[test]
    fn an_empty_table_is_padding_or_zeros() {
        let mut image = image_with_table(&[], 4);
        assert!(read_directory_entries(&mut image, 2048, 2048, "/").expect("padding").is_empty());
        let mut image = image_with_table(&[0u8; 16], 4);
        assert!(read_directory_entries(&mut image, 2048, 2048, "/").expect("zeros").is_empty());
        assert!(read_directory_entries(&mut image, 2048, 0, "/").expect("no table").is_empty());
    }

    #[test]
    fn a_child_outside_the_table_is_refused_with_the_place_named() {
        let table = entry(0, 512, 3, 7, ATTRIBUTE_ARCHIVE, "a.bin"); // 512 * 4 = the table's size
        let mut image = image_with_table(&table, 4);
        let error = read_directory_entries(&mut image, 2048, 2048, "/media").expect_err("outside");
        assert!(error.is_refusal());
        assert_eq!(
            error.describe(),
            "the image is damaged or not an Xbox image: invalid TOC entry at '/media': child offset 2048 (seek 4096) points outside the directory table (table at 2048, size 2048, image length 8192)."
        );
        // past the end of the image the place is the image
        let table = entry(0, 0xFFFE, 3, 7, ATTRIBUTE_ARCHIVE, "a.bin");
        let mut image = image_with_table(&table, 4);
        let error = read_directory_entries(&mut image, 2048, 1 << 20, "/").expect_err("outside");
        assert!(error.describe().contains("points outside the image (table at 2048"));
    }

    #[test]
    fn a_cycle_and_a_separator_in_a_name_are_refused() {
        let table = entry(0, 5, 3, 7, ATTRIBUTE_ARCHIVE, "a.bin"); // 20 bytes
        let mut both = table.clone();
        both.extend(entry(0, 5, 3, 7, ATTRIBUTE_ARCHIVE, "b.bin")); // points at itself
        let mut image = image_with_table(&both, 4);
        let error = read_directory_entries(&mut image, 2048, 2048, "/").expect_err("cycle");
        assert!(error.describe().ends_with("directory cycle detected \u{2014} entry at offset 2068 was already visited."));

        let mut image = image_with_table(&entry(0, 0, 3, 7, ATTRIBUTE_ARCHIVE, "a/b"), 4);
        let error = read_directory_entries(&mut image, 2048, 2048, "/").expect_err("separator");
        assert!(error.describe().ends_with("filename 'a/b' is empty or contains a path separator."));
    }

    /// Collects what a walk reads and processes.
    struct Recorder {
        extract: bool,
        read: Vec<String>,
        processed: Vec<String>,
    }

    impl TocHandler for Recorder {
        fn extracts(&self) -> bool {
            self.extract
        }

        fn entry_read(&mut self, _dir: usize, entry: &mut TocEntry, _path: &str) -> Result<()> {
            self.read.push(entry.name.clone());
            Ok(())
        }

        fn directory(&mut self, _dir: usize, _entry: &TocEntry, name: &str) -> Result<usize> {
            self.processed.push(format!("{name}/"));
            Ok(1)
        }

        fn file(&mut self, _image: &mut Image, _lseek: u64, _dir: usize, _entry: &TocEntry, name: &str, path: &str) -> Result<()> {
            self.processed.push(format!("{path}{name}"));
            Ok(())
        }
    }

    fn walk(image: &mut Image, table_size: u64, extract: bool) -> (Result<()>, Recorder) {
        let cancel = CancelToken::new();
        let mut recorder = Recorder { extract, read: Vec::new(), processed: Vec::new() };
        let result = Traversal { image, lseek: 0, cancel: &cancel, handler: &mut recorder }.run(2048, table_size, "X:", false);
        (result, recorder)
    }

    #[test]
    fn the_walk_reads_down_the_left_side_and_processes_in_sorted_order() {
        let mut table = entry(5, 10, 3, 7, ATTRIBUTE_ARCHIVE, "m.bin");
        table.resize(20, 0xFF);
        table.extend(entry(0, 0, 4, 1, ATTRIBUTE_ARCHIVE, "a.bin"));
        table.resize(40, 0xFF);
        table.extend(entry(0, 0, 5, 2, ATTRIBUTE_ARCHIVE, "z.bin"));
        let mut image = image_with_table(&table, 8);
        let (result, recorder) = walk(&mut image, 2048, false);
        assert!(result.is_ok());
        assert_eq!(recorder.read, ["m.bin", "a.bin", "z.bin"]);
        assert_eq!(recorder.processed, ["X:a.bin", "X:m.bin", "X:z.bin"]);
    }

    #[test]
    fn the_walk_steps_over_sector_padding_to_the_next_sector() {
        // the right child points into the padding that ends the first sector
        let mut table = entry(0, 100, 3, 7, ATTRIBUTE_ARCHIVE, "a.bin");
        table.resize(2048, 0xFF);
        table.extend(entry(0, 0, 5, 2, ATTRIBUTE_ARCHIVE, "b.bin"));
        let mut image = image_with_table(&table, 8);
        let (result, recorder) = walk(&mut image, 4096, false);
        assert!(result.is_ok());
        assert_eq!(recorder.processed, ["X:a.bin", "X:b.bin"]);
    }

    #[test]
    fn the_walk_refuses_a_bad_name_unless_it_extracts() {
        let table = entry(0, 0, 3, 7, ATTRIBUTE_ARCHIVE, "a\\b");
        let mut image = image_with_table(&table, 4);
        let (result, _) = walk(&mut image, 2048, false);
        assert_eq!(
            result.expect_err("a separator").describe(),
            "the image is damaged or not an Xbox image: Filename 'a\\b' contains invalid character(s)."
        );
        let mut image = image_with_table(&table, 4);
        let (result, recorder) = walk(&mut image, 2048, true);
        assert!(result.is_ok());
        assert_eq!(recorder.processed, ["X:a_b"]);
    }

    #[test]
    fn the_walk_names_a_child_offset_outside_the_table() {
        let table = entry(0, 600, 3, 7, ATTRIBUTE_ARCHIVE, "a.bin");
        let mut image = image_with_table(&table, 4);
        let (result, _) = walk(&mut image, 2048, false);
        assert_eq!(
            result.expect_err("outside").describe(),
            "the image is damaged or not an Xbox image: invalid TOC entry at 'X:': right child offset 600 (seek 4448) points outside the directory table (table at 2048, size 2048, image length 8192)."
        );
    }

    /// A volume descriptor at 0x10000 pointing at the root table in sector 0x108, in `sectors` sectors.
    fn volume_image(root: &[u8], root_size: u32, sectors: usize, patch: impl FnOnce(&mut Vec<u8>)) -> Image {
        let mut data = vec![0u8; sectors * 2048];
        data[31337..31337 + 24].copy_from_slice(OPTIMIZED_TAG);
        let header = HEADER_OFFSET as usize;
        data[header..header + 20].copy_from_slice(HEADER_MAGIC);
        data[header + 20..header + 24].copy_from_slice(&ROOT_DIRECTORY_SECTOR.to_le_bytes());
        data[header + 24..header + 28].copy_from_slice(&root_size.to_le_bytes());
        data[header + 2028..header + 2048].copy_from_slice(HEADER_MAGIC);
        let at = ROOT_DIRECTORY_SECTOR as usize * 2048;
        data[at..at + 2048].fill(0xFF);
        data[at..at + root.len()].copy_from_slice(root);
        patch(&mut data);
        let length = data.len() as u64;
        Image::new(Box::new(Cursor::new(data)), length)
    }

    #[test]
    fn the_audit_passes_a_sound_image_and_counts_its_entries() {
        let mut root = entry(0, 5, 0x109, 2048, ATTRIBUTE_DIRECTORY, "dir");
        root.resize(20, 0xFF);
        root.extend(entry(0, 0, 0x10A, 5, ATTRIBUTE_ARCHIVE, "file.bin"));
        let mut image = volume_image(&root, 2048, 0x10C, |data| {
            let at = 0x109 * 2048;
            data[at..at + 2048].fill(0xFF);
        });
        let result = audit(&mut image, true).expect("readable");
        assert!(result.is_valid, "{:?}", result.issues);
        assert!(result.is_optimized);
        assert_eq!((result.files_checked, result.dirs_checked), (1, 1));
    }

    #[test]
    fn the_audit_reports_as_the_original_did() {
        let mut root = entry(0, 5, 99_999, 5, 0x68, "a:b");
        root.resize(20, 0xFF);
        root.extend(entry(0, 600, 0x10A, 5, ATTRIBUTE_ARCHIVE, "file.bin"));
        let mut image = volume_image(&root, 2048, 0x10C, |data| data[31337] = b'X');
        let result = audit(&mut image, true).expect("readable");
        assert!(!result.is_valid && !result.is_optimized);
        let mut expected = vec!["Optimized tag not found at offset 31337.".to_string()];
        if cfg!(windows) {
            expected.push("Filename 'a:b' contains invalid character(s) in /.".to_string());
        }
        expected.push("Sector 99999 (offset 204797952) for '/a:b' exceeds file length 548864.".to_string());
        expected.push("Reserved attribute bits set in '/a:b': 0x68.".to_string());
        expected.push(
            "Right child offset 600 (seek 543072) exceeds the directory table in / (table at 540672, size 2048)."
                .to_string(),
        );
        assert_eq!(result.issues, expected);
    }

    #[test]
    fn the_audit_stops_at_a_missing_volume_or_closing_magic() {
        let mut image = image_with_table(&[], 4);
        let result = audit(&mut image, false).expect("readable");
        assert_eq!(result.issues, ["Header magic not found at any known disc offset."]);

        let mut image = volume_image(&[], 2048, 0x10C, |data| data[HEADER_OFFSET as usize + 2028] = b'X');
        let result = audit(&mut image, false).expect("readable");
        assert_eq!(result.issues, ["Corrupt XISO: trailing header magic not found."]);
    }

    #[test]
    fn an_image_is_checked_before_it_is_converted() {
        let root = entry(0, 0, 0x10A, 5, ATTRIBUTE_ARCHIVE, "file.bin");
        let image = volume_image(&root, 2048, 0x10C, |_| {});
        let mut xiso = Xiso::open(image, "game.iso").expect("a volume");
        assert!(verify_xiso(&mut xiso, "game").is_ok());

        let image = volume_image(&root, 0, 0x10C, |data| data[HEADER_OFFSET as usize + 20..][..4].fill(0));
        let mut xiso = Xiso::open(image, "game.iso").expect("a volume");
        let error = verify_xiso(&mut xiso, "game.iso").expect_err("no files");
        assert!(!error.is_refusal());
        assert!(error.describe().starts_with("XisoEmptyException: xbox image game.iso contains no files."));

        let image = volume_image(&root, 1 << 30, 0x10C, |_| {});
        let mut xiso = Xiso::open(image, "game.iso").expect("a volume");
        let error = verify_xiso(&mut xiso, "game").expect_err("too large a root");
        assert_eq!(
            error.describe(),
            "the image is damaged or not an Xbox image: Corrupt XISO: game \u{2014} root directory size 1073741824 bytes exceeds available space (8192 bytes from sector 264)."
        );
    }
}
