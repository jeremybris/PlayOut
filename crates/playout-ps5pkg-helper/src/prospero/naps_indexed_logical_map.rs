// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/NapsIndexedLogicalMap.cs.
//
//! Restores whole-page sparse slots omitted from the STD stream. STD logical offsets retain only 18 bits, so an
//! inter-file 256 KiB gap is invisible to consecutive-STD delta arithmetic. The u2c acceleration table supplies
//! absolute page anchors; fidx independently checks the resulting file boundaries and exact mount end. Payload block
//! lengths are never inflated.

use std::collections::{HashMap, HashSet};

use super::inner_image_reader::InnerBlock;
use super::naps_layout::{self, NapsCblockInfoEntry, NapsLayoutDocument, FILE_OFFSET_STRIDE};
use crate::dotnet::{checked_add, checked_i64_from_u64, slice, Error, PResult};

pub(super) const PAGE_SIZE: i64 = 0x40000;

/// The mount end the fidx sentinel declares, when the sentinel carries the exact-end marker (0x40).
pub(super) fn read_mount_end(naps: &[u8]) -> PResult<Option<i64>> {
    let counts = naps_layout::decode_header(naps)?;
    let section = naps_layout::section_map(&counts).uncompressed_offset_start_by_file_idx;
    let offset = section.offset + (i64::from(counts.num_files) - 1) * i64::from(FILE_OFFSET_STRIDE);
    if offset < 0 || offset > naps.len() as i64 - i64::from(FILE_OFFSET_STRIDE) {
        return Err(Error::invalid_data("NAPS fidx mount sentinel lies outside the layout."));
    }
    let sentinel = naps_layout::decode_file_offset_entry(slice(
        naps,
        i64::from(offset as i32),
        i64::from(FILE_OFFSET_STRIDE),
    )?)?;
    if sentinel.r#type == 0x40 {
        Ok(Some(checked_i64_from_u64(sentinel.uncompressed_offset_start)?))
    } else {
        Ok(None)
    }
}

/// `blocks[^1].UncompressedOffset + blocks[^1].UncompressedLength`.
pub(super) fn walked_end(blocks: &[InnerBlock]) -> PResult<i64> {
    let last = blocks.last().ok_or_else(Error::list_index_out_of_range)?;
    Ok(last.uncompressed_offset.wrapping_add(i64::from(last.uncompressed_length)))
}

/// The STD records of a layout, each with its index in the CblockInfo table.
pub(super) fn std_entries(doc: &NapsLayoutDocument) -> Vec<(NapsCblockInfoEntry, i32)> {
    doc.cblock_infos
        .iter()
        .enumerate()
        .filter(|(_, entry)| !entry.is_run_base)
        .map(|(index, entry)| (*entry, index as i32))
        .collect()
}

/// The u2c acceleration table: for every logical 256 KiB page the index of the STD record that starts it, plus the
/// page offset each such record is anchored to.
pub(super) fn read_page_anchors(doc: &NapsLayoutDocument) -> PResult<(Vec<i32>, HashMap<i32, i64>)> {
    let mut anchors: HashMap<i32, i64> = HashMap::new();
    let mut page_indices = vec![0i32; doc.counts.num_u_blocks.max(0) as usize];
    let mut previous_index: i32 = -1;
    for page in 0..page_indices.len() {
        let group = doc.cblock_info_offset_by_ublock.get(page / 8).ok_or_else(Error::list_index_out_of_range)?;
        let index = i64::from(group.info_offset_9b_base)
            + if page % 8 == 0 { 0 } else { i64::from(group.delta_from_base[page % 8 - 1]) };
        if index < i64::from(previous_index)
            || index >= doc.cblock_infos.len() as i64
            || doc.cblock_infos[index as usize].is_run_base
        {
            return Err(Error::invalid_data(format!("Invalid NAPS u2c STD anchor for logical page {page}.")));
        }
        previous_index = index as i32;
        page_indices[page] = index as i32;
        anchors.insert(index as i32, page as i64 * PAGE_SIZE);
    }
    Ok((page_indices, anchors))
}

/// What differs between the two readers that restore sparse pages.
pub(super) struct RestoreMessages {
    pub offset_disagrees: &'static str,
    pub alias_must_be_earlier: &'static str,
    pub coverage_short: &'static str,
}

