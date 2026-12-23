// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/OuterPfsReader.cs and the indirect-tree walk of
// Containers/ProsperoOuterPfsBuilder.cs (CollectIndirectTree).
//
//! Reader for the PS5 outer PFS image.
//!
//! The outer image uses a data-first layout of fixed 0x10000-byte blocks: file-data blocks first, then a single
//! plaintext superblock, with metadata blocks after. Every block except the superblock is AES-128-XTS encrypted. The
//! per-block sector depends on what the block is:
//!   * `pfs_image.dat` data blocks use sector = block index,
//!   * every other file/metadata block uses sector = 0x800000000000 | block index,
//!   * the superblock is plaintext.
//! The superblock carries the seed used to derive the XTS keys from the EKPFS.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::crypto::{sha3_256, AesXts};
use crate::dotnet::{
    array_copy, ascii_get_string, checked_i32, ordinal_ignore_case_key, read_i32_le, read_i64_le, read_u16_le,
    read_u32_le, slice, Error, PResult, PackageFile,
};

pub const BLOCK_SIZE: i64 = 0x10000;
pub const SUPERBLOCK_SEED_OFFSET: usize = 0x370;
pub const SUPERBLOCK_ICV_OFFSET: usize = 0x380;
pub const SUPERBLOCK_ICV_LENGTH: usize = 32;
/// The ICV is computed over the first 0x5A0 bytes with the ICV field zeroed.
pub const SUPERBLOCK_ICV_REGION_LENGTH: usize = 0x5A0;
/// Little-endian i64 at offset 0x08.
const SUPERBLOCK_MAGIC: i64 = 20130315;
const SIGNED_SECTOR_FLAG: u64 = 0x8000_0000_0000;

/// Seed marker written by community / plain builds that store the outer PFS unencrypted (no AES-XTS and no
/// authentication). When the superblock seed holds this value every block is read verbatim instead of being
/// XTS-decrypted.
const PLAIN_NO_AUTH_SEED: &[u8; 16] = b"PPRPLAIN-NOAUTH!";

// S32 inode layout.
const S32_INODE_SIZE: i32 = 0x2C8;
/// 12 x BlockSig32 (32 sig + 4 block), stride 36.
const S32_DIRECT_BLOCK_OFFSET: usize = 0x64;
/// 5 x BlockSig32, stride 36.
const S32_INDIRECT_BLOCK_OFFSET: usize = 0x214;
/// 32-byte sig + 4-byte block index.
const BLOCK_SIG32_STRIDE: usize = 36;
/// The block index sits after the 32-byte sig.
const BLOCK_INDEX_OFFSET_IN_SIG: usize = 32;
/// The superblock inode-sig is always S64.
const INODE_SIG_SIZE: usize = 0x310;
/// 5 x BlockSig64 (32 sig + 8 block), stride 40.
const INODE_SIG_INDIRECT_OFFSET: usize = 0x244;

/// Size in bytes of one indirect-tree entry (32-byte digest + 4-byte block index).
pub const TREE_ENTRY_SIZE: usize = BLOCK_SIG32_STRIDE;
/// Number of entries a single 64 KiB indirect block holds.
pub const TREE_ENTRIES_PER_BLOCK: usize = BLOCK_SIZE as usize / BLOCK_SIG32_STRIDE;
/// Number of indirect levels an inode can address (`ib[0..5]`).
pub const TREE_LEVEL_COUNT: i32 = 5;

/// An outer-PFS file entry with its resolved block list and classification.
#[derive(Debug, Clone)]
pub struct OuterFile {
    pub name: String,
    pub size: i64,
    #[allow(dead_code)] // part of the outer file's description; nothing in the helper reads it
    pub size_compressed: i64,
    pub block_indexes: Vec<i32>,
    pub signed: bool,
}

struct S32Inode {
    mode: u16,
    size: i64,
    size_compressed: i64,
    blocks: u32,
    direct_blocks: [i32; 12],
    indirect_blocks: [i32; 5],
}

struct OuterDirent {
    inode: u32,
    name: String,
}

