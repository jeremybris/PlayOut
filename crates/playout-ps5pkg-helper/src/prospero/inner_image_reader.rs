// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/ProsperoPs5InnerImageReader.cs.
//
//! Reader for the PS5 data-first inner image (`pfs_image.dat`). The inner image is a raw concatenation of per-block
//! payloads (raw or header-stripped Kraken chunks); its per-block geometry lives ONLY in the sibling
//! `naps_pkg_layout.dat` CblockInfo section. This module walks that geometry to reconstruct the uncompressed inner
//! mount and to decode single blocks.
//!
//! The block walk:
//!   * RUN entries (isRunBase) are skipped entirely and carry no payload.
//!   * Consecutive STD entries define one block. Its uncompressed length is
//!     `((next.UoffsetStart - curr.UoffsetStart - 1) & 0x3FFFF) + 1` (bounded to 256 KiB by the mask); its total
//!     compressed length is `(next.CoffsetStart - curr.CoffsetStart) & 0x3FFFF` (no -1/+1 wrap, so dedup blocks
//!     sharing a coff contribute 0 compressed bytes); the even sub-chunk's compressed length is
//!     `ClenEvenMinus1 + 1` and the odd sub-chunk's is the remainder. Dedup blocks (zero compressed delta) still
//!     contribute a full 256 KiB uncompressed block.
//!
//! PORT-NOTE: `ReconstructRunEncryptedMount`, `DecryptRunRange` and `DecodeSonyCodecFlags` rebuild a patch package
//! from its base package. The helper never gets there: a patch is refused before its payload is read (see
//! `package_content::read_patch`), so they are not carried over. `ReconstructMountToFile` and `DecodeAllBlocks`
//! belong to the engine's own command line (verify / write a mount file) and have no caller here either.

use std::collections::HashMap;

use super::kraken_decoder::{self, KrakenDecodeStatus, KrakenThrow};
use super::naps_layout::{self, NapsCblockInfoEntry};
use crate::dotnet::{array_copy, array_copy_within, slice, Error, PResult};

const CHUNK_128K: i32 = 0x20000;
const UBLOCK_256K: i64 = 0x40000;
const MOD_256K: u32 = 0x3FFFF;

/// Reads `length` decrypted bytes of `pfs_image.dat` at `offset`.
pub type ReadRegion<'a> = dyn Fn(i64, i32) -> PResult<Vec<u8>> + 'a;

/// One decoded block of the inner image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InnerBlock {
    /// Absolute compressed offset in pfs_image.dat.
    pub compressed_offset: i64,
    /// Total compressed bytes (0 for dedup).
    pub compressed_length: i32,
    /// Even sub-chunk compressed bytes.
    pub even_compressed_length: i32,
    /// Absolute uncompressed offset in the mount.
    pub uncompressed_offset: i64,
    /// Uncompressed bytes (<= 0x40000).
    pub uncompressed_length: i32,
    /// True when the block is Kraken-compressed.
    pub is_kraken: bool,
    pub is_zero_hole: bool,
    pub is_alias: bool,
    pub source_block_index: i32,
    pub run_index: i32,
    /// Decoder selector derived from the NAPS Even/Odd fields.
    pub kraken_flags: i32,
}

impl InnerBlock {
    /// `new InnerBlock(0, 0, 0, offset, length, false, IsZeroHole: true)`.
    pub fn zero_hole(uncompressed_offset: i64, uncompressed_length: i32) -> Self {
        Self {
            compressed_offset: 0,
            compressed_length: 0,
            even_compressed_length: 0,
            uncompressed_offset,
            uncompressed_length,
            is_kraken: false,
            is_zero_hole: true,
            is_alias: false,
            source_block_index: -1,
            run_index: -1,
            kraken_flags: 0,
        }
    }
}

/// A STD record with the RUN it belongs to and its span end.
pub(super) struct StdRecord {
    pub entry: NapsCblockInfoEntry,
    pub run: Option<NapsCblockInfoEntry>,
    pub run_index: i32,
    pub entry_index: i32,
    pub end_coff_mod: u32,
}

