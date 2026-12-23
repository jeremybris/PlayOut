// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/ProsperoNapsLayout.cs (the decoder; the helper never
// writes a layout).
//
//! Decoder for the PS5 NAPS streaming layout (`naps_pkg_layout.dat`), the sibling of the data-first inner image
//! (`pfs_image.dat`). It records, per block, how the Kraken-compressed inner image is laid out so the inner PFS
//! mount can be reconstructed.
//!
//! On-disk order (fixed strides):
//!   header (16) -> outer-block digests (8 each) -> shuffle patterns (8 each) ->
//!   fidx per-file offsets (6 each) -> u2c offsets (10 each) -> CblockInfo (9 each).
//!
//! The header packs two 64-bit words; the 9-byte CblockInfo record bit-packs a run-base marker plus either a
//! per-block field set or a run-anchor field set.

use crate::dotnet::{read_u64_le, slice, Error, PResult};

pub const HEADER_SIZE: usize = 16;
pub const OUTER_BLOCK_DIGEST_STRIDE: i32 = 8;
pub const SHUFFLE_PATTERN_STRIDE: i32 = 8;
pub const FILE_OFFSET_STRIDE: i32 = 6;
pub const U2C_STRIDE: i32 = 10;
pub const CBLOCK_INFO_STRIDE: i32 = 9;

/// Section counts of a `naps_pkg_layout.dat` structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NapsLayoutCounts {
    pub num_files: i32,
    pub compression_type: u8,
    pub num_keys: i32,
    pub num_shuffle_patterns: i32,
    pub num_u_blocks: i32,
    pub num_outer_blocks: i32,
    pub num_cblock_info: i32,
}

impl NapsLayoutCounts {
    /// Number of 10-byte u2c entries: one per group of 8 uncompressed blocks, always rounded up with a trailing group
    /// (`floor(NumUBlocks/8)+1`).
    pub fn num_u2c_entries(&self) -> i32 {
        (self.num_u_blocks + 8) >> 3
    }
}

/// Byte offset and size of one NAPS section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NapsSection {
    pub offset: i64,
    pub size: i64,
    pub stride: i32,
    pub count: i32,
}

/// Map of all NAPS sections in on-disk order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NapsSectionMap {
    pub header: NapsSection,
    pub outer_block_digest: NapsSection,
    pub shuffle_pattern: NapsSection,
    pub uncompressed_offset_start_by_file_idx: NapsSection,
    pub cblock_info_offset_by_ublock_idx_compressed: NapsSection,
    pub cblock_info: NapsSection,
    pub cblock_info_pad: i64,
    pub total_size: i64,
}

/// A 6-byte fidx entry: 40-bit LE uncompressed offset + 1 type byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NapsFileOffsetEntry {
    pub r#type: u8,
    pub uncompressed_offset_start: u64,
}

/// A 10-byte u2c entry: uint24 base index + seven per-ublock delta bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NapsU2cEntry {
    pub info_offset_9b_base: u32,
    pub delta_from_base: [u8; 7],
}

/// A 9-byte CblockInfo entry: run-base marker plus a per-block or run-anchor field set. Field units are bytes:
///   `coffset_start_mod_256k` = compressed byte offset (mod 256K);
///   `uoffset_start` = uncompressed byte offset (mod 256K);
///   `clen_even_minus1` = even-chunk compressed size - 1 (bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NapsCblockInfoEntry {
    /// Raw 9 bytes, preserved verbatim.
    pub raw: [u8; 9],
    /// True for the run-base format, false for the per-block format.
    pub is_run_base: bool,

    // Per-block fields (valid when is_run_base is false).
    pub coffset_start_mod_256k: u32,
    pub uoffset_start: u32,
    pub clen_even_minus1: u32,
    /// 3-bit even-block selector (bits 55-57).
    pub even: u8,
    /// 3-bit odd-block selector (bits 58-60).
    pub odd: u8,
    /// 6-bit KDE predictor selector (bits 61-66).
    pub kde_predictor: u8,
    /// 4-bit shuffle selector (bits 68-71, top nibble of the high byte).
    pub shuffle_idx: u8,

    // Run-anchor fields (valid when is_run_base is true).
    pub coffset_end_mod_256k: u32,
    pub tweak_idx_start: u32,
    pub key_table_idx: u8,
    pub coffset_start_256k: u32,
}