pub struct OuterPfsReader {
    stream: Rc<RefCell<PackageFile>>,
    pfs_offset: i64,
    pub superblock_index: i32,
    pub block_count: i32,
    pub seed: Vec<u8>,
    pub superblock: Vec<u8>,
    /// True when the outer PFS is stored unencrypted (community `PPRPLAIN-NOAUTH!` layout).
    pub is_plain_no_auth: bool,
}

impl OuterPfsReader {
    fn new(
        stream: Rc<RefCell<PackageFile>>,
        pfs_offset: i64,
        pfs_size: i64,
        superblock_index: i32,
        superblock: Vec<u8>,
        seed: Vec<u8>,
    ) -> Self {
        let is_plain_no_auth = seed.as_slice() == PLAIN_NO_AUTH_SEED;
        Self {
            stream,
            pfs_offset,
            superblock_index,
            // `(int)(pfsSize / BlockSize)`
            block_count: (pfs_size / BLOCK_SIZE) as i32,
            seed,
            superblock,
            is_plain_no_auth,
        }
    }

    /// Locate the plaintext superblock within the outer PFS image and read the seed. The superblock is identified by
    /// the little-endian i64 value 20130315 at offset 0x08.
    ///
    /// `superblock_index_hint` is the block index of the plaintext superblock when the caller can derive it from the
    /// FIH header (-1 otherwise). Supplying it avoids the full linear scan (and read) of a multi-GB outer image. The
    /// hint is validated against the magic; when it is wrong or absent the reader falls back to the full scan.
    pub fn open(
        stream: Rc<RefCell<PackageFile>>,
        pfs_offset: i64,
        pfs_size: i64,
        superblock_index_hint: i32,
    ) -> PResult<Self> {
        if pfs_offset < 0 || pfs_size < BLOCK_SIZE {
            return Err(Error::argument_out_of_range_message(
                "pfsSize",
                "PFS region is too small to contain a superblock.",
            ));
        }

        let block_count = (pfs_size / BLOCK_SIZE) as i32;
        let mut block = vec![0u8; BLOCK_SIZE as usize];
        if superblock_index_hint >= 0 && superblock_index_hint < block_count {
            read_block_raw(&stream, pfs_offset, superblock_index_hint, &mut block)?;
            if read_i64_le(&block, 0x08) == SUPERBLOCK_MAGIC {
                let seed = block[SUPERBLOCK_SEED_OFFSET..SUPERBLOCK_SEED_OFFSET + 16].to_vec();
                return Ok(Self::new(stream, pfs_offset, pfs_size, superblock_index_hint, block, seed));
            }
        }
        for i in 0..block_count {
            read_block_raw(&stream, pfs_offset, i, &mut block)?;
            if read_i64_le(&block, 0x08) == SUPERBLOCK_MAGIC {
                let seed = block[SUPERBLOCK_SEED_OFFSET..SUPERBLOCK_SEED_OFFSET + 16].to_vec();
                return Ok(Self::new(stream, pfs_offset, pfs_size, i, block, seed));
            }
        }
        Err(Error::invalid_data("No plaintext PFS superblock found in the outer image."))
    }

    /// Read and decrypt a single block with an explicit classification. `signed` selects the XTS sector: `false`
    /// uses the plain block index (for `pfs_image.dat` data blocks), `true` uses 0x800000000000 | block index (for
    /// all metadata and the naps file). The superblock is always returned plaintext.
    pub fn read_block(&self, xts: &AesXts, block_index: i32, signed: bool) -> PResult<Vec<u8>> {
        if block_index < 0 || block_index >= self.block_count {
            return Err(Error::argument_out_of_range_param("blockIndex"));
        }

        let mut raw = vec![0u8; BLOCK_SIZE as usize];
        read_block_raw(&self.stream, self.pfs_offset, block_index, &mut raw)?;

        if block_index == self.superblock_index {
            return Ok(raw); // the superblock is plaintext
        }

        // Community / plain builds store the whole outer PFS unencrypted; the superblock seed is the literal
        // PPRPLAIN-NOAUTH! marker, so no XTS key derivation or decryption applies.
        if self.is_plain_no_auth {
            return Ok(raw);
        }

        let index = u64::from(block_index as u32);
        let sector = if signed { index | SIGNED_SECTOR_FLAG } else { index };
        xts.decrypt(&raw, sector)
    }

