//! Writing an optimized XISO in extract-xiso's layout (XISOSharp's `XisoWriter`): the volume descriptors,
//! then per directory its table, its files and its subdirectories. A game folder, another image's files and
//! a ZArchive are all written through the same tree.

use std::fs::{self, File};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::avl::{compare_key, Arena, Insert};
use super::reader::{TocEntry, TocHandler, Traversal, Xiso};
use super::*;
use crate::error::{remember_library_error, CancelToken, HelperError, Result};

/// A directory of the tree being built: `None` is the root.
pub type DirRef = Option<usize>;

/// The directories and files of an image to write.
#[derive(Default)]
pub struct DirTree {
    pub arena: Arena,
    pub root: Option<usize>,
}

fn n_sectors(bytes: u64) -> u64 {
    bytes.div_ceil(SECTOR_SIZE)
}

impl DirTree {
    pub fn new() -> Self {
        Self::default()
    }

    fn tree_of(&self, dir: DirRef) -> Option<usize> {
        match dir {
            None => self.root,
            Some(node) => self.arena.nodes[node].subdirectory,
        }
    }

    /// Adds an entry to `dir`; `None` when the directory already has the name (in any case).
    pub fn add(&mut self, dir: DirRef, name: Vec<u8>, is_directory: bool, size: u32, payload: usize) -> Option<usize> {
        let node = self.arena.add(name, is_directory, size, payload);
        let (top, result) = self.arena.insert(self.tree_of(dir), node);
        if result == Insert::Duplicate {
            self.arena.nodes.pop();
            return None;
        }
        match dir {
            None => self.root = Some(top),
            Some(parent) => self.arena.nodes[parent].subdirectory = Some(top),
        }
        Some(node)
    }

    /// Places the entries of one table; returns the table's size in bytes.
    fn place_entries(&mut self, tree: Option<usize>) -> Result<u32> {
        let mut size = 0u64;
        for node in self.arena.prefix(tree) {
            let mut length = (FILENAME_OFFSET + self.arena.nodes[node].name.len()) as u64;
            length += (4 - length % 4) % 4;
            // An entry never straddles two sectors.
            if n_sectors(size + length) > n_sectors(size) {
                size += (SECTOR_SIZE - size % SECTOR_SIZE) % SECTOR_SIZE;
            }
            // Children are addressed in 4-byte units through 16 bits.
            if size / 4 > u16::MAX as u64 {
                return Err(HelperError::invalid_data(
                    "A directory holds more entries than an XDVDFS directory table can address.",
                ));
            }
            self.arena.nodes[node].offset = size as u32;
            size += length;
        }
        Ok(size as u32)
    }

    /// Every directory in the order its sectors are handed out: a directory, then each of its
    /// subdirectories (in table order) with everything below it.
    fn layout_order(&self) -> Vec<DirRef> {
        let mut out = Vec::new();
        let mut pending: Vec<DirRef> = vec![None];
        while let Some(dir) = pending.pop() {
            out.push(dir);
            let children = self.arena.prefix(self.tree_of(dir));
            for child in children.into_iter().rev() {
                if self.arena.nodes[child].is_directory {
                    pending.push(Some(child));
                }
            }
        }
        out
    }

    /// Sizes every table and assigns every sector; returns (root table size, sectors used).
    fn layout(&mut self) -> Result<(u32, u64)> {
        let root_size = self.place_entries(self.root)?;
        for node in 0..self.arena.nodes.len() {
            if self.arena.nodes[node].is_directory {
                let size = match self.arena.nodes[node].subdirectory {
                    Some(tree) => self.place_entries(Some(tree))?,
                    None => SECTOR_SIZE as u32, // an empty directory is one sector of padding
                };
                self.arena.nodes[node].file_size = size;
            }
        }

        let mut current = ROOT_DIRECTORY_SECTOR as u64;
        for dir in self.layout_order() {
            let table_size = match dir {
                None => root_size,
                Some(node) => self.arena.nodes[node].file_size,
            };
            if let Some(node) = dir {
                self.arena.nodes[node].start_sector = sector32(current)?;
            }
            let tree = self.tree_of(dir);
            if tree.is_none() && dir.is_some() {
                current += 1;
                continue;
            }
            current += n_sectors(table_size as u64);
            for node in self.arena.prefix(tree) {
                if !self.arena.nodes[node].is_directory {
                    self.arena.nodes[node].start_sector = sector32(current)?;
                    current += n_sectors(self.arena.nodes[node].file_size as u64);
                }
            }
        }
        sector32(current)?;
        Ok((root_size, current))
    }