/// Pairs every STD record with its active RUN and its span end boundary: the next raw CblockInfo entry, or, when a
/// RUN follows, that RUN's end offset (the cursor before it re-bases). Using the next STD directly would mis-size the
/// last block before every RUN.
pub(super) fn collect_std_records(cb: &[NapsCblockInfoEntry]) -> Vec<StdRecord> {
    let mut stds = Vec::new();
    let mut active_run: Option<NapsCblockInfoEntry> = None;
    let mut run_index: i32 = -1;
    for (i, entry) in cb.iter().enumerate() {
        if entry.is_run_base {
            active_run = Some(*entry);
            run_index = i as i32;
        } else {
            let end_coff_mod = match cb.get(i + 1) {
                Some(next) if next.is_run_base => next.coffset_end_mod_256k,
                Some(next) => next.coffset_start_mod_256k,
                None => entry.coffset_start_mod_256k,
            };
            stds.push(StdRecord { entry: *entry, run: active_run, run_index, entry_index: i as i32, end_coff_mod });
        }
    }
    stds
}

/// Walk the CblockInfo section and return every STD block with its decoded geometry, in mount order. RUN entries are
/// skipped entirely; the walk pairs consecutive STD entries and computes sizes from the STD fields directly:
///   uncompressed = ((next.uoff - curr.uoff - 1) & 0x3FFFF) + 1   (bounded to 256 KiB by the mask)
///   compressed   = (next.coff - curr.coff) & 0x3FFFF              (NO -1/+1 wrap)
///   evenComp     = curr.clenEvenMinus1 + 1
/// Dedup blocks share an identical coff (compressed == 0) but still contribute their full 256 KiB uncompressed size;
/// they carry no payload.
pub(super) fn walk_blocks_core(naps: &[u8], inner_image_length: i64, native_spans: bool) -> PResult<Vec<InnerBlock>> {
    let cb = decode_cblock_infos(naps)?;
    if native_spans {
        let marked = cb.iter().any(|e| !e.is_run_base && ((e.raw[8] & 8) != 0 || e.kde_predictor != 0));
        let last = cb.last();
        if marked
            || cb.len() < 3
            || !cb[0].is_run_base
            || last.is_none_or(|e| e.is_run_base || e.even != 0 || e.odd != 0)
        {
            return Err(Error::invalid_data(
                "Native span layout requires unmarked KDE=0 records, an initial RUN and a terminator.",
            ));
        }
        if cb.windows(2).any(|pair| pair[0].is_run_base && pair[1].is_run_base) {
            return Err(Error::invalid_data("Consecutive NAPS RUN records have no STD span."));
        }
    }

    let stds = collect_std_records(&cb);
    if stds.len() < 2 {
        return Err(Error::invalid_data("NAPS CblockInfo does not contain a STD block and terminator."));
    }

    // The Sony-built debug fixture predates the clean-room stored marker and keeps every stored offset below
    // 256 KiB, so both its own heuristic and the absence of any high RUN page distinguish it from a modern data-first
    // layout (which re-bases the compressed cursor at RUN.CoffsetStart256K, including reference-writer packages that
    // omit the private marker). Compression type alone does not distinguish them: generated Kraken layouts use type 2
    // too.
    let legacy_layout = !native_spans
        && naps_layout::decode_header(naps)?.compression_type != 0
        && !stds.iter().any(|s| (s.entry.raw[8] & 0x08) != 0)
        && !stds.iter().any(|s| s.run.is_some_and(|run| run.coffset_start_256k > 0));

    let mut result: Vec<InnerBlock> = Vec::with_capacity(stds.len() - 1);
    let mut abs_uoff: i64 = 0; // absolute uncompressed cursor (the uoff field is mod-256K and wraps)
    let mut source_cursor: i64 = 0;
    let mut last_run: i32 = -1;
    let mut source_owners: HashMap<i64, i32> = HashMap::new();
    for i in 0..stds.len() - 1 {
        let curr = &stds[i].entry;
        let next = &stds[i + 1].entry;

        if legacy_layout {
            source_cursor = i64::from(curr.coffset_start_mod_256k);
        } else if let Some(run) = stds[i].run.filter(|_| stds[i].run_index != last_run) {
            // A RUN records the absolute 256 KiB page. The following STD supplies its low 18 bits; never mistake
            // that low field for a file offset on its own.
            source_cursor = (i64::from(run.coffset_start_256k) << 18) | i64::from(curr.coffset_start_mod_256k);
            last_run = stds[i].run_index;
        }

        // The uncompressed delta wraps (dedup copies each add a full 256 KiB block); the & 0x3FFFF mask itself
        // bounds the result to 256 KiB (no separate clamp).
        let uncompressed =
            ((next.uoffset_start.wrapping_sub(curr.uoffset_start).wrapping_sub(1) & MOD_256K) + 1) as i32;

        // Generated layouts size a span to its next boundary, using a following RUN's end offset (the cursor before
        // it re-bases). The Sony debug fixture predates that and keeps its separately verified next-STD delta.
        let mut total_comp = if legacy_layout {
            (next.coffset_start_mod_256k.wrapping_sub(curr.coffset_start_mod_256k) & MOD_256K) as i32
        } else {
            (stds[i].end_coff_mod.wrapping_sub(curr.coffset_start_mod_256k) & MOD_256K) as i32
        };
        let even_comp = curr.clen_even_minus1.wrapping_add(1) as i32;
        // Zero/dedup holes come in two forms: the legacy marker (even=odd=kde=0) and the native 8/16-byte dedup form
        // (even=1, even-chunk 8, odd=1/clen 16 or odd=0/clen 8, kde=0).
        let zero_hole = (curr.even == 0 && curr.odd == 0 && curr.kde_predictor == 0)
            || (curr.even == 1
                && curr.kde_predictor == 0
                && curr.clen_even_minus1 == 7
                && ((curr.odd == 1 && total_comp == 16 && uncompressed > 16)
                    || (curr.odd == 0 && total_comp == 8 && uncompressed > 8)));
        // Stored blocks deliberately use KDE=0. A full 256 KiB stored block wraps its modulo Coffset to zero, so its
        // stream size comes from its logical size rather than treating it as a dedup alias.
        let mut stored = (curr.raw[8] & 0x08) != 0 && !zero_hole;
        // A full stored span wraps the 18-bit delta to zero. The raw selectors and full even chunk distinguish it
        // from an alias.
        if native_spans
            && !zero_hole
            && curr.even == 1
            && curr.odd == u8::from(uncompressed > CHUNK_128K)
            && even_comp == uncompressed.min(CHUNK_128K)
            && i64::from(total_comp) == i64::from(uncompressed as u32 & MOD_256K)
        {
            stored = true;
        }
        if stored {
            total_comp = uncompressed;
        }
        // Legacy debug layouts also use KDE=0 short/zero streams for sparse aliases. This is distinct from an
        // explicitly-marked stored block. Generated Kraken blocks also use KDE=0, so the non-legacy path must
        // identify a dedup alias purely by its zero compressed delta rather than by the predictor; the exact
        // zero-hole shape is already captured by `zero_hole` above.
        let is_dedup = if legacy_layout {
            !zero_hole
                && (total_comp == 0
                    || (curr.kde_predictor == 0 && curr.even == 1 && curr.odd == 1 && total_comp < uncompressed))
        } else {
            !stored && !zero_hole && total_comp == 0
        };
        let kraken = !stored && !is_dedup && !zero_hole && total_comp < uncompressed;
        if native_spans {
            let entry_index = stds[i].entry_index;
            if (source_cursor & i64::from(MOD_256K)) != i64::from(curr.coffset_start_mod_256k) {
                return Err(Error::invalid_data(format!("NAPS source cursor disagrees with STD record {entry_index}.")));
            }
            let previous_is_keyed_run = entry_index > 0
                && cb.get(entry_index as usize - 1).is_some_and(|prev| prev.is_run_base && prev.key_table_idx != 0);
            if stds[i].run.is_none() || previous_is_keyed_run {
                return Err(Error::unsupported(format!("Unsupported NAPS RUN at record {entry_index}.")));
            }
            if !is_dedup
                && (source_cursor < 0
                    || source_cursor > inner_image_length
                    || i64::from(total_comp) > inner_image_length - source_cursor)
            {
                return Err(Error::invalid_data(format!("NAPS source outside image at record {entry_index}.")));
            }
            if !zero_hole && !is_dedup && !stored && !kraken {
                return Err(Error::invalid_data(format!("Invalid native stored span at record {entry_index}.")));
            }
            if kraken
                && (total_comp <= 0 || even_comp > total_comp || (uncompressed > CHUNK_128K && even_comp == total_comp))
            {
                return Err(Error::invalid_data(format!("Invalid compressed range at record {entry_index}.")));
            }
        }
        let mut owner: i32 = -1;
        if is_dedup {
            owner = source_owners.get(&source_cursor).copied().unwrap_or(-1);
            // A dedup block must resolve to an existing source block at the same compressed offset. Without this
            // guard a mod-256K compressed-cursor coincidence can alias an unrelated block, which silently returned
            // the wrong bytes. Fail loudly instead. The legacy Sony traversal keys aliases differently, so it keeps
            // its verified path.
            let source = usize::try_from(owner).ok().and_then(|index| result.get(index));
            if !legacy_layout && source.is_none_or(|block| block.compressed_offset != source_cursor) {
                return Err(Error::invalid_data(format!(
                    "NAPS dedup alias at logical 0x{abs_uoff:X} references compressed offset 0x{source_cursor:X} with no matching source block."
                )));
            }
            if native_spans && source.is_some_and(|block| block.uncompressed_length < uncompressed) {
                return Err(Error::invalid_data(format!(
                    "NAPS alias at logical 0x{abs_uoff:X} exceeds its source block."
                )));
            }
        }
        let kraken_flags =
            if kraken { derive_kraken_flags(curr.even, curr.odd, uncompressed > CHUNK_128K) } else { 0 };
        result.push(InnerBlock {
            compressed_offset: source_cursor,
            compressed_length: total_comp,
            even_compressed_length: even_comp,
            uncompressed_offset: abs_uoff,
            uncompressed_length: uncompressed,
            is_kraken: kraken,
            is_zero_hole: zero_hole,
            is_alias: is_dedup,
            source_block_index: owner,
            run_index: last_run,
            kraken_flags,
        });

        if !zero_hole && !is_dedup {
            source_owners.insert(source_cursor, result.len() as i32 - 1);
        }

        abs_uoff += i64::from(uncompressed);
        if (!zero_hole || native_spans) && !is_dedup {
            source_cursor += i64::from(total_comp);
        }
    }

    if native_spans {
        let num_u_blocks = i64::from(naps_layout::decode_header(naps)?.num_u_blocks);
        if abs_uoff <= (num_u_blocks - 1) * UBLOCK_256K || abs_uoff > num_u_blocks * UBLOCK_256K {
            return Err(Error::invalid_data("Native span logical coverage disagrees with the NAPS ublock count."));
        }
    }
    Ok(result)
}