    /// Byte span of the contiguous `pfs_image.dat` data region (blocks 0 .. before the superblock). May exceed 2 GiB
    /// for multi-GB packages; callers must stream.
    pub fn inner_image_length(&self) -> i64 {
        i64::from((self.superblock_index - 1).max(0)) * BLOCK_SIZE
    }

    /// Decrypt and return the contiguous `pfs_image.dat` data region (blocks 0 .. next-signed-block - 1) using the
    /// data-sector classification (sector = block index). The file's on-disk extent runs from block 0 up to the start
    /// of the next outer file (the naps, which is signed); its inode size is the inner mount's logical size and does
    /// NOT bound the on-disk span.
    pub fn read_inner_image(&self, xts: &AesXts) -> PResult<Vec<u8>> {
        let data_blocks = (self.superblock_index - 1).max(0);
        let total = i64::from(data_blocks) * BLOCK_SIZE;
        if total > i64::from(i32::MAX) {
            return Err(Error::invalid_data(format!(
                "pfs_image.dat ({total} bytes) exceeds the in-memory reader limit; use the file-backed reader."
            )));
        }
        let mut image = Vec::with_capacity(total as usize);
        for i in 0..data_blocks {
            let plaintext = self.read_block(xts, i, false)?;
            image.extend_from_slice(&plaintext);
        }
        Ok(image)
    }

    /// Decrypt and return an arbitrary byte range of `pfs_image.dat` in 64 KiB block-sized reads, so multi-GB images
    /// can be consumed without materializing the whole span.
    pub fn read_inner_image_region(&self, xts: &AesXts, offset: i64, length: i32) -> PResult<Vec<u8>> {
        if offset < 0 || length < 0 || offset.wrapping_add(i64::from(length)) > self.inner_image_length() {
            return Err(Error::invalid_data(format!(
                "Inner-image region 0x{offset:X}+0x{length:X} is outside pfs_image.dat."
            )));
        }
        if length == 0 {
            return Ok(Vec::new());
        }

        let first_block = checked_i32(offset / BLOCK_SIZE)?;
        let last_block = checked_i32((offset + i64::from(length) - 1) / BLOCK_SIZE)?;
        let mut result = vec![0u8; length as usize];
        let mut destination: i32 = 0;
        for block_index in first_block..=last_block {
            let plaintext = self.read_block(xts, block_index, false)?;
            let start_in_block =
                if block_index == first_block { (offset - i64::from(block_index) * BLOCK_SIZE) as i32 } else { 0 };
            let take = (BLOCK_SIZE - i64::from(start_in_block)).min(i64::from(length - destination)) as i32;
            array_copy(
                &plaintext,
                i64::from(start_in_block),
                &mut result,
                i64::from(destination),
                i64::from(take),
            )?;
            destination += take;
        }
        Ok(result)
    }

    /// Verify the superblock ICV: SHA3-256 of the first 0x5A0 bytes of the superblock with the 32-byte ICV field (at
    /// 0x380) zeroed. Returns true when it matches the stored ICV.
    pub fn verify_superblock_icv(&self) -> bool {
        // A plain/no-auth outer PFS carries no authentication tag, so there is nothing to verify.
        if self.is_plain_no_auth {
            return true;
        }
        let mut region = self.superblock[..SUPERBLOCK_ICV_REGION_LENGTH].to_vec();
        region[SUPERBLOCK_ICV_OFFSET..SUPERBLOCK_ICV_OFFSET + SUPERBLOCK_ICV_LENGTH].fill(0);
        let computed = sha3_256(&region);
        self.superblock[SUPERBLOCK_ICV_OFFSET..SUPERBLOCK_ICV_OFFSET + SUPERBLOCK_ICV_LENGTH] == computed
    }

