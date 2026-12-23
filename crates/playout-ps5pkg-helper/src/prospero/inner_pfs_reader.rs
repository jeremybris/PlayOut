// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/ProsperoInnerPfsReader.cs.
//
//! Reader for the inner PFSv2 metadata. It consumes the already reconstructed mount, so list/extract verifies the
//! bytes that were actually packaged. Unsupported foreign layouts fail explicitly.
//!
//! Both `enumerate` functions keep the on-disk directory record order (at each level the files in dirent order, then
//! the subdirectories, each followed by its own contents) rather than sorting by path. Callers that need
//! alphabetical order must sort themselves.
//!
//! PORT-NOTE: `ReadFile` and `ExtractFile` are not carried over: the helper reads a file's bytes through the bounded
//! stream `SonyEnginePackageAccess.OpenInnerFile` gives it, never through these two.

use std::collections::HashSet;

use crate::dotnet::{
    ascii_get_string, checked_i32, read_i32_le, read_i64_le, read_u16_le, read_u32_le, read_u64_le, slice, Error,
    PResult, ReadStream,
};

pub const BLOCK_SIZE: i64 = 0x10000;
const INODE_SIZE: i64 = 0xA8;
/// The reference writer (and native layout) pack inodes at BlockSize/InodeSize per block, leaving the remainder of
/// each 64 KiB block unused. Inodes must NOT be read as one contiguous array.
const INODES_PER_BLOCK: i64 = BLOCK_SIZE / INODE_SIZE;
const SUPERBLOCK_MAGIC: i64 = 20130315;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub is_directory: bool,
    pub logical_offset: i64,
    pub size: i64,
    pub inode: u32,
}

#[derive(Debug, Clone, Copy)]
struct Inode {
    is_directory: bool,
    size: i64,
    offset: u64,
}

impl Inode {
    fn logical_offset(&self) -> PResult<i64> {
        i64::try_from(self.offset).map_err(|_| Error::invalid_data("Inner PFS offset is invalid."))
    }
}

/// Lists the inner PFS of a mount held in memory. `repair_truncated_offsets` reconstructs truncated 64-bit directory
/// offsets instead of failing (see [`repair_or_throw_truncated`]).
pub fn enumerate(mount: &[u8], repair_truncated_offsets: bool) -> PResult<Vec<Entry>> {
    let length = mount.len() as i64;
    let super_offset = find_superblock(mount)?;
    let inode_count = checked_int(read_i64_le(slice(mount, i64::from(super_offset) + 0x30, 8)?, 0), "inode count")?;
    if inode_count < 1 {
        return Err(Error::invalid_data("Inner PFS inode count is invalid."));
    }
    // The mount size is the only real bound: a bogus inode count simply cannot fit, so no arbitrary ceiling is
    // needed (any fixed cap would eventually reject a legitimate large title).
    let inode_table_end = i64::from(super_offset) + BLOCK_SIZE + inode_block_count(inode_count) * BLOCK_SIZE;
    if inode_table_end > length {
        return Err(Error::invalid_data("Inner PFS inode table is outside the reconstructed mount."));
    }

    let mut inodes: Vec<Inode> = Vec::with_capacity(inode_count as usize);
    for i in 0..inode_count {
        inodes.push(read_inode(slice(mount, i64::from(inode_offset(super_offset, i)?), INODE_SIZE)?));
    }

    repair_or_throw_truncated(
        &mut inodes,
        i64::from(super_offset),
        inode_block_count(inode_count) as i32,
        length,
        repair_truncated_offsets,
    )?;

    let mut result = Vec::new();
    walk_directory(mount, &inodes, 0, "", &mut result, &mut HashSet::new())?;
    Ok(result)
}