/// Decode the CblockInfo entries from a raw NAPS blob using the Sony-native cbi-base formula (the entries are
/// 9-byte/72-bit little-endian values, tightly packed with no per-entry padding). This bypasses the higher-level
/// section map whose fidx-residue model does not reproduce the native cbi offset.
pub(super) fn decode_cblock_infos(naps: &[u8]) -> PResult<Vec<NapsCblockInfoEntry>> {
    let counts = naps_layout::decode_header(naps)?;
    let cbi_base = naps_layout::compute_cblock_info_base(naps)?;
    let count = counts.num_cblock_info;
    let length = naps.len() as i64;
    if cbi_base < 0 || cbi_base > length || i64::from(count) * 9 > length - cbi_base {
        return Err(Error::invalid_data(format!(
            "Truncated NAPS CblockInfo table: declared {count} records at 0x{cbi_base:X}."
        )));
    }

    let mut entries = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count {
        let byte_offset = cbi_base + (i64::from(i) * 72) / 8;
        if byte_offset + 9 > length {
            return Err(Error::invalid_data(format!("Truncated NAPS CblockInfo record {i} of {count}.")));
        }
        // `naps.Slice((int)byteOffset, 9)`
        entries.push(naps_layout::decode_cblock_info_entry(slice(naps, i64::from(byte_offset as i32), 9)?)?);
    }
    Ok(entries)
}