    // ---- outer PFS inode-table walker (S32 inodes) ----

    /// Walk the outer PFS inode/directory tree (all signed metadata) and return a lookup (names compared ignoring
    /// case) of the `pfs_image.dat` and `naps_pkg_layout.dat` files with their resolved block lists and per-block
    /// classification. `pfs_image.dat` blocks are data (plain sector), naps and all metadata blocks are signed
    /// (0x800000000000 | index).
    pub fn enumerate_outer_files(&self, xts: &AesXts) -> PResult<HashMap<Vec<u16>, OuterFile>> {
        let inodes = self.read_inode_table(xts)?;
        let uroot = self.read_directory(xts, inodes.get(2).ok_or_else(Error::index_out_of_range)?)?;

        let mut result: HashMap<Vec<u16>, OuterFile> = HashMap::new();
        for de in &uroot {
            if de.name == "." || de.name == ".." {
                continue;
            }
            // `inodes[(int)de.Inode]`
            let inode = usize::try_from(de.inode as i32)
                .ok()
                .and_then(|index| inodes.get(index))
                .ok_or_else(Error::index_out_of_range)?;
            let signed = !crate::dotnet::equals_ordinal_ignore_case(&de.name, "pfs_image.dat");
            let file = OuterFile {
                name: de.name.clone(),
                size: inode.size,
                size_compressed: inode.size_compressed,
                block_indexes: self.resolve_blocks(xts, inode)?,
                signed,
            };
            result.insert(ordinal_ignore_case_key(&de.name), file);
        }
        Ok(result)
    }

    /// Read `naps_pkg_layout.dat` from the outer PFS (signed blocks).
    pub fn read_naps(&self, xts: &AesXts) -> PResult<Vec<u8>> {
        let files = self.enumerate_outer_files(xts)?;
        let Some(naps) = files.get(&ordinal_ignore_case_key("naps_pkg_layout.dat")) else {
            return Err(Error::invalid_data("Outer PFS uroot is missing naps_pkg_layout.dat."));
        };
        self.read_file_bytes(xts, naps)
    }