    /// The bytes of a directory's table, padded to whole sectors.
    fn table(&self, dir: DirRef, table_size: u32) -> Vec<u8> {
        let tree = self.tree_of(dir);
        let mut table = vec![PAD_BYTE; (n_sectors(table_size as u64).max(1) * SECTOR_SIZE) as usize];
        for index in self.arena.prefix(tree) {
            let node = &self.arena.nodes[index];
            let at = node.offset as usize;
            let child = |c: Option<usize>| c.map_or(0u16, |c| (self.arena.nodes[c].offset / 4) as u16);
            table[at..at + 2].copy_from_slice(&child(node.left).to_le_bytes());
            table[at + 2..at + 4].copy_from_slice(&child(node.right).to_le_bytes());
            table[at + 4..at + 8].copy_from_slice(&node.start_sector.to_le_bytes());
            let size = if node.is_directory {
                (n_sectors(node.file_size as u64) * SECTOR_SIZE) as u32
            } else {
                node.file_size
            };
            table[at + 8..at + 12].copy_from_slice(&size.to_le_bytes());
            table[at + 12] = if node.is_directory { ATTRIBUTE_DIRECTORY } else { ATTRIBUTE_ARCHIVE };
            table[at + 13] = node.name.len() as u8;
            table[at + FILENAME_OFFSET..at + FILENAME_OFFSET + node.name.len()].copy_from_slice(&node.name);
        }
        table
    }
}

fn sector32(sector: u64) -> Result<u32> {
    u32::try_from(sector)
        .map_err(|_| HelperError::invalid_data("The image is too large for XDVDFS (more than 4 GiB of sectors)."))
}

/// The first 0x108 sectors: ECMA-119 descriptors (so the image mounts as an empty CD), the optimized tag
/// and the XDVDFS volume descriptor.
fn system_area(total_sectors: u32, root_size: u32, file_time: u64) -> Vec<u8> {
    let mut area = vec![0u8; (ROOT_DIRECTORY_SECTOR as u64 * SECTOR_SIZE) as usize];
    let tag = OPTIMIZED_TAG_OFFSET as usize;
    area[tag..tag + OPTIMIZED_TAG.len()].copy_from_slice(OPTIMIZED_TAG);

    area[0x8000] = 0x01;
    area[0x8001..0x8006].copy_from_slice(b"CD001");
    area[0x8006] = 0x01;
    area[0x8050..0x8054].copy_from_slice(&total_sectors.to_le_bytes());
    area[0x8054..0x8058].copy_from_slice(&total_sectors.to_be_bytes());
    area[0x8078..0x8084].copy_from_slice(&[0x01, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x08, 0x08, 0x00]);
    area[0x80BE..0x832D].fill(0x20);
    for stamp in 0..4 {
        let at = 0x832D + stamp * 17;
        area[at..at + 16].fill(b'0');
        area[at + 16] = 0;
    }
    area[0x832D + 4 * 17] = 0x01;
    area[0x8800] = 0xFF;
    area[0x8801..0x8806].copy_from_slice(b"CD001");
    area[0x8806] = 0x01;

    let header = HEADER_OFFSET as usize;
    area[header..header + 20].copy_from_slice(HEADER_MAGIC);
    area[header + 20..header + 24].copy_from_slice(&ROOT_DIRECTORY_SECTOR.to_le_bytes());
    area[header + 24..header + 28].copy_from_slice(&root_size.to_le_bytes());
    area[header + 28..header + 36].copy_from_slice(&file_time.to_le_bytes());
    let closing = header + 36 + UNUSED_SIZE;
    area[closing..closing + 20].copy_from_slice(HEADER_MAGIC);
    area
}