/// Reconstruct the uncompressed inner mount from the data-first inner image and its block map. Raw blocks are copied
/// straight through; Kraken blocks are decoded.
pub fn reconstruct_mount(inner_image: &[u8], blocks: &[InnerBlock]) -> PResult<Vec<u8>> {
    // Mount size = highest uncompressed boundary, 64K-aligned.
    let mount_size = mount_size(blocks);
    if mount_size <= 0 || mount_size > i64::from(i32::MAX) {
        return Err(Error::invalid_data(format!("Implausible inner mount size {mount_size}.")));
    }

    let mut mount = vec![0u8; mount_size as usize];
    for b in blocks {
        let room = i64::from(b.uncompressed_length).min(mount_size - b.uncompressed_offset) as i32;
        if room <= 0 {
            continue;
        }

        if b.is_zero_hole {
            continue;
        }

        if b.is_alias {
            // Older layouts use zero-length aliases for sparse/zero extents without a materialized source. Non-zero
            // aliases resolve to an earlier source block below.
            if b.source_block_index < 0 {
                continue;
            }
            let Some(source) = blocks.get(b.source_block_index as usize) else {
                return Err(Error::invalid_data(format!("Invalid NAPS alias source {}.", b.source_block_index)));
            };
            if source.uncompressed_length < room {
                continue; // legacy sparse alias; no same-sized materialized source exists
            }
            array_copy_within(&mut mount, source.uncompressed_offset, b.uncompressed_offset, i64::from(room))?;
            continue;
        }

        if !b.is_kraken {
            if b.compressed_offset < 0
                || b.compressed_length < room
                || b.compressed_offset + i64::from(room) > inner_image.len() as i64
            {
                return Err(Error::invalid_data(format!(
                    "Stored NAPS block at logical 0x{:X} reads outside pfs_image.dat (source 0x{:X}, length 0x{:X}).",
                    b.uncompressed_offset, b.compressed_offset, room
                )));
            }
            array_copy(inner_image, b.compressed_offset, &mut mount, b.uncompressed_offset, i64::from(room))?;
            continue;
        }

        decode_kraken_block(inner_image, b, &mut mount)?;
    }

    Ok(mount)
}