/// A fully parsed `naps_pkg_layout.dat` blob.
#[allow(dead_code)] // every section is parsed (and so checked); the decoders read only some of them back
#[derive(Debug, Clone)]
pub struct NapsLayoutDocument {
    pub counts: NapsLayoutCounts,
    pub map: NapsSectionMap,
    pub outer_block_digests: Vec<Vec<u8>>,
    pub shuffle_patterns: Vec<Vec<u8>>,
    pub file_offsets: Vec<NapsFileOffsetEntry>,
    pub cblock_info_offset_by_ublock: Vec<NapsU2cEntry>,
    pub cblock_infos: Vec<NapsCblockInfoEntry>,
    /// All-zero footer size observed when this document was parsed.
    pub trailing_zero_bytes: i32,
}

fn header_too_short() -> Error {
    Error::argument(format!("NAPS header needs {HEADER_SIZE} bytes."), "header")
}

/// Compute the absolute offset of the CblockInfo section from a raw NAPS blob, using the Sony-native layout formula.
/// The on-disk sections before CblockInfo are:
///   header (16) + outer digests (8*NumOuterBlocks) + shuffle patterns (8*NumShufflePatterns)
///   + fidx (6*(NumFiles-1) + residue) + u2c (10*(floor(NumUBlocks/8)+1)),
/// where the fidx residue is folded into the formula's constant.
pub fn compute_cblock_info_base(header: &[u8]) -> PResult<i64> {
    if header.len() < HEADER_SIZE {
        return Err(header_too_short());
    }
    let word0 = read_u64_le(header, 0);
    let word1 = read_u64_le(header, 8);

    let num_files_field = (word0 & 0xFF_FFFF) as u32; // raw, no +1 sentinel
    let field_a = ((word0 >> 28) & 0xF) as u32; // = NumShufflePatterns
    let nu = ((word0 >> 32) & 0xFF_FFFF) as u32;
    let num_outer = (word1 & 0xFF_FFFF) as u32;

    let raw = i64::from(field_a + num_outer) * 8
        + 10 * i64::from((nu + 8) >> 3)
        + 6 * i64::from(num_files_field)
        + 29;
    Ok(raw & !7) // align8
}

/// Counts-based equivalent of [`compute_cblock_info_base`].
pub fn compute_cblock_info_base_from_counts(counts: &NapsLayoutCounts) -> i64 {
    let raw = i64::from(counts.num_shuffle_patterns + counts.num_outer_blocks) * 8
        + 10 * i64::from((counts.num_u_blocks + 8) >> 3)
        + 6 * i64::from(counts.num_files - 1)
        + 29;
    raw & !7 // align8
}

/// Compute the absolute offset of the u2c section from the counts: exactly
/// `header(16) + outer(8*numOuter) + shuffle(8*numShuffle) + fidx(6*numFiles)`.
#[cfg(test)]
pub fn compute_u2c_offset(counts: &NapsLayoutCounts) -> i64 {
    i64::from(counts.num_shuffle_patterns + counts.num_outer_blocks) * 8 + 6 * i64::from(counts.num_files - 1) + 22
}

/// Decode the 16-byte header into section counts.
pub fn decode_header(header: &[u8]) -> PResult<NapsLayoutCounts> {
    if header.len() < HEADER_SIZE {
        return Err(header_too_short());
    }
    let word0 = read_u64_le(header, 0);
    let word1 = read_u64_le(header, 8);

    Ok(NapsLayoutCounts {
        num_files: (word0 & 0xFF_FFFF) as i32 + 1,
        compression_type: ((word0 >> 24) & 0x3) as u8,
        num_keys: ((word0 >> 26) & 0x3) as i32 + 1,
        num_shuffle_patterns: ((word0 >> 28) & 0xF) as i32,
        num_u_blocks: ((word0 >> 32) & 0xFF_FFFF) as i32,
        num_outer_blocks: (word1 & 0xFF_FFFF) as i32,
        num_cblock_info: ((word1 >> 24) & 0xFF_FFFF) as i32 + 2,
    })
}