/// File-backed counterpart of [`enumerate`]: reads the inode table and directory records from a seekable mount
/// stream with 64-bit offsets, so a multi-GB mount never has to be materialized in memory.
///
/// `superblock_hint` is the logical mount offset of the inner superblock, when the caller already knows it (e.g.
/// from the FIH metadata-base field; -1 otherwise). Supplying it avoids scanning, and therefore decoding, the whole
/// image when `mount` decodes lazily. The hint is validated; when it is wrong or absent the reader falls back to a
/// full scan.
pub fn enumerate_stream(
    mount: &mut dyn ReadStream,
    superblock_hint: i64,
    repair_truncated_offsets: bool,
) -> PResult<Vec<Entry>> {
    let length = mount.length();
    let super_offset = find_superblock_in_stream(mount, length, superblock_hint)?;
    let inode_count_value = read_int64(mount, super_offset + 0x30)?;
    if !(1..=i64::from(i32::MAX)).contains(&inode_count_value) {
        return Err(Error::invalid_data("Inner PFS inode count is invalid."));
    }
    let inode_count = inode_count_value as i32;
    let inode_table_offset = super_offset + BLOCK_SIZE;
    // See the in-memory reader: the mount size is the real bound, not a fixed inode ceiling.
    if inode_table_offset + inode_block_count(inode_count) * BLOCK_SIZE > length {
        return Err(Error::invalid_data("Inner PFS inode table is outside the reconstructed mount."));
    }

    let mut inodes: Vec<Inode> = Vec::with_capacity(inode_count as usize);
    let mut inode_bytes = [0u8; INODE_SIZE as usize];
    for i in 0..i64::from(inode_count) {
        mount.set_position(inode_table_offset + (i / INODES_PER_BLOCK) * BLOCK_SIZE + (i % INODES_PER_BLOCK) * INODE_SIZE)?;
        mount.read_exactly(&mut inode_bytes)?;
        inodes.push(read_inode(&inode_bytes));
    }

    repair_or_throw_truncated(
        &mut inodes,
        super_offset,
        inode_block_count(inode_count) as i32,
        length,
        repair_truncated_offsets,
    )?;

    let mut result = Vec::new();
    walk_directory_in_stream(mount, length, &inodes, 0, "", &mut result, &mut HashSet::new())?;
    Ok(result)
}

fn find_superblock_in_stream(mount: &mut dyn ReadStream, length: i64, hint: i64) -> PResult<i64> {
    let mut probe = [0u8; 0x28];
    if hint >= 0 && hint.wrapping_add(BLOCK_SIZE) <= length && probe_is_superblock(mount, hint, &mut probe)? {
        return Ok(hint);
    }
    let mut offset: i64 = 0;
    while offset + BLOCK_SIZE <= length {
        if probe_is_superblock(mount, offset, &mut probe)? {
            return Ok(offset);
        }
        offset += BLOCK_SIZE;
    }
    Err(Error::invalid_data("No supported inner PFSv2 superblock was found in the reconstructed mount."))
}

fn probe_is_superblock(mount: &mut dyn ReadStream, offset: i64, probe: &mut [u8; 0x28]) -> PResult<bool> {
    mount.set_position(offset)?;
    let mut read = 0;
    while read < probe.len() {
        let n = mount.read(&mut probe[read..])?;
        if n == 0 {
            return Ok(false);
        }
        read += n;
    }
    Ok(is_superblock(probe))
}

/// Version 2, the PFS magic, and 64 KiB blocks.
fn is_superblock(header: &[u8]) -> bool {
    read_i64_le(header, 0) == 2
        && read_i64_le(header, 8) == SUPERBLOCK_MAGIC
        && i64::from(read_u32_le(header, 0x20)) == BLOCK_SIZE
}

/// One directory record: the child's inode, the dirent type and the name. `None` ends the directory (the writer
/// zero-pads each 64 KiB directory block).
struct DirentRecord {
    child: u32,
    kind: i32,
    name: String,
    record_length: i32,
}

fn read_dirent(data: &[u8], offset: i32) -> PResult<Option<DirentRecord>> {
    let at = offset as usize;
    let child = read_u32_le(data, at);
    let kind = read_i32_le(data, at + 4);
    let name_length = read_i32_le(data, at + 8);
    let record_length = read_i32_le(data, at + 12);
    if record_length == 0 {
        return Ok(None);
    }
    if record_length < 16
        || record_length > data.len() as i32 - offset
        || name_length < 0
        || name_length > record_length - 16
    {
        return Err(Error::invalid_data("Inner PFS directory record is malformed."));
    }
    let name = ascii_get_string(&data[at + 16..at + 16 + name_length as usize]);
    Ok(Some(DirentRecord { child, kind, name, record_length }))
}