/// Copies one file's bytes into the image: (payload, destination, progress). A source that gives fewer
/// bytes than the entry's size is not an error here: the entry is stored with the size that was written.
pub type CopyFile<'a> = &'a mut dyn FnMut(usize, &mut dyn Write, Progress<'_>) -> Result<()>;

struct Counted<W: Write> {
    inner: W,
    written: u64,
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Writes the tree as an image at `out`. `file_time` is the volume's timestamp (a Windows FILETIME).
pub fn write_image(
    tree: &mut DirTree,
    out: &Path,
    file_time: u64,
    cancel: &CancelToken,
    progress: Progress<'_>,
    copy: CopyFile<'_>,
) -> Result<()> {
    let (root_size, used_sectors) = tree.layout()?;
    let length = (used_sectors * SECTOR_SIZE).div_ceil(FILE_MODULUS) * FILE_MODULUS;
    let total_sectors = sector32(length / SECTOR_SIZE)?;

    let mut out = Counted { inner: BufWriter::with_capacity(1 << 20, File::create(out)?), written: 0 };
    out.write_all(&system_area(total_sectors, root_size, file_time))?;

    let padding = [PAD_BYTE; SECTOR_SIZE as usize];
    // (where an entry's size field is in the image, the size its file really had)
    let mut shrunk: Vec<(u64, u32)> = Vec::new();
    // The image's own progress, told once per copy buffer's worth of bytes.
    let mut reported = 0u64;
    let mut image_progress = |written: u64, progress: Progress<'_>| {
        if written / COPY_BUFFER_SIZE as u64 > reported / COPY_BUFFER_SIZE as u64 || written == length {
            reported = written;
            progress(ProgressEvent::ImageProgress { written, length });
        }
    };
    for dir in tree.layout_order() {
        cancel.check()?;
        let (table_size, start) = match dir {
            None => (root_size, ROOT_DIRECTORY_SECTOR),
            Some(node) => (tree.arena.nodes[node].file_size, tree.arena.nodes[node].start_sector),
        };
        expect_position(out.written, start)?;
        out.write_all(&tree.table(dir, table_size))?;
        for index in tree.arena.prefix(tree.tree_of(dir)) {
            let (is_directory, size, sector, payload) = {
                let node = &tree.arena.nodes[index];
                (node.is_directory, node.file_size as u64, node.start_sector, node.payload)
            };
            if is_directory || size == 0 {
                continue;
            }
            cancel.check()?;
            expect_position(out.written, sector)?;
            let before = out.written;
            copy(payload, &mut out, progress)?;
            let written = out.written - before;
            if written > size {
                return Err(HelperError::io_message(format!(
                    "A file changed while it was written: {written} bytes instead of {size}."
                )));
            }
            let tail = (SECTOR_SIZE - written % SECTOR_SIZE) % SECTOR_SIZE;
            out.write_all(&padding[..tail as usize])?;
            if written < size {
                // The source ended early (XISOSharp's `WriteFileData`): the entry gets the size that was
                // written, and the check that follows every conversion reports the file.
                let node = &mut tree.arena.nodes[index];
                remember_library_error(&format!(
                    "WARNING: File {} is truncated. Reported size: {size} bytes, wrote size: {written} bytes!",
                    latin1_to_string(&node.name)
                ));
                node.file_size = written as u32;
                shrunk.push((start as u64 * SECTOR_SIZE + node.offset as u64 + 8, written as u32));
                // the rest of the sectors the layout gave the file stays empty
                let unused = n_sectors(size) * SECTOR_SIZE - (written + tail);
                out.write_all(&vec![0u8; unused as usize])?;
            }
            progress(ProgressEvent::FileAdded { size: written, sector: 0 });
            image_progress(out.written, progress);
        }
    }

    let zeros = vec![0u8; (length - out.written) as usize];
    out.write_all(&zeros)?;
    out.flush()?;
    image_progress(out.written, progress);
    if !shrunk.is_empty() {
        // The tables were written before the files: the sizes that turned out smaller go in now.
        let file = out.inner.get_mut();
        for (position, size) in shrunk {
            file.seek(SeekFrom::Start(position))?;
            file.write_all(&size.to_le_bytes())?;
        }
        file.flush()?;
    }
    Ok(())
}

fn expect_position(written: u64, sector: u32) -> Result<()> {
    if written == sector as u64 * SECTOR_SIZE {
        Ok(())
    } else {
        Err(HelperError::other(
            "InvalidOperationException",
            format!("The image layout is inconsistent: sector {sector} is not at byte {written}."),
        ))
    }
}

/// Now as a Windows FILETIME (100 ns ticks since 1601).
pub fn file_time_now() -> u64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() / 100)
        .unwrap_or(0);
    unix as u64 + 116_444_736_000_000_000
}