/// Highest 64 KiB-aligned uncompressed boundary of the mount described by `blocks`.
pub fn mount_size(blocks: &[InnerBlock]) -> i64 {
    let mut mount_size: i64 = 0;
    for b in blocks {
        mount_size = mount_size.max(b.uncompressed_offset.wrapping_add(i64::from(b.uncompressed_length)));
    }
    mount_size.wrapping_add(0xFFFF) & !0xFFFF
}

/// Decode one inner-image block to its uncompressed bytes on demand, so callers can random-access the inner mount
/// without reconstructing the whole (possibly multi-GB) image. Raw blocks are served straight from the compressed
/// stream, Kraken blocks via the Kraken decoder, dedup aliases by replaying their source block, and zero holes as
/// zeros.
pub fn decode_block(
    blocks: &[InnerBlock],
    index: i32,
    read_inner_image: &ReadRegion<'_>,
    inner_image_length: i64,
) -> PResult<Vec<u8>> {
    decode_block_at_depth(blocks, index, read_inner_image, inner_image_length, 0)
}

fn decode_block_at_depth(
    blocks: &[InnerBlock],
    index: i32,
    read_inner_image: &ReadRegion<'_>,
    inner_image_length: i64,
    depth: i32,
) -> PResult<Vec<u8>> {
    if index < 0 || index as usize >= blocks.len() {
        return Err(Error::argument_out_of_range_param("index"));
    }
    if depth > 32 {
        return Err(Error::invalid_data("NAPS dedup alias chain is too deep to resolve."));
    }

    let b = &blocks[index as usize];
    let length = b.uncompressed_length;
    if length < 0 {
        return Err(Error::overflow()); // `new byte[negative]`
    }
    let mut buffer = vec![0u8; length as usize];
    if length == 0 || b.is_zero_hole {
        return Ok(buffer);
    }

    if b.is_alias {
        if b.source_block_index < 0 || b.source_block_index as usize >= blocks.len() {
            return Ok(buffer);
        }
        let source = &blocks[b.source_block_index as usize];
        let copy = length.min(source.uncompressed_length);
        if copy > 0 {
            let decoded =
                decode_block_at_depth(blocks, b.source_block_index, read_inner_image, inner_image_length, depth + 1)?;
            array_copy(&decoded, 0, &mut buffer, 0, i64::from(copy))?;
        }
        return Ok(buffer);
    }

    if !b.is_kraken {
        if b.compressed_offset < 0
            || b.compressed_length < length
            || b.compressed_offset + i64::from(length) > inner_image_length
        {
            return Err(Error::invalid_data(format!(
                "Stored NAPS block at logical 0x{:X} reads outside pfs_image.dat (source 0x{:X}, length 0x{:X}).",
                b.uncompressed_offset, b.compressed_offset, length
            )));
        }
        let mut plain = read_inner_image(b.compressed_offset, length)?;
        if (plain.len() as i64) < i64::from(length) {
            return Err(Error::invalid_data(format!(
                "Stored NAPS block at logical 0x{:X} returned only 0x{:X} of 0x{:X} bytes.",
                b.uncompressed_offset,
                plain.len(),
                length
            )));
        }
        plain.truncate(length as usize);
        return Ok(plain);
    }

    if b.compressed_offset < 0
        || b.compressed_length <= 0
        || b.compressed_offset + i64::from(b.compressed_length) > inner_image_length
    {
        return Err(Error::invalid_data(format!(
            "Kraken NAPS block at logical 0x{:X} has invalid source range 0x{:X}+0x{:X}.",
            b.uncompressed_offset, b.compressed_offset, b.compressed_length
        )));
    }

    let compressed = read_inner_image(b.compressed_offset, b.compressed_length)?;
    decode_kraken_deterministic(&compressed, b, &mut buffer)?;
    Ok(buffer)
}