/// Reads one directory's records: the files go straight into `result`, the subdirectories are returned so that the
/// caller lists them after the files.
///
/// Native order is files-first, then subdirectories, at each level, so sibling files always precede a subdirectory's
/// contents.
fn read_directory_records(
    data: &[u8],
    inodes: &[Inode],
    prefix: &str,
    result: &mut Vec<Entry>,
) -> PResult<Vec<(u32, String)>> {
    let mut pending: Vec<(u32, String)> = Vec::new();
    let mut offset: i32 = 0;
    while i64::from(offset) + 16 <= data.len() as i64 {
        let Some(record) = read_dirent(data, offset)? else {
            break;
        };
        offset += record.record_length;
        if record.name == "." || record.name == ".." {
            continue;
        }
        if record.name.is_empty() || record.name.contains('/') || record.child as usize >= inodes.len() {
            return Err(Error::invalid_data("Inner PFS directory contains an invalid name or inode."));
        }
        let path = format!("{prefix}/{}", record.name);
        let node = &inodes[record.child as usize];
        let directory = record.kind == 3;
        if directory != node.is_directory {
            return Err(Error::invalid_data("Inner PFS dirent type disagrees with its inode."));
        }
        if directory {
            pending.push((record.child, path));
        } else {
            result.push(Entry {
                path,
                is_directory: false,
                logical_offset: node.logical_offset()?,
                size: node.size,
                inode: record.child,
            });
        }
    }
    Ok(pending)
}

fn enter_directory(inodes: &[Inode], inode_index: u32, active: &mut HashSet<u32>) -> PResult<Inode> {
    if inode_index as usize >= inodes.len() {
        return Err(Error::invalid_data("Inner PFS directory references an invalid inode."));
    }
    if !active.insert(inode_index) {
        return Err(Error::invalid_data("Inner PFS directory graph contains a cycle."));
    }
    let dir = inodes[inode_index as usize];
    if !dir.is_directory {
        return Err(Error::invalid_data("Inner PFS directory entry points to a regular inode."));
    }
    Ok(dir)
}

fn walk_directory_in_stream(
    mount: &mut dyn ReadStream,
    mount_length: i64,
    inodes: &[Inode],
    inode_index: u32,
    prefix: &str,
    result: &mut Vec<Entry>,
    active: &mut HashSet<u32>,
) -> PResult<()> {
    let dir = enter_directory(inodes, inode_index, active)?;
    let dir_offset = dir.logical_offset()?;
    if dir_offset < 0 || dir.size < 0 || dir_offset > mount_length || dir.size > mount_length - dir_offset {
        return Err(Error::invalid_data("Inner PFS directory bytes lie outside the reconstructed mount."));
    }
    if dir.size > i64::from(i32::MAX) {
        return Err(Error::invalid_data("Inner PFS directory is too large to enumerate."));
    }
    let mut data = vec![0u8; dir.size as usize];
    mount.set_position(dir_offset)?;
    mount.read_exactly(&mut data)?;

    let pending = read_directory_records(&data, inodes, prefix, result)?;
    for (child, path) in pending {
        let node = &inodes[child as usize];
        result.push(Entry {
            path: path.clone(),
            is_directory: true,
            logical_offset: node.logical_offset()?,
            size: node.size,
            inode: child,
        });
        walk_directory_in_stream(mount, mount_length, inodes, child, &path, result, active)?;
    }
    active.remove(&inode_index);
    Ok(())
}

fn read_int64(stream: &mut dyn ReadStream, offset: i64) -> PResult<i64> {
    let mut buffer = [0u8; 8];
    stream.set_position(offset)?;
    stream.read_exactly(&mut buffer)?;
    Ok(i64::from_le_bytes(buffer))
}

fn find_superblock(mount: &[u8]) -> PResult<i32> {
    let length = mount.len() as i64;
    // An `int` cursor, as in the original: past 2 GiB it wraps and the next read fails.
    let mut offset: i32 = 0;
    while i64::from(offset.wrapping_add(BLOCK_SIZE as i32)) <= length {
        if is_superblock(slice(mount, i64::from(offset), 0x28)?) {
            return Ok(offset);
        }
        offset = offset.wrapping_add(BLOCK_SIZE as i32);
    }
    Err(Error::invalid_data("No supported inner PFSv2 superblock was found in the reconstructed mount."))
}