/// Compute the offset/size of every section from the counts using the Sony-native section placement:
///   header (16) -> outer digests (8*NumOuterBlocks) -> shuffle (8*NumShufflePatterns)
///   -> fidx (6*NumFiles, includes sentinel) -> u2c (10*(floor(NumUBlocks/8)+1), immediately after fidx)
///   -> [alignment pad] -> CblockInfo (9*NumCblockInfo, at the align8 offset of `compute_cblock_info_base`).
pub fn section_map(counts: &NapsLayoutCounts) -> NapsSectionMap {
    let mut pos: i64 = 0;
    let header = NapsSection { offset: pos, size: HEADER_SIZE as i64, stride: HEADER_SIZE as i32, count: 1 };
    pos += header.size;

    let outer_blocks = NapsSection {
        offset: pos,
        size: i64::from(counts.num_outer_blocks) * i64::from(OUTER_BLOCK_DIGEST_STRIDE),
        stride: OUTER_BLOCK_DIGEST_STRIDE,
        count: counts.num_outer_blocks,
    };
    pos += outer_blocks.size;

    let shuffles = NapsSection {
        offset: pos,
        size: i64::from(counts.num_shuffle_patterns) * i64::from(SHUFFLE_PATTERN_STRIDE),
        stride: SHUFFLE_PATTERN_STRIDE,
        count: counts.num_shuffle_patterns,
    };
    pos += shuffles.size;

    let fidx = NapsSection {
        offset: pos,
        size: i64::from(counts.num_files) * i64::from(FILE_OFFSET_STRIDE),
        stride: FILE_OFFSET_STRIDE,
        count: counts.num_files,
    };
    pos += fidx.size;

    let u2c_count = counts.num_u2c_entries();
    let u2c = NapsSection {
        offset: pos,
        size: i64::from(u2c_count) * i64::from(U2C_STRIDE),
        stride: U2C_STRIDE,
        count: u2c_count,
    };
    pos += u2c.size;

    let cbi_base = compute_cblock_info_base_from_counts(counts);
    let cbi_pad = cbi_base - pos;
    let cbi = NapsSection {
        offset: cbi_base,
        size: i64::from(counts.num_cblock_info) * i64::from(CBLOCK_INFO_STRIDE),
        stride: CBLOCK_INFO_STRIDE,
        count: counts.num_cblock_info,
    };
    pos = cbi_base + cbi.size;

    NapsSectionMap {
        header,
        outer_block_digest: outer_blocks,
        shuffle_pattern: shuffles,
        uncompressed_offset_start_by_file_idx: fidx,
        cblock_info_offset_by_ublock_idx_compressed: u2c,
        cblock_info: cbi,
        cblock_info_pad: cbi_pad,
        total_size: pos,
    }
}

