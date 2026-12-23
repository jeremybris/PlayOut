// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/NapsSparseFidxDialect.cs.
//
//! Reader for the sparse-fidx layout Sony's own writer produces for the PS3-emulation packages.
//!
//! Two properties separate it from every layout the established dialects handle, and both are required before this
//! dialect will decode anything:
//!
//!   * fidx carries one or more non-sentinel entries marked 0x40 (the sentinel uses the same marker). Each marks the
//!     start of a whole 256 KiB sparse page that is absent from the STD stream, so the walk's logical coverage falls
//!     short of the sentinel by whole pages.
//!   * A stored span that fills a whole 256 KiB block advances the compressed cursor by exactly one page, so its
//!     18-bit coffset delta wraps to zero. The plain traversals read that as a dedup alias with no source; here the
//!     wrapped delta plus a full even sub-chunk identifies the span instead, which is why these packages decode only
//!     through this reader.
//!
//! This dialect is registered as a last resort: it is only consulted after compatible-coffset-v1, native-span-v1 and
//! indexed-coffset-v1 have all declined, so every package that reads without it keeps the exact dialect and the exact
//! bytes. Both checks below also make the reader decline on its own evidence, independently of that ordering.

use std::collections::{HashMap, HashSet};

use super::inner_image_reader::{collect_std_records, decode_cblock_infos, derive_kraken_flags, InnerBlock};
use super::naps_indexed_logical_map::{
    check_page_table, read_mount_end, read_page_anchors, restore_pages, std_entries, walked_end, RestoreMessages,
    PAGE_SIZE,
};
use super::naps_layout::{self, NapsLayoutDocument};
use crate::dotnet::{Error, PResult};

const CHUNK_128K: i32 = 0x20000;
const MOD_256K: u32 = 0x3FFFF;
const SPARSE_MARKER: u8 = 0x40;

pub(super) const ID: &str = "sparse-fidx-v1";

pub(super) fn decode(naps: &[u8], source_length: i64) -> PResult<Vec<InnerBlock>> {
    match decode_core(naps, source_length) {
        // A blob too short for the sections its own header declares is not a layout this reader can speak for.
        // Report it as a decline so the registry records the reason next to the other dialects instead of letting an
        // argument error escape the selection.
        Err(error) if error.is_argument() => {
            Err(Error::wrap_invalid_data(format!("Sparse-fidx layout rejected: {}", error.message), &error))
        }
        other => other,
    }
}

fn decode_core(naps: &[u8], source_length: i64) -> PResult<Vec<InnerBlock>> {
    let doc = naps_layout::parse(naps)?;

    let mut sparse_markers = 0;
    for i in 0..doc.file_offsets.len().saturating_sub(1) {
        if doc.file_offsets[i].r#type == SPARSE_MARKER {
            sparse_markers += 1;
        }
    }
    if sparse_markers == 0 {
        return Err(Error::invalid_data(
            "Sparse-fidx layout requires a non-sentinel fidx entry carrying the 0x40 sparse marker.",
        ));
    }

    let Some(declared_end) = read_mount_end(naps)? else {
        return Err(Error::invalid_data("Sparse-fidx layout requires an exact fidx mount sentinel."));
    };

    let blocks = walk_unmarked_stored_spans(naps, source_length)?;
    let walked_end = walked_end(&blocks)?;
    if declared_end <= walked_end || (declared_end - walked_end) % PAGE_SIZE != 0 {
        return Err(Error::invalid_data(
            "Sparse-fidx layout requires whole missing logical pages between the walk and the mount end.",
        ));
    }

    restore_sparse_pages(&doc, &blocks, walked_end, declared_end)
}