fn walk_directory(
    mount: &[u8],
    inodes: &[Inode],
    inode_index: u32,
    prefix: &str,
    result: &mut Vec<Entry>,
    active: &mut HashSet<u32>,
) -> PResult<()> {
    let dir = enter_directory(inodes, inode_index, active)?;
    let length = mount.len() as i64;
    let dir_offset = dir.logical_offset()?;
    if dir_offset > length || dir.size > length - dir_offset {
        return Err(Error::invalid_data("Inner PFS directory bytes lie outside the reconstructed mount."));
    }

    let data = slice(mount, i64::from(checked_i32(dir_offset)?), i64::from(checked_i32(dir.size)?))?;
    let pending = read_directory_records(data, inodes, prefix, result)?;
    for (child, path) in pending {
        let node = &inodes[child as usize];
        result.push(Entry {
            path: path.clone(),
            is_directory: true,
            logical_offset: node.logical_offset()?,
            size: node.size,
            inode: child,
        });
        walk_directory(mount, inodes, child, &path, result, active)?;
    }
    active.remove(&inode_index);
    Ok(())
}

fn read_inode(source: &[u8]) -> Inode {
    Inode {
        is_directory: matches!(read_u16_le(source, 0), 0x416D | 0x4168),
        size: read_i64_le(source, 8),
        offset: read_u64_le(source, 0x60),
    }
}

fn inode_block_count(inode_count: i32) -> i64 {
    (i64::from(inode_count) + INODES_PER_BLOCK - 1) / INODES_PER_BLOCK
}

fn inode_offset(superblock: i32, index: i32) -> PResult<i32> {
    checked_i32(
        i64::from(superblock)
            + BLOCK_SIZE
            + (i64::from(index) / INODES_PER_BLOCK) * BLOCK_SIZE
            + (i64::from(index) % INODES_PER_BLOCK) * INODE_SIZE,
    )
}

/// Handles packages whose 64-bit inode `DataOffset` was truncated to 32 bits. Every directory's content lives in the
/// metadata region that follows the inode table, so once that region starts above 4 GiB a directory offset below it
/// means the high dword was zeroed (a known generator bug). By default this fails with a clear diagnostic; when
/// `repair` is set the high dword is reconstructed from the metadata region's 4 GiB window so the tree can be listed.
/// Repair recovers directory offsets only: file `DataOffset` values in the data region may still be truncated, so it
/// is not safe to extract from a repaired mount.
///
/// Returns `true` when at least one directory offset was reconstructed.
fn repair_or_throw_truncated(
    inodes: &mut [Inode],
    superblock: i64,
    inode_block_count: i32,
    mount_length: i64,
    repair: bool,
) -> PResult<bool> {
    let metadata_start = superblock + (1 + i64::from(inode_block_count)) * BLOCK_SIZE;
    if metadata_start <= i64::from(u32::MAX) {
        return Ok(false);
    }
    let high = metadata_start as u64 & 0xFFFF_FFFF_0000_0000;
    let mut repaired = false;
    for (i, inode) in inodes.iter_mut().enumerate() {
        if !inode.is_directory {
            continue;
        }
        let offset = inode.offset;
        if offset >= metadata_start as u64 {
            continue;
        }
        if !repair {
            return Err(Error::invalid_data(format!(
                "Inner PFS inode {i} DataOffset 0x{offset:X} lies below the inner metadata region \
                 0x{metadata_start:X}: the inode's 64-bit offset was truncated to 32 bits (offsets \
                 >= 4 GiB are lost). This package was produced by a generator with a 64-bit inode \
                 offset-write bug. Re-run img_file_list with --repair-offsets to reconstruct the \
                 directory offsets for listing."
            )));
        }
        let reconstructed = high | (offset & 0xFFFF_FFFF);
        if reconstructed < metadata_start as u64 || reconstructed >= mount_length as u64 {
            return Err(Error::invalid_data(format!(
                "Inner PFS inode {i} DataOffset 0x{offset:X} cannot be repaired: the reconstructed \
                 offset 0x{reconstructed:X} lies outside the inner metadata region."
            )));
        }
        inode.offset = reconstructed;
        repaired = true;
    }
    Ok(repaired)
}