    /// Parse the S32 inode table (signed metadata) from the outer PFS.
    fn read_inode_table(&self, xts: &AesXts) -> PResult<Vec<S32Inode>> {
        // The superblock inode-sig is always S64; its 5 indirect blocks precede the inode table, so the table starts
        // at superblock + 1 + (nonzero indirect blocks).
        let sig = &self.superblock[0x50..0x50 + INODE_SIG_SIZE];
        let mut indirect_count: i32 = 0;
        for i in 0..5 {
            let block = read_i64_le(sig, INODE_SIG_INDIRECT_OFFSET + i * 40 + 8);
            if block > 0 {
                indirect_count += 1;
            }
        }

        let dinode_count = checked_i32(read_i64_le(&self.superblock, 0x30))?;
        let dinode_block_count = checked_i32(read_i64_le(&self.superblock, 0x40))?;
        let dinode_start = self.superblock_index.wrapping_add(1).wrapping_add(indirect_count);

        // `new byte[dinodeBlockCount * (int)BlockSize]`: an `int` product.
        let table_size = dinode_block_count.wrapping_mul(BLOCK_SIZE as i32);
        if table_size < 0 {
            return Err(Error::overflow());
        }
        // PORT-NOTE: the C# allocates the whole table before reading the first block. The table here grows as the
        // blocks arrive, so a damaged count fails on the first block that is not there (the same failure) instead
        // of first asking the system for up to 2 GiB.
        let mut inode_table: Vec<u8> = Vec::new();
        for b in 0..dinode_block_count {
            let plain = self.read_block(xts, dinode_start.wrapping_add(b), true)?;
            // `plain.CopyTo(inodeTable, b * (int)BlockSize)`
            let at = i64::from(b.wrapping_mul(BLOCK_SIZE as i32));
            if at < 0 || at + plain.len() as i64 > i64::from(table_size) {
                return Err(Error::argument(
                    "Destination array was not long enough. Check the destination index, length, and the array's lower bounds.",
                    "destinationArray",
                ));
            }
            if inode_table.len() < at as usize + plain.len() {
                inode_table.resize(at as usize + plain.len(), 0);
            }
            inode_table[at as usize..at as usize + plain.len()].copy_from_slice(&plain);
        }
        inode_table.resize(table_size as usize, 0);

        if dinode_count < 0 {
            return Err(Error::overflow()); // `new S32Inode[negative]`
        }
        let mut inodes: Vec<S32Inode> = Vec::new();
        for i in 0..dinode_count {
            let e = slice(&inode_table, i64::from(i.wrapping_mul(S32_INODE_SIZE)), i64::from(S32_INODE_SIZE))?;
            inodes.push(S32Inode {
                mode: read_u16_le(e, 0),
                size: read_i64_le(e, 8),
                size_compressed: read_i64_le(e, 16),
                blocks: read_u32_le(e, 0x60),
                direct_blocks: read_block_sigs32(&e[S32_DIRECT_BLOCK_OFFSET..S32_DIRECT_BLOCK_OFFSET + 12 * BLOCK_SIG32_STRIDE]),
                indirect_blocks: read_block_sigs32(
                    &e[S32_INDIRECT_BLOCK_OFFSET..S32_INDIRECT_BLOCK_OFFSET + 5 * BLOCK_SIG32_STRIDE],
                ),
            });
        }
        // A wrong passcode decrypts the signed inode table to garbage. Detect an implausible uroot inode (index 2)
        // here so callers get a passcode-oriented message instead of a low-level block-resolution failure further
        // down.
        if inodes.len() <= 2 {
            return Err(Error::invalid_data("The outer PFS inode table is missing its uroot inode."));
        }
        let uroot = &inodes[2];
        if (uroot.mode & 0xF000) != 0x4000
            || uroot.size <= 0
            || uroot.size > i64::from(self.block_count) * BLOCK_SIZE
            || uroot.blocks == 0
            || uroot.blocks > self.block_count as u32
        {
            return Err(Error::invalid_data(
                "The outer PFS inode table did not yield a valid uroot directory: the passcode is wrong, \
                 the outer-PFS layout is unsupported, or the package is corrupt.",
            ));
        }

        Ok(inodes)
    }

    /// Read a directory inode's dirent stream (signed blocks).
    fn read_directory(&self, xts: &AesXts, inode: &S32Inode) -> PResult<Vec<OuterDirent>> {
        let data = self.read_file_bytes_of_inode(xts, inode, true)?;
        let length = inode.size.min(data.len() as i64) as i32;
        let mut entries = Vec::new();
        let mut pos: i32 = 0;
        while pos.wrapping_add(16) <= length {
            let de = slice(&data, i64::from(pos), 16)?;
            let ino = read_u32_le(de, 0);
            let namelen = read_u32_le(de, 8);
            let entsize = read_u32_le(de, 12);
            // `pos + (int)entsize`
            if entsize < 16 || pos.wrapping_add(entsize as i32) > length {
                break;
            }
            // `Encoding.ASCII.GetString(data, pos + 16, (int)namelen)`
            let name_start = pos.wrapping_add(16);
            let name_length = namelen as i32;
            if name_start < 0 {
                return Err(Error::argument_out_of_range_message("byteIndex", "Non-negative number required."));
            }
            if name_length < 0 {
                return Err(Error::argument_out_of_range_message("byteCount", "Non-negative number required."));
            }
            if data.len() as i64 - i64::from(name_start) < i64::from(name_length) {
                return Err(Error::argument_out_of_range_message(
                    "bytes",
                    "Index and count must refer to a location within the buffer.",
                ));
            }
            let name = ascii_get_string(&data[name_start as usize..(name_start + name_length) as usize]);
            entries.push(OuterDirent { inode: ino, name });
            pos = pos.wrapping_add(entsize as i32);
        }
        Ok(entries)
    }

