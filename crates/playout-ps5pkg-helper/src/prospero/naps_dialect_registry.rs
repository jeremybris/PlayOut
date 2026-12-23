// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/NapsDialectRegistry.cs.
//
//! Picks the interpretation of a NAPS layout. Several dialects can read the same bytes; when they disagree about
//! what a read would return, a probe of the inner PFS metadata decides.

use std::cell::Cell;

use super::inner_image_reader::{walk_blocks_core, InnerBlock, ReadRegion};
use super::inner_mount_stream::InnerMountStream;
use super::inner_pfs_reader;
use super::naps_indexed_logical_map;
use super::naps_sparse_fidx_dialect;
use crate::dotnet::{Error, ErrorKind, PResult};

/// A normalized map and the evidence used to select its interpretation.
#[derive(Debug, Clone)]
pub struct NapsBlockPlan {
    #[allow(dead_code)] // which interpretation was chosen; the engine's tools print it, the tests check it
    pub dialect: String,
    pub blocks: Vec<InnerBlock>,
    #[allow(dead_code)] // the engine's own tools print these; the helper keeps them for its tests
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Copy)]
enum Dialect {
    /// "compatible-coffset-v1" (`native_spans` false) and "native-span-v1" (true).
    Coffset { native_spans: bool },
    /// "indexed-coffset-v1"
    IndexedCoffset,
    /// "sparse-fidx-v1"
    SparseFidx,
}

impl Dialect {
    fn id(self) -> &'static str {
        match self {
            Dialect::Coffset { native_spans: false } => "compatible-coffset-v1",
            Dialect::Coffset { native_spans: true } => "native-span-v1",
            Dialect::IndexedCoffset => "indexed-coffset-v1",
            Dialect::SparseFidx => naps_sparse_fidx_dialect::ID,
        }
    }

    fn decode(self, naps: &[u8], source_length: i64) -> PResult<Vec<InnerBlock>> {
        match self {
            Dialect::Coffset { native_spans } => walk_blocks_core(naps, source_length, native_spans),
            Dialect::IndexedCoffset => {
                naps_indexed_logical_map::restore(naps, &walk_blocks_core(naps, source_length, false)?)
            }
            Dialect::SparseFidx => naps_sparse_fidx_dialect::decode(naps, source_length),
        }
    }
}

const DIALECTS: [Dialect; 3] =
    [Dialect::Coffset { native_spans: false }, Dialect::Coffset { native_spans: true }, Dialect::IndexedCoffset];

/// Dialects consulted only after every established dialect above has declined. Keeping them out of [`DIALECTS`]
/// makes the non-regression property structural rather than empirical: a package the established dialects read
/// produces a candidate before this list is ever reached, so it keeps the exact dialect and the exact bytes.
const LAST_RESORT_DIALECTS: [Dialect; 1] = [Dialect::SparseFidx];

/// Decodes with one dialect and checks its coverage against the exact mount end, when the layout declares one.
/// `Ok(Err(message))` is a decline (an `InvalidDataException` in the original, which the selection records).
fn try_dialect(
    dialect: Dialect,
    naps: &[u8],
    source_length: i64,
    declared_end: Option<i64>,
) -> PResult<Result<Vec<InnerBlock>, String>> {
    let attempt = (|| -> PResult<Vec<InnerBlock>> {
        let blocks = dialect.decode(naps, source_length)?;
        let end = naps_indexed_logical_map::walked_end(&blocks)?;
        if let Some(expected) = declared_end.filter(|&expected| end != expected) {
            return Err(Error::invalid_data(format!(
                "Logical coverage {end} disagrees with the exact NAPS fidx mount end {expected}."
            )));
        }
        Ok(blocks)
    })();
    match attempt {
        Ok(blocks) => Ok(Ok(blocks)),
        Err(error) if error.is_invalid_data() => Ok(Err(error.message)),
        Err(error) => Err(error),
    }
}