/// Decode a 6-byte fidx entry (40-bit LE offset + 1 type byte).
pub fn decode_file_offset_entry(entry: &[u8]) -> PResult<NapsFileOffsetEntry> {
    if entry.len() < FILE_OFFSET_STRIDE as usize {
        return Err(Error::argument(format!("fidx entry needs {FILE_OFFSET_STRIDE} bytes."), "entry"));
    }
    let mut offset: u64 = 0;
    for (index, &byte) in entry.iter().take(5).enumerate() {
        offset |= u64::from(byte) << (8 * index);
    }
    Ok(NapsFileOffsetEntry { r#type: entry[5], uncompressed_offset_start: offset })
}

/// Decode a 10-byte u2c entry (uint24 base + 7 delta bytes).
pub fn decode_u2c_entry(entry: &[u8]) -> PResult<NapsU2cEntry> {
    if entry.len() < U2C_STRIDE as usize {
        return Err(Error::argument(format!("u2c entry needs {U2C_STRIDE} bytes."), "entry"));
    }
    let base_offset = u32::from(entry[0]) | (u32::from(entry[1]) << 8) | (u32::from(entry[2]) << 16);
    let mut deltas = [0u8; 7];
    deltas.copy_from_slice(&entry[3..10]);
    Ok(NapsU2cEntry { info_offset_9b_base: base_offset, delta_from_base: deltas })
}

/// Decode a 9-byte CblockInfo entry from its bit-packed fields.
///
/// Each entry is a 72-bit little-endian value: bits 0-63 are the 8-byte LE word, bits 64-71 are the 9th (high) byte.
///   STD: coffsetStartMod256K[0:18] isRunBase[18] (reserved)[19] uoffsetStart[20:38]
///        clenEvenMinus1[38:55] even[55:58] odd[58:61] KdePredictor[61:67] (reserved)[67]
///        shuffleIdx[68:72]
///   RUN: coffsetEndMod256K[0:18] isRunBase[18] (reserved)[19] tweakIdxStart[20:48]
///        keyTableIdx[48:50] coffsetStart256K[50:72]
pub fn decode_cblock_info_entry(entry: &[u8]) -> PResult<NapsCblockInfoEntry> {
    if entry.len() < CBLOCK_INFO_STRIDE as usize {
        return Err(Error::argument(format!("cblockinfo entry needs {CBLOCK_INFO_STRIDE} bytes."), "entry"));
    }
    let mut raw = [0u8; 9];
    raw.copy_from_slice(&entry[..9]);

    let lo = read_u64_le(&raw, 0);
    let hi = u64::from(raw[8]);

    let is_run_base = ((lo >> 18) & 1) != 0;
    let coffset_mod_256k = (lo & 0x3FFFF) as u32;

    if !is_run_base {
        return Ok(NapsCblockInfoEntry {
            raw,
            is_run_base: false,
            coffset_start_mod_256k: coffset_mod_256k,
            uoffset_start: ((lo >> 20) & 0x3FFFF) as u32,
            clen_even_minus1: ((lo >> 38) & 0x1FFFF) as u32,
            even: ((lo >> 55) & 0x7) as u8,
            odd: ((lo >> 58) & 0x7) as u8,
            kde_predictor: (((hi & 0x7) << 3) | ((lo >> 61) & 0x7)) as u8,
            shuffle_idx: ((hi >> 4) & 0xF) as u8,
            ..Default::default()
        });
    }

    Ok(NapsCblockInfoEntry {
        raw,
        is_run_base: true,
        coffset_end_mod_256k: coffset_mod_256k,
        tweak_idx_start: ((lo >> 20) & 0xFFF_FFFF) as u32,
        key_table_idx: ((lo >> 48) & 0x3) as u8,
        coffset_start_256k: (((hi & 0xFF) << 14) | ((lo >> 50) & 0x3FFF)) as u32,
        ..Default::default()
    })
}

/// Parse a full `naps_pkg_layout.dat` blob (counts decoded from the header).
pub fn parse(blob: &[u8]) -> PResult<NapsLayoutDocument> {
    let counts = decode_header(blob)?;
    let map = section_map(&counts);
    if (blob.len() as i64) < map.total_size {
        return Err(Error::argument(
            format!("NAPS blob is {} bytes but the counts require {}.", blob.len(), map.total_size),
            "blob",
        ));
    }

    let aligned_total = (map.total_size + 7) & !7;
    // `(int)alignedTotal` in the original.
    let aligned_total_i32 = aligned_total as i32;
    let trailing_zero_bytes = (blob.len() as i32).wrapping_sub(aligned_total_i32);
    let mut index = aligned_total_i32;
    while (index as i64) < blob.len() as i64 {
        if index < 0 {
            return Err(Error::index_out_of_range());
        }
        if blob[index as usize] != 0 {
            return Err(Error::invalid_data("NAPS trailing footer contains non-zero bytes."));
        }
        index += 1;
    }

    let outer_block_digests = slice_raw(blob, &map.outer_block_digest)?;
    let shuffle_patterns = slice_raw(blob, &map.shuffle_pattern)?;

    let mut file_offsets = Vec::new();
    for i in 0..map.uncompressed_offset_start_by_file_idx.count {
        file_offsets.push(decode_file_offset_entry(entry_span(blob, &map.uncompressed_offset_start_by_file_idx, i)?)?);
    }

    let mut u2c = Vec::new();
    for i in 0..map.cblock_info_offset_by_ublock_idx_compressed.count {
        u2c.push(decode_u2c_entry(entry_span(blob, &map.cblock_info_offset_by_ublock_idx_compressed, i)?)?);
    }

    let mut cblock_infos = Vec::new();
    for i in 0..map.cblock_info.count {
        cblock_infos.push(decode_cblock_info_entry(entry_span(blob, &map.cblock_info, i)?)?);
    }

    Ok(NapsLayoutDocument {
        counts,
        map,
        outer_block_digests,
        shuffle_patterns,
        file_offsets,
        cblock_info_offset_by_ublock: u2c,
        cblock_infos,
        trailing_zero_bytes,
    })
}

/// `blob.Slice((int)section.Offset + index * section.Stride, section.Stride)`.
fn entry_span<'a>(blob: &'a [u8], section: &NapsSection, index: i32) -> PResult<&'a [u8]> {
    let start = (section.offset as i32).wrapping_add(index.wrapping_mul(section.stride));
    slice(blob, i64::from(start), i64::from(section.stride))
}