    /// Resolve a file's block index list (12 direct + the 5 inode indirect trees) without reading the payload. Each
    /// `ib[b]` is the root of a depth `b+1` tree; leaves hold {32-byte digest, int32 data-block index} entries and
    /// higher nodes hold child-block indices. The tree blocks themselves are always signed metadata, independent of
    /// the file's data classification.
    fn resolve_blocks(&self, xts: &AesXts, inode: &S32Inode) -> PResult<Vec<i32>> {
        if inode.blocks > self.block_count.max(0) as u32 {
            return Err(Error::invalid_data(format!(
                "Outer inode declares {} blocks, more than the image's {} blocks: \
                 the passcode is wrong, the outer-PFS layout is unsupported, or the package is corrupt.",
                inode.blocks, self.block_count
            )));
        }
        let blocks = inode.blocks as i32;
        if blocks < 0 {
            return Err(Error::invalid_data("Inode block count is negative."));
        }

        let mut result: Vec<i32> = Vec::new();
        for i in 0..12 {
            if result.len() as i32 >= blocks {
                break;
            }
            result.push(inode.direct_blocks[i]);
        }

        for level in 0..5usize {
            if result.len() as i32 >= blocks {
                break;
            }
            let root = inode.indirect_blocks[level];
            if root <= 0 {
                continue;
            }
            let read_block = |block_index: i64| -> PResult<Vec<u8>> {
                if block_index < 0 || block_index >= i64::from(self.block_count) {
                    return Err(Error::invalid_data(
                        "An outer inode references an out-of-range metadata block: the passcode is wrong, \
                         the outer-PFS layout is unsupported, or the package is corrupt.",
                    ));
                }
                self.read_block(xts, block_index as i32, true)
            };
            collect_indirect_tree(i64::from(root), level as i32 + 1, blocks, &read_block, &mut result)?;
        }

        if (result.len() as i32) < blocks {
            return Err(Error::invalid_data(format!(
                "Outer inode resolves {} blocks but declares {}; the indirect tree is incomplete.",
                result.len(),
                blocks
            )));
        }
        Ok(result)
    }

    /// Read a file's payload, bounded to its stored size (inode Size).
    fn read_file_bytes(&self, xts: &AesXts, file: &OuterFile) -> PResult<Vec<u8>> {
        let block_indexes = &file.block_indexes;
        let total = file.size.min(block_indexes.len() as i64 * BLOCK_SIZE);
        if total > i64::from(i32::MAX) {
            return Err(Error::invalid_data(format!(
                "File '{}' is too large to read into memory ({} bytes).",
                file.name, total
            )));
        }
        if total < 0 {
            return Err(Error::overflow()); // `new byte[negative]`
        }

        let mut result = vec![0u8; total as usize];
        let mut written: i64 = 0;
        for &block_index in block_indexes {
            let plain = self.read_block(xts, block_index, file.signed)?;
            let take = (plain.len() as i64).min(total - written);
            if take <= 0 {
                break;
            }
            result[written as usize..(written + take) as usize].copy_from_slice(&plain[..take as usize]);
            written += take;
        }
        Ok(result)
    }

    /// Read a file's payload from an inode, bounded to its stored size.
    fn read_file_bytes_of_inode(&self, xts: &AesXts, inode: &S32Inode, signed: bool) -> PResult<Vec<u8>> {
        let block_indexes = self.resolve_blocks(xts, inode)?;
        let file = OuterFile {
            name: String::new(),
            size: inode.size,
            size_compressed: inode.size_compressed,
            block_indexes,
            signed,
        };
        self.read_file_bytes(xts, &file)
    }
}

fn read_block_sigs32<const N: usize>(region: &[u8]) -> [i32; N] {
    let mut result = [0i32; N];
    for (i, slot) in result.iter_mut().enumerate() {
        *slot = read_i32_le(region, i * BLOCK_SIG32_STRIDE + BLOCK_INDEX_OFFSET_IN_SIG);
    }
    result
}