/// Decode one Kraken block using the codec flags derived deterministically from the NAPS `Even`/`Odd` selectors.
/// There is intentionally no candidate search: a failure is surfaced as a decode error carrying the selector and
/// decoder status, so a wrong-but-successful guess cannot pass silently and a real decode failure is never hidden.
fn decode_kraken_deterministic(compressed: &[u8], b: &InnerBlock, destination: &mut [u8]) -> PResult<()> {
    let multi_chunk = b.uncompressed_length > CHUNK_128K;
    let first_chunk_comp = if multi_chunk { b.even_compressed_length } else { 0 };
    let status = match kraken_decoder::decode_block(compressed, b.kraken_flags, first_chunk_comp, destination) {
        Ok(status) => status,
        // `catch (Exception ex) when (ex is InvalidDataException or ArgumentException or IndexOutOfRangeException)`
        Err(thrown @ (KrakenThrow::IndexOutOfRange | KrakenThrow::Argument)) => {
            let name = match thrown {
                KrakenThrow::IndexOutOfRange => "IndexOutOfRangeException",
                _ => "ArgumentException",
            };
            return Err(Error::invalid_data(kraken_failure(
                b,
                &format!("threw {name}, flags 0x{:02X}", b.kraken_flags),
            )));
        }
        Err(KrakenThrow::Overflow) => return Err(Error::overflow()),
    };
    if status != KrakenDecodeStatus::Success {
        return Err(Error::invalid_data(kraken_failure(
            b,
            &format!("status {status}, flags 0x{:02X}", b.kraken_flags),
        )));
    }
    Ok(())
}

fn kraken_failure(b: &InnerBlock, detail: &str) -> String {
    format!(
        "Kraken decode failed for NAPS block at logical 0x{:X}, source 0x{:X}+0x{:X} ({detail}).",
        b.uncompressed_offset, b.compressed_offset, b.compressed_length
    )
}

fn decode_kraken_block(inner_image: &[u8], b: &InnerBlock, mount: &mut [u8]) -> PResult<()> {
    if b.compressed_offset < 0
        || b.compressed_offset + i64::from(b.compressed_length) > inner_image.len() as i64
        || b.compressed_length <= 0
    {
        return Err(Error::invalid_data(format!(
            "Kraken NAPS block at logical 0x{:X} has invalid source range 0x{:X}+0x{:X}.",
            b.uncompressed_offset, b.compressed_offset, b.compressed_length
        )));
    }

    // `innerImage.AsSpan((int)b.CompressedOffset, b.CompressedLength)` and
    // `mount.AsSpan((int)b.UncompressedOffset, b.UncompressedLength)`
    let src = slice(inner_image, i64::from(b.compressed_offset as i32), i64::from(b.compressed_length))?;
    let start = i64::from(b.uncompressed_offset as i32);
    let length = i64::from(b.uncompressed_length);
    if start < 0 || length < 0 || start > mount.len() as i64 || length > mount.len() as i64 - start {
        return Err(Error::argument_out_of_range());
    }
    let dst = &mut mount[start as usize..(start + length) as usize];
    decode_kraken_deterministic(src, b, dst)
}