fn checked_int(value: i64, label: &str) -> PResult<i32> {
    if !(0..=i64::from(i32::MAX)).contains(&value) {
        return Err(Error::invalid_data(format!("Inner PFS {label} is invalid.")));
    }
    Ok(value as i32)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::dotnet::MemoryStream;

    const MODE_DIR: u16 = 0x416D;
    const MODE_FILE: u16 = 0x816D;

    fn put_inode(mount: &mut [u8], index: usize, mode: u16, size: i64, offset: u64) {
        let at = 0x10000 + index * INODE_SIZE as usize;
        mount[at..at + 2].copy_from_slice(&mode.to_le_bytes());
        mount[at + 8..at + 16].copy_from_slice(&size.to_le_bytes());
        mount[at + 0x60..at + 0x68].copy_from_slice(&offset.to_le_bytes());
    }

    fn dirent(child: u32, kind: i32, name: &str) -> Vec<u8> {
        let record_length = (16 + name.len() + 1 + 7) & !7;
        let mut record = vec![0u8; record_length];
        record[..4].copy_from_slice(&child.to_le_bytes());
        record[4..8].copy_from_slice(&kind.to_le_bytes());
        record[8..12].copy_from_slice(&(name.len() as i32).to_le_bytes());
        record[12..16].copy_from_slice(&(record_length as i32).to_le_bytes());
        record[16..16 + name.len()].copy_from_slice(name.as_bytes());
        record
    }

    /// A small inner PFSv2 image: the root holds `uroot`, which holds `b.bin`, the folder `sub` (with `c.bin`) and
    /// `a.bin`, in that record order.
    pub(crate) fn sample_mount() -> Vec<u8> {
        let mut mount = vec![0u8; 0x60000];
        mount[0..8].copy_from_slice(&2i64.to_le_bytes());
        mount[8..16].copy_from_slice(&SUPERBLOCK_MAGIC.to_le_bytes());
        mount[0x20..0x24].copy_from_slice(&0x10000u32.to_le_bytes());
        mount[0x30..0x38].copy_from_slice(&6i64.to_le_bytes());

        let root: Vec<u8> = [dirent(0, 4, "."), dirent(0, 5, ".."), dirent(1, 3, "uroot")].concat();
        let uroot: Vec<u8> = [
            dirent(1, 4, "."),
            dirent(0, 5, ".."),
            dirent(2, 2, "b.bin"),
            dirent(3, 3, "sub"),
            dirent(4, 2, "a.bin"),
        ]
        .concat();
        let sub: Vec<u8> = [dirent(3, 4, "."), dirent(1, 5, ".."), dirent(5, 2, "c.bin")].concat();
        mount[0x20000..0x20000 + root.len()].copy_from_slice(&root);
        mount[0x30000..0x30000 + uroot.len()].copy_from_slice(&uroot);
        mount[0x40000..0x40000 + sub.len()].copy_from_slice(&sub);
        mount[0x50000..0x50005].copy_from_slice(b"BBBBB");
        mount[0x50010..0x50013].copy_from_slice(b"AAA");
        mount[0x50020..0x50022].copy_from_slice(b"CC");

        put_inode(&mut mount, 0, MODE_DIR, 0x10000, 0x20000);
        put_inode(&mut mount, 1, MODE_DIR, 0x10000, 0x30000);
        put_inode(&mut mount, 2, MODE_FILE, 5, 0x50000);
        put_inode(&mut mount, 3, MODE_DIR, 0x10000, 0x40000);
        put_inode(&mut mount, 4, MODE_FILE, 3, 0x50010);
        put_inode(&mut mount, 5, MODE_FILE, 2, 0x50020);
        mount
    }

    fn paths(entries: &[Entry]) -> Vec<(&str, bool, i64, i64)> {
        entries.iter().map(|e| (e.path.as_str(), e.is_directory, e.logical_offset, e.size)).collect()
    }

    #[test]
    fn lists_files_before_subdirectories_at_each_level() {
        let mount = sample_mount();
        let entries = enumerate(&mount, false).unwrap();
        assert_eq!(
            paths(&entries),
            vec![
                ("/uroot", true, 0x30000, 0x10000),
                ("/uroot/b.bin", false, 0x50000, 5),
                ("/uroot/a.bin", false, 0x50010, 3),
                ("/uroot/sub", true, 0x40000, 0x10000),
                ("/uroot/sub/c.bin", false, 0x50020, 2),
            ]
        );
    }

    #[test]
    fn the_stream_reader_lists_the_same_tree_with_and_without_a_hint() {
        let mount = sample_mount();
        let expected = enumerate(&mount, false).unwrap();
        for hint in [-1, 0, 0x10000, 0x7FFF_0000] {
            let mut stream = MemoryStream::borrowed(&mount);
            assert_eq!(enumerate_stream(&mut stream, hint, false).unwrap(), expected);
        }
    }

    #[test]
    fn a_mount_without_a_superblock_is_refused() {
        let error = enumerate(&vec![0u8; 0x20000], false).unwrap_err();
        assert_eq!(error.message, "No supported inner PFSv2 superblock was found in the reconstructed mount.");
        let mut stream = MemoryStream::owned(vec![0u8; 0x20000]);
        assert!(enumerate_stream(&mut stream, -1, false).unwrap_err().is_invalid_data());
    }

    #[test]
    fn damaged_directories_are_refused() {
        // A directory cycle: `sub` lists `uroot` as a child directory.
        let mut mount = sample_mount();
        let cycle: Vec<u8> = [dirent(3, 4, "."), dirent(1, 5, ".."), dirent(1, 3, "loop")].concat();
        mount[0x40000..0x40000 + cycle.len()].copy_from_slice(&cycle);
        assert_eq!(enumerate(&mount, false).unwrap_err().message, "Inner PFS directory graph contains a cycle.");

        // A dirent whose type disagrees with its inode.
        let mut mount = sample_mount();
        mount[0x30000 + 0x30 + 4] = 3; // b.bin's record says "directory"
        assert_eq!(
            enumerate(&mount, false).unwrap_err().message,
            "Inner PFS dirent type disagrees with its inode."
        );

        // A record longer than what is left of the directory.
        let mut mount = sample_mount();
        mount[0x20000 + 12..0x20000 + 16].copy_from_slice(&0x20000i32.to_le_bytes());
        assert_eq!(enumerate(&mount, false).unwrap_err().message, "Inner PFS directory record is malformed.");

        // An inode count the mount cannot hold.
        let mut mount = sample_mount();
        mount[0x30..0x38].copy_from_slice(&5_000_000i64.to_le_bytes());
        assert_eq!(
            enumerate(&mount, false).unwrap_err().message,
            "Inner PFS inode table is outside the reconstructed mount."
        );
    }

    #[test]
    fn truncated_directory_offsets_are_reported_or_repaired() {
        let mut inodes = vec![
            Inode { is_directory: true, size: 16, offset: 0x1_0002_0000 },
            Inode { is_directory: true, size: 16, offset: 0x0003_0000 },
            Inode { is_directory: false, size: 16, offset: 0x10 },
        ];
        // The metadata region starts above 4 GiB.
        let superblock = 0x1_0000_0000i64;
        let error = repair_or_throw_truncated(&mut inodes.clone(), superblock, 1, 0x2_0000_0000, false).unwrap_err();
        assert!(error.message.starts_with(
            "Inner PFS inode 1 DataOffset 0x30000 lies below the inner metadata region 0x100020000:"
        ));
        assert!(repair_or_throw_truncated(&mut inodes, superblock, 1, 0x2_0000_0000, true).unwrap());
        assert_eq!(inodes[1].offset, 0x1_0003_0000);
        assert_eq!(inodes[2].offset, 0x10);
        // Below 4 GiB nothing is looked at.
        assert!(!repair_or_throw_truncated(&mut inodes, 0, 1, 0x2_0000_0000, false).unwrap());
    }
}