fn read_block_raw(stream: &Rc<RefCell<PackageFile>>, pfs_offset: i64, block_index: i32, buffer: &mut [u8]) -> PResult<()> {
    let position = pfs_offset.wrapping_add(i64::from(block_index) * BLOCK_SIZE);
    stream.borrow_mut().read_exactly_at(position, &mut buffer[..BLOCK_SIZE as usize])
}

/// Walks one inode indirect tree and appends its data-block indices in order, stopping once `max_entries` entries
/// have been collected (so partial leaves and internal nodes never contribute trailing zero entries). `read_block`
/// must return the full 64 KiB plaintext block for a block index.
pub fn collect_indirect_tree(
    root_block: i64,
    depth: i32,
    max_entries: i32,
    read_block: &dyn Fn(i64) -> PResult<Vec<u8>>,
    output: &mut Vec<i32>,
) -> PResult<()> {
    if !(1..=TREE_LEVEL_COUNT).contains(&depth) {
        return Err(Error::invalid_data(format!("Outer indirect tree depth {depth} is out of range.")));
    }
    if output.len() as i64 >= i64::from(max_entries) {
        return Ok(());
    }

    let block = read_block(root_block)?;
    if block.len() < TREE_ENTRIES_PER_BLOCK * TREE_ENTRY_SIZE {
        return Err(Error::invalid_data(format!("Outer indirect block {root_block} is truncated.")));
    }

    for i in 0..TREE_ENTRIES_PER_BLOCK {
        if output.len() as i64 >= i64::from(max_entries) {
            break;
        }
        let child = read_i32_le(&block, i * TREE_ENTRY_SIZE + 32);
        if depth == 1 {
            output.push(child);
        } else if child > 0 {
            collect_indirect_tree(i64::from(child), depth - 1, max_entries, read_block, output)?;
        } else {
            return Err(Error::invalid_data(format!("Outer indirect block {root_block} entry {i} has no child.")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(entries: &[i32]) -> Vec<u8> {
        let mut block = vec![0u8; BLOCK_SIZE as usize];
        for (i, value) in entries.iter().enumerate() {
            block[i * TREE_ENTRY_SIZE + 32..i * TREE_ENTRY_SIZE + 36].copy_from_slice(&value.to_le_bytes());
        }
        block
    }

    #[test]
    fn indirect_tree_collects_leaf_entries_up_to_the_limit() {
        let read = |index: i64| -> PResult<Vec<u8>> {
            match index {
                10 => Ok(leaf(&[20, 21])),
                20 => Ok(leaf(&[100, 101, 102])),
                21 => Ok(leaf(&[200, 201, 202])),
                _ => Err(Error::invalid_data("unexpected block")),
            }
        };
        let mut output = vec![1, 2];
        // Two entries are there already; the first leaf is full (1820 entries, the rest zero), so asking for five
        // takes three from it and never reaches the second leaf.
        collect_indirect_tree(10, 2, 5, &read, &mut output).unwrap();
        assert_eq!(output, vec![1, 2, 100, 101, 102]);
    }

    #[test]
    fn indirect_tree_rejects_a_missing_child_and_a_bad_depth() {
        let read = |_: i64| -> PResult<Vec<u8>> { Ok(leaf(&[])) };
        let mut output = Vec::new();
        let error = collect_indirect_tree(7, 2, 5, &read, &mut output).unwrap_err();
        assert_eq!(error.message, "Outer indirect block 7 entry 0 has no child.");
        let error = collect_indirect_tree(7, 6, 5, &read, &mut output).unwrap_err();
        assert_eq!(error.message, "Outer indirect tree depth 6 is out of range.");
        let short = |_: i64| -> PResult<Vec<u8>> { Ok(vec![0u8; 100]) };
        let error = collect_indirect_tree(7, 1, 5, &short, &mut output).unwrap_err();
        assert_eq!(error.message, "Outer indirect block 7 is truncated.");
    }

    #[test]
    fn tree_geometry_matches_the_format() {
        assert_eq!(TREE_ENTRIES_PER_BLOCK, 1820);
        assert_eq!(TREE_ENTRY_SIZE, 36);
    }
}