/// Re-lays the walked blocks on the absolute page anchors, inserting a 256 KiB zero hole for every page the STD
/// stream left out. Returns the restored blocks and the logical start of every STD record (the terminator's start is
/// the mount end).
pub(super) fn restore_pages(
    stds: &[(NapsCblockInfoEntry, i32)],
    anchors: &HashMap<i32, i64>,
    blocks: &[InnerBlock],
    walked_end: i64,
    declared_end: i64,
    messages: &RestoreMessages,
) -> PResult<(Vec<InnerBlock>, Vec<i64>)> {
    let mut restored: Vec<InnerBlock> = Vec::with_capacity(blocks.len());
    let mut starts = vec![0i64; stds.len()];
    let mut source_indices = vec![0i32; blocks.len()];
    let mut shift: i64 = 0;
    for i in 0..stds.len() {
        let original = if i < blocks.len() { blocks[i].uncompressed_offset } else { walked_end };
        let mut logical = checked_add(original, shift)?;
        if let Some(&minimum) = anchors.get(&stds[i].1).filter(|&&minimum| logical < minimum) {
            let gap = ((minimum - logical + PAGE_SIZE - 1) / PAGE_SIZE) * PAGE_SIZE;
            if gap > declared_end - walked_end - shift {
                return Err(Error::invalid_data(
                    "NAPS u2c anchors demand more sparse pages than the fidx mount allows.",
                ));
            }
            let mut added: i64 = 0;
            while added < gap {
                restored.push(InnerBlock::zero_hole(logical + added, PAGE_SIZE as i32));
                added += PAGE_SIZE;
            }
            shift += gap;
            logical += gap;
        }
        if (logical & (PAGE_SIZE - 1)) != i64::from(stds[i].0.uoffset_start) {
            return Err(Error::invalid_data(format!("{} {}.", messages.offset_disagrees, stds[i].1)));
        }
        starts[i] = logical;
        if i == blocks.len() {
            break;
        }
        let block = blocks[i];
        let mut owner = block.source_block_index;
        if block.is_alias && owner >= 0 {
            if owner as usize >= i {
                return Err(Error::invalid_data(messages.alias_must_be_earlier));
            }
            owner = source_indices[owner as usize];
        }
        source_indices[i] = restored.len() as i32;
        restored.push(InnerBlock { uncompressed_offset: logical, source_block_index: owner, ..block });
    }
    if starts.last().copied() != Some(declared_end) {
        return Err(Error::invalid_data(messages.coverage_short));
    }
    Ok((restored, starts))
}

/// Check the entire acceleration table, not only the entries that introduced gaps.
pub(super) fn check_page_table(
    stds: &[(NapsCblockInfoEntry, i32)],
    starts: &[i64],
    page_indices: &[i32],
) -> PResult<()> {
    let mut first_std = 0usize;
    for (page, &page_index) in page_indices.iter().enumerate() {
        while first_std + 1 < starts.len() && starts[first_std] < page as i64 * PAGE_SIZE {
            first_std += 1;
        }
        if stds[first_std].1 != page_index {
            return Err(Error::invalid_data(format!(
                "NAPS u2c page {page} disagrees with the restored STD boundaries."
            )));
        }
    }
    Ok(())
}

pub(super) fn restore(naps: &[u8], blocks: &[InnerBlock]) -> PResult<Vec<InnerBlock>> {
    let walked_end = walked_end(blocks)?;
    let declared_end = read_mount_end(naps)?.unwrap_or(0);
    if declared_end <= walked_end || (declared_end - walked_end) % PAGE_SIZE != 0 {
        return Err(Error::invalid_data(
            "Indexed NAPS map requires an exact fidx mount sentinel and missing whole logical pages.",
        ));
    }
    let doc = naps_layout::parse(naps)?;
    let stds = std_entries(&doc);
    if stds.len() != blocks.len() + 1 {
        return Err(Error::invalid_data("Indexed NAPS map requires one STD per payload block and a terminator."));
    }
    let num_u_blocks = i64::from(doc.counts.num_u_blocks);
    if declared_end <= (num_u_blocks - 1) * PAGE_SIZE || declared_end > num_u_blocks * PAGE_SIZE {
        return Err(Error::invalid_data("Indexed NAPS fidx mount end disagrees with the header ublock count."));
    }

    let (page_indices, anchors) = read_page_anchors(&doc)?;
    let messages = RestoreMessages {
        offset_disagrees: "NAPS indexed logical offset disagrees with STD",
        alias_must_be_earlier: "Indexed NAPS alias must reference an earlier payload block.",
        coverage_short: "NAPS indexed logical coverage does not reach the exact fidx mount end.",
    };
    let (restored, starts) = restore_pages(&stds, &anchors, blocks, walked_end, declared_end, &messages)?;
    check_page_table(&stds, &starts, &page_indices)?;

    let boundaries: HashSet<i64> = starts.iter().copied().collect();
    let mut previous_offset: u64 = 0;
    for file in &doc.file_offsets {
        if file.uncompressed_offset_start < previous_offset
            || file.uncompressed_offset_start > declared_end as u64
            || !boundaries.contains(&(file.uncompressed_offset_start as i64))
        {
            return Err(Error::invalid_data(
                "NAPS fidx entry disagrees with the restored logical block boundaries.",
            ));
        }
        previous_offset = file.uncompressed_offset_start;
    }
    Ok(restored)
}