/// A name as XDVDFS stores it: one byte per character.
fn encode_latin1(name: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(name.len());
    for (index, unit) in name.encode_utf16().enumerate() {
        if unit > 0xFF {
            return Err(HelperError::other(
                "ArgumentException",
                format!(
                    "Character U+{unit:04X} at position {index} is outside the Latin-1 range (0x00-0xFF). (Parameter 'text')"
                ),
            ));
        }
        bytes.push(unit as u8);
    }
    if bytes.len() > 255 {
        return Err(HelperError::invalid_data(format!(
            "Filename '{name}' is {} characters; an XDVDFS directory entry holds at most 255.",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Copies up to `total` bytes; a source that ends early ends the copy (the writer then stores what came).
fn copy_reader(reader: &mut dyn std::io::Read, total: u64, out: &mut dyn Write, cancel: &CancelToken, progress: Progress<'_>) -> Result<()> {
    let mut buffer = vec![0u8; (total as usize).clamp(1, COPY_BUFFER_SIZE)];
    let mut done = 0u64;
    while done < total {
        cancel.check()?;
        let take = ((total - done) as usize).min(buffer.len());
        let n = reader.read(&mut buffer[..take])?;
        if n == 0 {
            break;
        }
        out.write_all(&buffer[..n])?;
        done += n as u64;
        if done < total {
            progress(ProgressEvent::FileProgress { size: done, count: total });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- names

/// The longest name the Xbox itself takes.
const XBOX_NAME_LIMIT: usize = 42;

/// What is wrong with a name as one component of an image path (XISOSharp's `GetComponentError`).
fn component_error(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("Filename component is empty.".to_string());
    }
    if name.contains(['/', '\\']) {
        return Some(format!(
            "Filename '{name}' contains a path separator; one directory entry holds one component."
        ));
    }
    if let Some(unit) = name.encode_utf16().find(|&unit| unit > 0xFF) {
        return Some(format!(
            "Filename '{name}' contains U+{unit:04X}, which is outside the Latin-1/Windows-1252 range XDVDFS stores."
        ));
    }
    let length = name.encode_utf16().count();
    if length > XBOX_NAME_LIMIT {
        return Some(format!(
            "Filename component '{name}' is {length} characters; the Xbox limit is {XBOX_NAME_LIMIT} characters."
        ));
    }
    None
}

/// One name of the tree about to be written (XISOSharp's `ValidateXboxNames`, not strict): a name that is
/// only longer than the Xbox takes is a warning, anything else wrong with it refuses the image.
pub(super) fn check_component(name: &str, image_path: &str) -> Result<()> {
    let Some(error) = component_error(name) else { return Ok(()) };
    let only_long = name.encode_utf16().count() > XBOX_NAME_LIMIT
        && name.encode_utf16().all(|unit| unit <= 0xFF)
        && !name.contains(['/', '\\']);
    if only_long {
        remember_library_error(&format!("warning: {error} Image path: '{image_path}'."));
        Ok(())
    } else {
        Err(HelperError::format(format!("{error} Image path: '{image_path}'.")))
    }
}

/// The names of a tree, each directory in its sorted order with its own entries right after it.
fn validate_tree_names(tree: &DirTree, dir: DirRef, parent_path: &str) -> Result<()> {
    let mut entries = tree.arena.prefix(tree.tree_of(dir));
    entries.sort_by(|&a, &b| compare_key(&tree.arena.nodes[a].name, &tree.arena.nodes[b].name));
    for index in entries {
        let node = &tree.arena.nodes[index];
        let name = latin1_to_string(&node.name);
        let path = if parent_path.is_empty() { name.clone() } else { format!("{parent_path}/{name}") };
        check_component(&name, &path)?;
        if node.is_directory {
            validate_tree_names(tree, Some(index), &path)?;
        }
    }
    Ok(())
}

/// 1234567 as "1,234,567" (.NET's "N0").
pub(super) fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

// ---------------------------------------------------------------- folder -> image

/// One entry of the folder being packed.
struct ScanNode {
    name: String,
    is_directory: bool,
    size: u64,
    host: PathBuf,
    children: Vec<usize>,
}

/// The order of names in a directory for names not yet encoded: UTF-16 units, ASCII letters folded.
pub(super) fn name_key(name: &str) -> Vec<u16> {
    name.encode_utf16().map(|unit| if (0x61..=0x7A).contains(&unit) { unit - 32 } else { unit }).collect()
}

/// The folder as it will be packed (XISOSharp's `GenerateAvlTreeLocal`): node 0 is the folder itself.
struct Scan<'a> {
    nodes: Vec<ScanNode>,
    skipped: u32,
    cancel: &'a CancelToken,
}

impl Scan<'_> {
    /// The entries of one folder in ordinal order of their names. An entry that cannot be read is skipped
    /// with a warning, as the original did; the comparison with the folder that follows reports it.
    fn folder(&mut self, folder: &Path, dir: usize, relative: &str) -> Result<()> {
        let mut entries: Vec<(Vec<u16>, String, PathBuf)> = Vec::new();
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push((name.encode_utf16().collect(), name, entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut taken: std::collections::HashSet<Vec<u16>> = std::collections::HashSet::new();
        for (_, name, path) in entries {
            self.cancel.check()?;
            let display = if relative.is_empty() { name.clone() } else { format!("{relative}/{name}") };
            match self.entry(dir, &name, &path, &display, &mut taken) {
                Ok(()) => {}
                Err(HelperError::Io(error)) => {
                    self.skipped += 1;
                    remember_library_error(&match error.kind() {
                        std::io::ErrorKind::PermissionDenied => format!("warning: permission denied: {name}, skipping."),
                        std::io::ErrorKind::NotFound => format!("warning: directory not found: {name}, skipping."),
                        _ => format!("warning: I/O error on {name}: {error}, skipping."),
                    });
                }
                Err(other) => return Err(other),
            }
        }
        Ok(())
    }

    fn entry(
        &mut self,
        dir: usize,
        name: &str,
        path: &Path,
        display: &str,
        taken: &mut std::collections::HashSet<Vec<u16>>,
    ) -> Result<()> {
        let link = fs::symlink_metadata(path)?;
        let (is_directory, is_link) = entry_kind(&link, path);
        if is_directory && is_link {
            // A link or junction to a folder is not followed: it can lead anywhere, even back here.
            remember_library_error(&format!(
                "warning: skipping reparse point (symlink/junction): {name}, not descending."
            ));
            self.skipped += 1;
            return Ok(());
        }
        let node = self.nodes.len();
        if is_directory {
            self.nodes.push(ScanNode {
                name: name.to_string(),
                is_directory: true,
                size: 0,
                host: path.to_path_buf(),
                children: Vec::new(),
            });
            // The folder's own entries first, then the folder takes its place among its siblings.
            self.folder(path, node, display)?;
        } else {
            // a link to a file is packed as the file it leads to
            let size = if is_link { fs::metadata(path)?.len() } else { link.len() };
            if size > u32::MAX as u64 {
                return Err(HelperError::other(
                    "XisoFileTooLargeException",
                    format!(
                        "File '{name}' is too large for XISO ({} bytes exceeds the 4 GB limit).",
                        group_thousands(size)
                    ),
                ));
            }
            if is_link {
                remember_library_error(&format!(
                    "warning: packing symlink as target content (links are not preserved): {display}."
                ));
            }
            self.nodes.push(ScanNode {
                name: name.to_string(),
                is_directory: false,
                size,
                host: path.to_path_buf(),
                children: Vec::new(),
            });
        }
        if !taken.insert(name_key(name)) {
            return Err(HelperError::invalid_data(format!(
                "Cannot pack '{display}': a case-insensitive duplicate of '{name}' is already in the image."
            )));
        }
        self.nodes[dir].children.push(node);
        Ok(())
    }

    /// The names in the order the original walked its tree: sorted, a folder's entries right after it.
    fn validate(&self, dir: usize, parent_path: &str) -> Result<()> {
        let mut children = self.nodes[dir].children.clone();
        children.sort_by_key(|&child| name_key(&self.nodes[child].name));
        for child in children {
            let node = &self.nodes[child];
            let path = if parent_path.is_empty() { node.name.clone() } else { format!("{parent_path}/{}", node.name) };
            check_component(&node.name, &path)?;
            if node.is_directory {
                self.validate(child, &path)?;
            }
        }
        Ok(())
    }
}

/// Whether a folder entry is a directory, and whether it is a symbolic link, a junction or any other
/// reparse point - told by the entry's own attributes, as the original did.
#[cfg(windows)]
pub(super) fn entry_kind(link: &fs::Metadata, _path: &Path) -> (bool, bool) {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let attributes = link.file_attributes();
    (attributes & FILE_ATTRIBUTE_DIRECTORY != 0, attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

#[cfg(not(windows))]
pub(super) fn entry_kind(link: &fs::Metadata, path: &Path) -> (bool, bool) {
    let is_link = link.file_type().is_symlink();
    (link.is_dir() || (is_link && fs::metadata(path).is_ok_and(|m| m.is_dir())), is_link)
}

/// A game folder into an XISO (XISOSharp's `PackFromDirectory`): each folder's entries go into its tree
/// in ordinal order of their names, as the original inserted them.
pub fn pack_from_directory(source: &Path, out: &Path, cancel: &CancelToken, progress: Progress<'_>) -> Result<()> {
    let mut scan = Scan {
        nodes: vec![ScanNode {
            name: String::new(),
            is_directory: true,
            size: 0,
            host: source.to_path_buf(),
            children: Vec::new(),
        }],
        skipped: 0,
        cancel,
    };
    scan.folder(source, 0, "")?;
    if scan.skipped > 0 {
        remember_library_error(&format!(
            "warning: {} file(s)/director(y/ies) skipped due to access errors.",
            scan.skipped
        ));
    }
    scan.validate(0, "")?;
    cancel.check()?;

    let mut tree = DirTree::new();
    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    // (folder of the scan, its directory in the tree)
    let mut pending: Vec<(usize, DirRef)> = vec![(0, None)];
    while let Some((folder, dir)) = pending.pop() {
        for &child in &scan.nodes[folder].children {
            let node = &scan.nodes[child];
            let encoded = encode_latin1(&node.name)?;
            let duplicate = || {
                HelperError::invalid_data(format!(
                    "Cannot pack '{}': a case-insensitive duplicate of '{}' is already in the image.",
                    node.host.display(),
                    node.name
                ))
            };
            if node.is_directory {
                let added = tree.add(dir, encoded, true, 0, 0).ok_or_else(duplicate)?;
                pending.push((child, Some(added)));
            } else {
                tree.add(dir, encoded, false, node.size as u32, files.len()).ok_or_else(duplicate)?;
                files.push((node.host.clone(), node.size));
            }
        }
    }

    write_image(&mut tree, out, file_time_now(), cancel, progress, &mut |payload, target, progress| {
        let (path, size) = &files[payload];
        let mut file = File::open(path)?;
        copy_reader(&mut file, *size, target, cancel, progress)
    })
}

// ---------------------------------------------------------------- image -> image

const IMAGE_SUFFIXES: [&str; 6] = [".iso", ".xiso", ".img", ".cso", ".cci", ".zar"];

/// The extension of the last component of a path, dot included (.NET's `Path.GetExtension`).
fn extension_of(path: &str) -> &str {
    let name_start = path.rfind(['\\', '/']).map_or(0, |at| at + 1);
    match path[name_start..].rfind('.') {
        Some(dot) if name_start + dot + 1 < path.len() => &path[name_start + dot..],
        _ => "",
    }
}

fn has_image_suffix(name: &str) -> bool {
    let extension = extension_of(name);
    IMAGE_SUFFIXES.iter().any(|suffix| extension.eq_ignore_ascii_case(suffix))
}

/// XISOSharp's `StripImageSuffix`: the name without its image extension, and for an .iso or .cso without
/// the ".1" of a first part.
fn strip_image_suffix(name: &str) -> &str {
    if !has_image_suffix(name) {
        return name;
    }
    let extension = extension_of(name);
    let stem = &name[..name.len() - extension.len()];
    let split_kind = extension.eq_ignore_ascii_case(".iso") || extension.eq_ignore_ascii_case(".cso");
    match stem.strip_suffix(".1") {
        Some(base) if split_kind => base,
        _ => stem,
    }
}

/// How the checks before a rewrite call the image (XISOSharp's `StripRewriteSuffix`, then the name part):
/// "D:\dumps\Game.iso" is "Game".
fn rewrite_image_name(path: &str) -> String {
    let mut name = path;
    let old = name.len().checked_sub(4).filter(|&at| name.is_char_boundary(at) && name[at..].eq_ignore_ascii_case(".old"));
    if let Some(at) = old {
        name = &name[..at];
    } else if !has_image_suffix(name) && name.chars().count() > 4 {
        // an unknown extension is taken to be three characters long
        let cut = name.char_indices().rev().nth(3).map_or(0, |(at, _)| at);
        name = &name[..cut];
    }
    let name = strip_image_suffix(name);
    let start = name.rfind(['\\', '/']).map_or(0, |at| at + 1);
    name[start..].to_string()
}

/// Collects the entries of the image being rewritten into the tree of the new image.
struct Collector<'a> {
    tree: &'a mut DirTree,
    /// (offset in the source image, size) of each file, by payload.
    files: Vec<(u64, u32)>,
    lseek: u64,
}

impl TocHandler for Collector<'_> {
    fn extracts(&self) -> bool {
        false
    }

    /// The entries go into the new tree in the order the old table is read (entry, left, right).
    fn entry_read(&mut self, dir: usize, entry: &mut TocEntry, path: &str) -> Result<()> {
        let encoded: Vec<u8> = entry.name.chars().map(|c| c as u32 as u8).collect();
        let is_directory = entry.is_directory();
        let (size, payload) = if is_directory { (0, 0) } else { (entry.size, self.files.len()) };
        let node = self.tree.add(dir.checked_sub(1), encoded, is_directory, size, payload).ok_or_else(|| {
            HelperError::format(format!(
                "invalid TOC entry at '{path}': duplicate filename '{}' (names are case-insensitive).",
                entry.name
            ))
        })?;
        if !is_directory {
            self.files.push((entry.start_sector as u64 * SECTOR_SIZE + self.lseek, entry.size));
        }
        entry.tag = Some(node);
        Ok(())
    }

    fn directory(&mut self, _dir: usize, entry: &TocEntry, _name: &str) -> Result<usize> {
        match entry.tag {
            Some(node) => Ok(node + 1),
            None => Err(HelperError::other(
                "InvalidOperationException",
                format!("The directory '{}' was not read before it was walked.", entry.name),
            )),
        }
    }

    fn file(&mut self, _image: &mut Image, _lseek: u64, _dir: usize, _entry: &TocEntry, _name: &str, _path: &str) -> Result<()> {
        Ok(())
    }
}

/// Rewrites an image's game partition as an optimized XISO (XISOSharp's `Rewrite`): the same files under
/// the same names, the volume's timestamp kept, tables rebuilt and every gap removed. `source_path` is the
/// image's path as given (it names the image in messages).
pub fn rewrite(xiso: &mut Xiso, source_path: &str, out: &Path, cancel: &CancelToken, progress: Progress<'_>) -> Result<()> {
    cancel.check()?;
    super::reader::verify_xiso(xiso, &rewrite_image_name(source_path))?;
    let lseek = xiso.volume.disc_lseek;
    let root_start = xiso.volume.root_sector as u64 * SECTOR_SIZE + lseek;
    let root_size = xiso.volume.root_size as u64;
    // Messages name a directory by where the original would have put it: beside the output.
    let display = format!(
        "{}{}",
        out.parent().unwrap_or_else(|| Path::new("")).display(),
        std::path::MAIN_SEPARATOR
    );

    let mut tree = DirTree::new();
    let files = {
        let mut collector = Collector { tree: &mut tree, files: Vec::new(), lseek };
        Traversal { image: &mut xiso.image, lseek, cancel, handler: &mut collector }.run(root_start, root_size, &display, true)?;
        collector.files
    };
    validate_tree_names(&tree, None, "")?;
    cancel.check()?;

    let file_time = xiso.volume.file_time;
    let image = &mut xiso.image;
    write_image(&mut tree, out, file_time, cancel, progress, &mut |payload, target, progress| {
        let (mut offset, size) = files[payload];
        let total = size as u64;
        let mut buffer = vec![0u8; (size as usize).clamp(1, COPY_BUFFER_SIZE)];
        let mut done = 0u64;
        while done < total {
            cancel.check()?;
            let take = ((total - done) as usize).min(buffer.len());
            let read = image.read_at(offset, &mut buffer[..take])?;
            target.write_all(&buffer[..read])?;
            offset += read as u64;
            done += read as u64;
            if read < take {
                break; // the image ends inside the file: the writer stores what there was
            }
            if done < total {
                progress(ProgressEvent::FileProgress { size: done, count: total });
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rewrite_names_the_image_without_its_extension() {
        assert_eq!(rewrite_image_name(r"D:\dumps\Game.iso"), "Game");
        assert_eq!(rewrite_image_name("C:/x/Game.1.ISO"), "Game");
        assert_eq!(rewrite_image_name("Game.iso.old"), "Game");
        assert_eq!(rewrite_image_name(r"D:\dumps\Game.bin"), "Game");
        assert_eq!(rewrite_image_name("dump"), "dump");
        assert_eq!(rewrite_image_name("a.xiso"), "a");
    }

    #[test]
    fn names_are_checked_as_the_original_checked_them() {
        assert!(check_component("default.xbe", "default.xbe").is_ok());
        // longer than the Xbox takes is only a warning
        let long = "x".repeat(43);
        assert!(check_component(&long, &long).is_ok());
        let error = check_component("\u{20ac}.txt", "dir/\u{20ac}.txt").expect_err("not Latin-1");
        assert!(error.is_refusal());
        assert_eq!(
            error.describe(),
            "the image is damaged or not an Xbox image: Filename '\u{20ac}.txt' contains U+20AC, which is outside the Latin-1/Windows-1252 range XDVDFS stores. Image path: 'dir/\u{20ac}.txt'."
        );
        assert_eq!(group_thousands(4_294_967_296), "4,294,967,296");
        assert_eq!(group_thousands(999), "999");
    }

    #[test]
    fn a_file_that_ends_early_is_stored_with_what_was_read() {
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("short.iso");
        let mut tree = DirTree::new();
        tree.add(None, b"a.bin".to_vec(), false, 5000, 0).unwrap();
        tree.add(None, b"b.bin".to_vec(), false, 10, 1).unwrap();
        let cancel = CancelToken::new();
        let mut sizes = Vec::new();
        write_image(
            &mut tree,
            &out,
            0,
            &cancel,
            &mut |event| {
                if let ProgressEvent::FileAdded { size, .. } = event {
                    sizes.push(size);
                }
            },
            &mut |payload, target, _| {
                // the first file's source gives 3000 of its 5000 bytes
                let bytes = if payload == 0 { vec![7u8; 3000] } else { vec![9u8; 10] };
                target.write_all(&bytes)?;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(sizes, [3000, 10]);

        let image = Image::from_file(File::open(&out).unwrap()).unwrap();
        let entries = Xiso::open(image, "short.iso").unwrap().root().unwrap();
        let a = entries.iter().find(|e| e.name == "a.bin").unwrap();
        let b = entries.iter().find(|e| e.name == "b.bin").unwrap();
        assert_eq!((a.size, b.size), (3000, 10));
        let bytes = std::fs::read(&out).unwrap();
        let start = a.start_sector as usize * SECTOR_SIZE as usize;
        assert!(bytes[start..start + 3000].iter().all(|&byte| byte == 7));
        // padded to the sector from the size that was written, the sector the layout had left over stays empty
        assert!(bytes[start + 3000..start + 4096].iter().all(|&byte| byte == PAD_BYTE));
        assert!(bytes[start + 4096..start + 6144].iter().all(|&byte| byte == 0));
        assert_eq!(b.start_sector as usize * SECTOR_SIZE as usize, start + 6144);
    }

    #[test]
    fn entries_do_not_straddle_sectors() {
        let mut tree = DirTree::new();
        for i in 0..200 {
            tree.add(None, format!("a-rather-long-file-name-{i:04}.bin").into_bytes(), false, 1, 0);
        }
        let size = tree.place_entries(tree.root).unwrap_or(0);
        assert!(size > 2048);
        for node in &tree.arena.nodes {
            let length = (FILENAME_OFFSET + node.name.len()).div_ceil(4) * 4;
            assert_eq!(node.offset as usize / 2048, (node.offset as usize + length - 1) / 2048);
            assert_eq!(node.offset % 4, 0);
        }
    }

    #[test]
    fn the_system_area_carries_both_magics_and_the_tag() {
        let area = system_area(512, 92, 7);
        assert_eq!(&area[0x10000..0x10014], HEADER_MAGIC);
        assert_eq!(&area[0x107EC..0x10800], HEADER_MAGIC);
        assert_eq!(&area[31337..31337 + 8], b"in!xiso!");
        assert_eq!(&area[0x8050..0x8058], &[0, 2, 0, 0, 0, 0, 2, 0]);
        assert_eq!(area.len(), 0x108 * 2048);
    }
}