/// Selects the block map of a NAPS layout. `probe` validates a candidate against the inner PFS metadata; it is only
/// called when two dialects produce maps that would read differently.
pub fn select(
    naps: &[u8],
    source_length: i64,
    probe: Option<&dyn Fn(&[InnerBlock]) -> PResult<()>>,
) -> PResult<NapsBlockPlan> {
    let mut diagnostics: Vec<String> = Vec::new();
    let mut candidates: Vec<(&'static str, Vec<InnerBlock>)> = Vec::new();
    let declared_end = naps_indexed_logical_map::read_mount_end(naps)?;
    for dialect in DIALECTS {
        match try_dialect(dialect, naps, source_length, declared_end)? {
            Ok(blocks) => candidates.push((dialect.id(), blocks)),
            Err(message) => diagnostics.push(format!("{}: {}", dialect.id(), message)),
        }
    }
    if candidates.is_empty() {
        for dialect in LAST_RESORT_DIALECTS {
            match try_dialect(dialect, naps, source_length, declared_end)? {
                Ok(blocks) => candidates.push((dialect.id(), blocks)),
                Err(message) => diagnostics.push(format!("{}: {}", dialect.id(), message)),
            }
        }
    }
    if candidates.iter().skip(1).any(|candidate| !equivalent(&candidates[0].1, &candidate.1)) {
        let Some(probe) = probe else {
            return Err(Error::invalid_data("Ambiguous NAPS interpretations require a PFS metadata probe."));
        };
        for i in (0..candidates.len()).rev() {
            match probe(&candidates[i].1) {
                Ok(()) => {}
                // `catch (Exception ex) when (ex is IOException or InvalidDataException or ArgumentException or
                // OverflowException)`
                Err(error)
                    if error.is_io()
                        || error.is_invalid_data()
                        || error.is_argument()
                        || error.kind == ErrorKind::Overflow =>
                {
                    diagnostics.push(format!("{}: PFS probe: {}", candidates[i].0, error.message));
                    candidates.remove(i);
                }
                Err(error) => return Err(error),
            }
        }
        if candidates.iter().skip(1).any(|candidate| !equivalent(&candidates[0].1, &candidate.1)) {
            return Err(Error::invalid_data(
                "Ambiguous NAPS interpretations: incompatible maps both passed PFS metadata validation.",
            ));
        }
    }
    if candidates.is_empty() {
        return Err(Error::invalid_data(format!(
            "No supported NAPS interpretation. {}",
            diagnostics.join(" | ")
        )));
    }
    for equivalent in candidates.iter().skip(1) {
        diagnostics.push(format!("{}: equivalent logical map.", equivalent.0));
    }
    let (dialect, blocks) = candidates.swap_remove(0);
    Ok(NapsBlockPlan { dialect: dialect.to_string(), blocks, diagnostics })
}

/// Compare what a read returns, ignoring RUN bookkeeping and encoded bytes of zero spans.
fn equivalent(left: &[InnerBlock], right: &[InnerBlock]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    (0..left.len()).all(|i| normalize(left, i) == normalize(right, i))
}

fn normalize(blocks: &[InnerBlock], index: usize) -> InnerBlock {
    let mut b = blocks[index];
    if b.is_alias
        && (b.source_block_index < 0
            || b.source_block_index as usize >= index
            || blocks[b.source_block_index as usize].uncompressed_length < b.uncompressed_length)
    {
        b.is_zero_hole = true;
    }
    if b.is_zero_hole {
        return InnerBlock::zero_hole(b.uncompressed_offset, b.uncompressed_length);
    }
    InnerBlock {
        run_index: -1,
        even_compressed_length: if b.is_kraken { b.even_compressed_length } else { 0 },
        compressed_length: if !b.is_kraken && !b.is_alias { b.uncompressed_length } else { b.compressed_length },
        ..b
    }
}

/// Validates a candidate map by listing the inner PFS through it: a map that is wrong sends the reader into bytes
/// that are not PFS metadata. `superblock_hint` is the inner superblock's mount offset when known (-1 otherwise).
pub fn probe_pfs(
    blocks: &[InnerBlock],
    source_length: i64,
    read: &ReadRegion<'_>,
    superblock_hint: i64,
) -> PResult<()> {
    // Bound detection work even when a bad interpretation sends the PFS scanner through payload blocks. This is a
    // probe budget, not a limit on normal package enumeration.
    let remaining = Cell::new(32i64 * 1024 * 1024);
    let read_probe = |offset: i64, length: i32| -> PResult<Vec<u8>> {
        if i64::from(length) > remaining.get() {
            return Err(Error::not_supported(
                "NAPS interpretation remains ambiguous: metadata probe exceeded its 32 MiB source-read budget.",
            ));
        }
        remaining.set(remaining.get() - i64::from(length));
        read(offset, length)
    };
    let mut mount = InnerMountStream::new(blocks, source_length, Box::new(read_probe))?;
    let entries = inner_pfs_reader::enumerate_stream(&mut mount, superblock_hint, false)?;
    if !entries.iter().any(|e| e.is_directory && e.path == "/uroot") {
        return Err(Error::unsupported("NAPS metadata probe found no /uroot directory."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(compressed_offset: i64, compressed_length: i32, uncompressed_offset: i64, length: i32) -> InnerBlock {
        InnerBlock {
            compressed_offset,
            compressed_length,
            even_compressed_length: 5,
            uncompressed_offset,
            uncompressed_length: length,
            is_kraken: false,
            is_zero_hole: false,
            is_alias: false,
            source_block_index: -1,
            run_index: 3,
            kraken_flags: 0,
        }
    }

    #[test]
    fn equivalence_ignores_run_bookkeeping_and_stored_lengths() {
        let a = [block(0, 100, 0, 100)];
        let mut other = block(0, 0, 0, 100);
        other.run_index = 9;
        other.even_compressed_length = 77;
        assert!(equivalent(&a, &[other]));
        assert!(!equivalent(&a, &[block(4, 100, 0, 100)]));
        assert!(!equivalent(&a, &[]));
    }

    #[test]
    fn an_alias_without_a_usable_source_reads_as_a_hole() {
        let mut alias = block(0, 0, 100, 100);
        alias.is_alias = true;
        let hole = InnerBlock::zero_hole(100, 100);
        assert!(equivalent(&[block(0, 100, 0, 100), alias], &[block(0, 100, 0, 100), hole]));

        // A source that is shorter than the alias cannot back it either.
        let mut short_source_alias = alias;
        short_source_alias.source_block_index = 0;
        short_source_alias.uncompressed_length = 200;
        assert!(equivalent(
            &[block(0, 100, 0, 100), short_source_alias],
            &[block(0, 100, 0, 100), InnerBlock::zero_hole(100, 200)]
        ));
    }

    #[test]
    fn a_layout_too_short_for_a_header_is_an_argument_error() {
        let error = select(&[0u8; 8], 0, None).unwrap_err();
        assert!(error.is_argument());
        assert_eq!(error.message, "NAPS header needs 16 bytes. (Parameter 'header')");
    }
}