fn slice_raw(blob: &[u8], section: &NapsSection) -> PResult<Vec<Vec<u8>>> {
    let mut list = Vec::new();
    for i in 0..section.count {
        list.push(entry_span(blob, section, i)?.to_vec());
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(files: i32, shuffles: i32, u_blocks: i32, outer_blocks: i32, infos: i32) -> NapsLayoutCounts {
        NapsLayoutCounts {
            num_files: files,
            compression_type: 1,
            num_keys: 1,
            num_shuffle_patterns: shuffles,
            num_u_blocks: u_blocks,
            num_outer_blocks: outer_blocks,
            num_cblock_info: infos,
        }
    }

    #[test]
    fn the_section_map_agrees_with_the_closed_forms() {
        for sample in [counts(1, 0, 0, 1, 1), counts(3, 2, 17, 5, 9), counts(250, 16, 4095, 300, 1200)] {
            let map = section_map(&sample);
            assert_eq!(map.header.offset, 0);
            assert_eq!(map.outer_block_digest.offset, HEADER_SIZE as i64);
            assert_eq!(
                map.cblock_info_offset_by_ublock_idx_compressed.offset,
                compute_u2c_offset(&sample),
                "{sample:?}"
            );
            assert_eq!(map.cblock_info.offset, compute_cblock_info_base_from_counts(&sample), "{sample:?}");
            assert_eq!(map.cblock_info.offset % 8, 0);
            assert!((0..8).contains(&map.cblock_info_pad));
            assert_eq!(map.cblock_info_offset_by_ublock_idx_compressed.count, sample.num_u2c_entries());
            assert_eq!(map.total_size, map.cblock_info.offset + map.cblock_info.size);
        }
    }

    #[test]
    fn u2c_groups_always_have_a_trailing_entry() {
        assert_eq!(counts(1, 0, 0, 1, 1).num_u2c_entries(), 1);
        assert_eq!(counts(1, 0, 7, 1, 1).num_u2c_entries(), 1);
        assert_eq!(counts(1, 0, 8, 1, 1).num_u2c_entries(), 2);
        assert_eq!(counts(1, 0, 17, 1, 1).num_u2c_entries(), 3);
    }

    #[test]
    fn short_entries_are_refused_and_not_read_past() {
        assert!(decode_header(&[0u8; HEADER_SIZE - 1]).is_err());
        assert!(decode_file_offset_entry(&[0u8; 5]).is_err());
        assert!(decode_u2c_entry(&[0u8; 9]).is_err());
        assert!(decode_cblock_info_entry(&[0u8; 8]).is_err());
        assert!(parse(&[]).is_err());
        assert!(parse(&[0xFFu8; HEADER_SIZE]).is_err());
    }

    #[test]
    fn a_file_offset_entry_is_a_40_bit_offset_and_a_type() {
        let entry = decode_file_offset_entry(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x7F]).unwrap();
        assert_eq!(entry.uncompressed_offset_start, 0x05_0403_0201);
        assert_eq!(entry.r#type, 0x7F);
    }
}