/// Inverse of the writer's NAPS `Even`/`Odd` selector mapping: the even selector carries the first sub-chunk's newLZ
/// (bit 2) and delta-literal (bit 1) mode; the odd selector carries the same for the second sub-chunk. Deriving the
/// decoder flags this way distinguishes raw from delta-literal newLZ blocks, which a blind candidate search cannot
/// (both may "succeed").
pub(super) fn derive_kraken_flags(even: u8, odd: u8, multi_chunk: bool) -> i32 {
    let mut flags = 0;
    if (even & 4) != 0 {
        flags |= 0x02;
    }
    if (even & 2) != 0 {
        flags |= 0x01;
    }
    if multi_chunk {
        if (odd & 4) != 0 {
            flags |= 0x20;
        }
        if (odd & 2) != 0 {
            flags |= 0x10;
        }
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(compressed_offset: i64, uncompressed_offset: i64, length: i32) -> InnerBlock {
        InnerBlock {
            compressed_offset,
            compressed_length: length,
            even_compressed_length: 0,
            uncompressed_offset,
            uncompressed_length: length,
            is_kraken: false,
            is_zero_hole: false,
            is_alias: false,
            source_block_index: -1,
            run_index: -1,
            kraken_flags: 0,
        }
    }

    #[test]
    fn kraken_flags_follow_the_even_and_odd_selectors() {
        assert_eq!(derive_kraken_flags(1, 1, true), 0x00);
        assert_eq!(derive_kraken_flags(4, 0, false), 0x02);
        assert_eq!(derive_kraken_flags(6, 6, false), 0x03);
        assert_eq!(derive_kraken_flags(6, 6, true), 0x33);
        assert_eq!(derive_kraken_flags(5, 4, true), 0x22);
    }

    #[test]
    fn mount_size_is_the_highest_boundary_rounded_to_64k() {
        assert_eq!(mount_size(&[]), 0);
        assert_eq!(mount_size(&[stored(0, 0, 10)]), 0x10000);
        assert_eq!(mount_size(&[stored(0, 0, 0x10000), stored(0, 0x10000, 1)]), 0x20000);
    }

    #[test]
    fn logical_mount_size_uses_long_across_the_two_gib_boundary() {
        // ProsperoPkgTool.CompatibilityTests: LogicalMountSize_UsesLongAcrossTwoGiBBoundary.
        let blocks = [stored(0, i64::from(i32::MAX) - 10, 0x40000)];
        assert!(mount_size(&blocks) > i64::from(i32::MAX));
    }

    #[test]
    fn stored_alias_and_hole_blocks_decode_on_demand() {
        let image: Vec<u8> = (0..32u8).collect();
        let read = |offset: i64, length: i32| -> PResult<Vec<u8>> {
            Ok(image[offset as usize..offset as usize + length as usize].to_vec())
        };
        let mut alias = stored(4, 8, 8);
        alias.is_alias = true;
        alias.compressed_length = 0;
        alias.source_block_index = 0;
        let blocks = [stored(4, 0, 8), alias, InnerBlock::zero_hole(16, 8)];
        assert_eq!(decode_block(&blocks, 0, &read, 32).unwrap(), (4..12u8).collect::<Vec<_>>());
        assert_eq!(decode_block(&blocks, 1, &read, 32).unwrap(), (4..12u8).collect::<Vec<_>>());
        assert_eq!(decode_block(&blocks, 2, &read, 32).unwrap(), vec![0u8; 8]);
        assert!(decode_block(&blocks, 3, &read, 32).unwrap_err().is_argument());

        let mount = reconstruct_mount(&image, &blocks).unwrap();
        assert_eq!(mount.len(), 0x10000);
        assert_eq!(&mount[..8], &image[4..12]);
        assert_eq!(&mount[8..16], &image[4..12]);
        assert_eq!(&mount[16..24], &[0u8; 8]);
    }

    #[test]
    fn stored_block_outside_the_image_is_reported() {
        let read = |_: i64, _: i32| -> PResult<Vec<u8>> { Ok(Vec::new()) };
        let blocks = [stored(30, 0, 8)];
        let error = decode_block(&blocks, 0, &read, 32).unwrap_err();
        assert_eq!(
            error.message,
            "Stored NAPS block at logical 0x0 reads outside pfs_image.dat (source 0x1E, length 0x8)."
        );
        assert!(reconstruct_mount(&[0u8; 32], &blocks).unwrap_err().is_invalid_data());
    }

    #[test]
    fn damaged_kraken_block_names_its_status() {
        let mut block = stored(0, 0, 64);
        block.is_kraken = true;
        block.compressed_length = 3;
        block.kraken_flags = 0x02;
        let read = |_: i64, _: i32| -> PResult<Vec<u8>> { Ok(vec![1, 2, 3]) };
        let error = decode_block(&[block], 0, &read, 3).unwrap_err();
        assert_eq!(
            error.message,
            "Kraken decode failed for NAPS block at logical 0x0, source 0x0+0x3 (status Malformed, flags 0x02)."
        );
    }
}