/// Walk the CblockInfo section for a reference-writer data-first layout. A full 256 KiB stored span that omits the
/// clean-room stored marker is accepted by its wrapped delta, a native zero-hole span steps the compressed cursor
/// past its 8/16-byte payload, and every span must prove its source range lies inside the image before it is trusted.
fn walk_unmarked_stored_spans(naps: &[u8], image_length: i64) -> PResult<Vec<InnerBlock>> {
    let cb = decode_cblock_infos(naps)?;

    let stds = collect_std_records(&cb);
    if stds.len() < 2 {
        return Err(Error::invalid_data("NAPS CblockInfo does not contain a STD block and terminator."));
    }

    let mut result: Vec<InnerBlock> = Vec::with_capacity(stds.len() - 1);
    let mut abs_uoff: i64 = 0;
    let mut source_cursor: i64 = 0;
    let mut last_run: i32 = -1;
    let mut source_owners: HashMap<i64, i32> = HashMap::new();
    for i in 0..stds.len() - 1 {
        let curr = &stds[i].entry;
        let next = &stds[i + 1].entry;
        let entry_index = stds[i].entry_index;

        if let Some(run) = stds[i].run.filter(|_| stds[i].run_index != last_run) {
            // A RUN records the absolute 256 KiB page; the following STD supplies its low 18 bits.
            source_cursor = (i64::from(run.coffset_start_256k) << 18) | i64::from(curr.coffset_start_mod_256k);
            last_run = stds[i].run_index;
        }

        let uncompressed =
            ((next.uoffset_start.wrapping_sub(curr.uoffset_start).wrapping_sub(1) & MOD_256K) + 1) as i32;
        let mut total_comp = (stds[i].end_coff_mod.wrapping_sub(curr.coffset_start_mod_256k) & MOD_256K) as i32;
        let even_comp = curr.clen_even_minus1.wrapping_add(1) as i32;

        let zero_hole = (curr.even == 0 && curr.odd == 0 && curr.kde_predictor == 0)
            || (curr.even == 1
                && curr.kde_predictor == 0
                && curr.clen_even_minus1 == 7
                && ((curr.odd == 1 && total_comp == 16 && uncompressed > 16)
                    || (curr.odd == 0 && total_comp == 8 && uncompressed > 8)));
        let mut stored = (curr.raw[8] & 0x08) != 0 && !zero_hole;
        if !zero_hole
            && curr.even == 1
            && curr.odd == u8::from(uncompressed > CHUNK_128K)
            && even_comp == uncompressed.min(CHUNK_128K)
            && total_comp == (uncompressed & MOD_256K as i32)
        {
            stored = true;
        }
        if stored {
            total_comp = uncompressed;
        }
        let is_dedup = !stored && !zero_hole && total_comp == 0;
        let kraken = !stored && !is_dedup && !zero_hole && total_comp < uncompressed;

        if !zero_hole
            && !is_dedup
            && (source_cursor < 0 || source_cursor > image_length || i64::from(total_comp) > image_length - source_cursor)
        {
            return Err(Error::invalid_data(format!("NAPS source outside image at record {entry_index}.")));
        }
        if !zero_hole && !is_dedup && !stored && !kraken {
            return Err(Error::invalid_data(format!("Invalid NAPS span at record {entry_index}.")));
        }
        if kraken && (total_comp <= 0 || even_comp > total_comp || (uncompressed > CHUNK_128K && even_comp == total_comp))
        {
            return Err(Error::invalid_data(format!("Invalid compressed range at record {entry_index}.")));
        }

        let mut owner: i32 = -1;
        if is_dedup {
            let found = source_owners.get(&source_cursor).copied();
            let source = found.and_then(|index| usize::try_from(index).ok()).and_then(|index| result.get(index));
            if source.is_none_or(|block| block.compressed_offset != source_cursor) {
                return Err(Error::invalid_data(format!(
                    "NAPS dedup alias at logical 0x{abs_uoff:X} references compressed offset 0x{source_cursor:X} with no matching source block."
                )));
            }
            owner = found.unwrap_or(-1);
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

        // A native zero-hole span still occupies its 8/16-byte payload in the compressed stream, so the cursor must
        // step past it; only the legacy marker form carries no payload.
        let advances = (!zero_hole || (curr.even == 1 && curr.clen_even_minus1 == 7)) && !is_dedup;
        if !zero_hole && !is_dedup {
            source_owners.insert(source_cursor, result.len() as i32 - 1);
        }
        abs_uoff += i64::from(uncompressed);
        if advances {
            source_cursor += i64::from(total_comp);
        }
    }
    Ok(result)
}

/// Insert the whole sparse pages the fidx markers declare. The u2c acceleration table supplies each page's absolute
/// logical position, and every fidx entry is then checked against the restored boundaries: a payload entry must start
/// a payload span, a sparse-marked entry must start a restored hole, and the trailing sentinel must equal the
/// restored coverage.
fn restore_sparse_pages(
    doc: &NapsLayoutDocument,
    blocks: &[InnerBlock],
    walked_end: i64,
    declared_end: i64,
) -> PResult<Vec<InnerBlock>> {
    let stds = std_entries(doc);
    if stds.len() != blocks.len() + 1 {
        return Err(Error::invalid_data("Sparse-fidx layout requires one STD per payload block and a terminator."));
    }
    let num_u_blocks = i64::from(doc.counts.num_u_blocks);
    if declared_end <= (num_u_blocks - 1) * PAGE_SIZE || declared_end > num_u_blocks * PAGE_SIZE {
        return Err(Error::invalid_data("Sparse-fidx mount end disagrees with the header ublock count."));
    }

    let (page_indices, anchors) = read_page_anchors(doc)?;
    let messages = RestoreMessages {
        offset_disagrees: "NAPS sparse logical offset disagrees with STD",
        alias_must_be_earlier: "Sparse-fidx alias must reference an earlier payload block.",
        coverage_short: "NAPS sparse logical coverage does not reach the exact fidx mount end.",
    };
    let (restored, starts) = restore_pages(&stds, &anchors, blocks, walked_end, declared_end, &messages)?;
    check_page_table(&stds, &starts, &page_indices)?;

    let payload_starts: HashSet<i64> = starts.iter().copied().collect();
    let hole_starts: HashSet<i64> =
        restored.iter().filter(|block| block.is_zero_hole).map(|block| block.uncompressed_offset).collect();
    let mut previous_offset: u64 = 0;
    for i in 0..doc.file_offsets.len().saturating_sub(1) {
        let file = &doc.file_offsets[i];
        let offset = file.uncompressed_offset_start as i64;
        let is_boundary =
            if file.r#type == SPARSE_MARKER { hole_starts.contains(&offset) } else { payload_starts.contains(&offset) };
        if file.uncompressed_offset_start < previous_offset
            || file.uncompressed_offset_start > declared_end as u64
            || !is_boundary
        {
            return Err(Error::invalid_data(
                "NAPS fidx entry disagrees with the restored logical block boundaries.",
            ));
        }
        previous_offset = file.uncompressed_offset_start;
    }
    Ok(restored)
}
