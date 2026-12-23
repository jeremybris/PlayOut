// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from PS5PKGTool (c) pearlxcore, GPL-3.0: PS5PKGTool.Core/Parsers/SonyPkgReader.cs.
//
//! Reads the public CNT/FIH metadata layer of a Sony PS5 package. Parsing is delegated to the package engine; this
//! module only maps the engine inspection onto PS5PKGTool's package model.
//!
//! PORT-NOTE: `CountIndexedFiles` and `ReadEntryBytes` have no caller in the helper and are not carried over.

use std::rc::Rc;

use crate::dotnet::{
    file_length, get_full_path, is_null_or_white_space, read_u16_le, read_u64_le, Error, ErrorKind, PResult,
    PackageFile,
};
use crate::prospero::package_reader::{self, ProsperoCntEntry, ProsperoPackageKind};
use crate::sony_engine_package_access::SonyEnginePackageAccess;
use crate::sony_pkg_models::{
    SonyPfsAccessState, SonyPfsSummary, SonyPkgEntry, SonyPkgKind, SonyPkgSegment, SonyPkgSummary,
};

const BLOCK_SIZE: u32 = 0x10000;
const CNT_HEADER_SIZE: i64 = 0x5A0;
const FIH_HEADER_PROBE_SIZE: usize = 0x60;

const CNT_MAGIC: [u8; 4] = [0x7F, b'C', b'N', b'T'];
const FIH_MAGIC: [u8; 4] = [0x7F, b'F', b'I', b'H'];

/// Whether the file starts like a PS5 package (a CNT container or a finalized FIH image). A file that cannot be
/// opened is not one.
pub fn is_sony_package(path: &str) -> PResult<bool> {
    let looked = (|| -> PResult<bool> {
        let mut stream = PackageFile::open(path)?;
        let mut magic = [0u8; 4];
        if stream.len() < magic.len() as i64 || stream.read_at(0, &mut magic)? != magic.len() {
            return Ok(false);
        }
        Ok(magic == CNT_MAGIC || magic == FIH_MAGIC)
    })();
    match looked {
        // `catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)`
        Err(error) if error.is_io() || error.kind == ErrorKind::UnauthorizedAccess => Ok(false),
        other => other,
    }
}

/// Describes a package. `debug_passcode` is the passcode its inner image is read with when its contents are asked
/// for (the default one when `None`).
pub fn read(path: &str, debug_passcode: Option<&str>) -> PResult<SonyPkgSummary> {
    if is_null_or_white_space(Some(path)) {
        return Err(Error::argument(
            "The value cannot be an empty string or composed entirely of whitespace.",
            "path",
        ));
    }
    let full_path = get_full_path(path)?;
    let file_size = file_length(&full_path)?;
    if file_size < 4 {
        return Err(Error::invalid_data("The file is too small to be a PS5 package."));
    }

    let inspection = match package_reader::read(&full_path) {
        Ok(inspection) => inspection,
        Err(error) if error.is_invalid_data() => {
            // Metadata-less finalized images (CntOffset at/after EOF, e.g. retail disc PKGs) are rejected by the
            // engine inspection; describe them from the FIH header alone.
            if let Some(header_only) = try_read_header_only(&full_path, file_size)? {
                return Ok(header_only);
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };

    let kind = map_kind(inspection.kind);
    let fih = inspection.fih.clone();
    let cnt = inspection.cnt.clone();
    let entries: Vec<SonyPkgEntry> = inspection.entries.iter().map(map_entry).collect();
    let segments: Vec<SonyPkgSegment> = inspection
        .segments
        .iter()
        .map(|segment| SonyPkgSegment { name: segment.name.clone(), offset: segment.offset, size: segment.size })
        .collect();
    let access = Rc::new(SonyEnginePackageAccess::from_inspection(&full_path, inspection, debug_passcode)?);

    Ok(SonyPkgSummary {
        kind,
        file_size,
        signed_byte: fih.as_ref().map(|fih| fih.signed_byte),
        format_version: fih.as_ref().map(|fih| fih.format_version),
        pfs_image_offset: fih.as_ref().map_or(0, |fih| fih.pfs_offset),
        pfs_image_size: fih.as_ref().map_or(0, |fih| fih.pfs_size),
        pfs_superblock_offset: 0,
        embedded_cnt_offset: fih.as_ref().map_or(0, |fih| fih.cnt_offset),
        header_flags: u32::from(cnt.flags),
        system_entry_count: cnt.sc_entry_count,
        body_offset: cnt.body_offset,
        body_size: cnt.body_size,
        content_id: cnt.content_id,
        drm_type: cnt.drm_type,
        content_type: cnt.content_type,
        content_flags: cnt.content_flags,
        entries,
        segments,
        nested_pfs: Some(build_nested_pfs(access)),
    })
}

fn try_read_header_only(full_path: &str, file_size: i64) -> PResult<Option<SonyPkgSummary>> {
    if file_size < FIH_HEADER_PROBE_SIZE as i64 {
        return Ok(None);
    }

    let mut header = [0u8; FIH_HEADER_PROBE_SIZE];
    {
        let mut stream = PackageFile::open(full_path)?;
        if stream.len() < header.len() as i64 {
            return Ok(None);
        }
        stream.read_exactly_at(0, &mut header)?;
    }

    if header[..4] != FIH_MAGIC {
        return Ok(None);
    }
    let cnt_offset = read_u64_le(&header, 0x58);
    // Only the metadata-less layout (no embedded CNT header before EOF) is describable from the FIH alone; a compact
    // CNT that simply does not fit is treated the same way, matching the reference reader's bound check.
    if cnt_offset <= (file_size - CNT_HEADER_SIZE).max(0) as u64 {
        return Ok(None);
    }

    let signed_byte = header[0x05];
    let kind = match signed_byte {
        0x00 => SonyPkgKind::FinalizedDebug,
        0x80 => SonyPkgKind::FinalizedRetail,
        _ => return Err(Error::invalid_data(format!("Unknown PS5 FIH signed byte 0x{signed_byte:02X}."))),
    };
    let format_version = read_u16_le(&header, 0x06);
    let pfs_offset = read_u64_le(&header, 0x10);
    let pfs_size = read_u64_le(&header, 0x18);
    let superblock_offset = read_u64_le(&header, 0x20);

    Ok(Some(SonyPkgSummary {
        kind,
        file_size,
        signed_byte: Some(signed_byte),
        format_version: Some(format_version),
        pfs_image_offset: pfs_offset,
        pfs_image_size: pfs_size,
        pfs_superblock_offset: superblock_offset,
        embedded_cnt_offset: cnt_offset,
        header_flags: 0,
        system_entry_count: 0,
        body_offset: 0,
        body_size: 0,
        content_id: String::new(),
        drm_type: 0,
        content_type: 0,
        content_flags: 0,
        entries: Vec::new(),
        segments: Vec::new(),
        nested_pfs: if pfs_size > 0 {
            Some(SonyPfsSummary {
                access_state: if kind == SonyPkgKind::FinalizedRetail {
                    SonyPfsAccessState::EncryptedKeyRequired
                } else {
                    SonyPfsAccessState::UnsupportedLayout
                },
                image_offset: pfs_offset as i64,
                image_size: pfs_size as i64,
                block_size: BLOCK_SIZE,
                status_message: "The package has no embedded CNT metadata; the PFS image cannot be read on PC without the matching key."
                    .to_string(),
                engine_access: None,
            })
        } else {
            None
        },
    }))
}

fn build_nested_pfs(access: Rc<SonyEnginePackageAccess>) -> SonyPfsSummary {
    let fih = access.inspection.fih.clone();
    let image_offset = fih.as_ref().map_or(0, |fih| fih.pfs_offset) as i64;
    let image_size = fih.as_ref().map_or(0, |fih| fih.pfs_size) as i64;
    if fih.is_none() || image_size <= 0 {
        return SonyPfsSummary {
            access_state: SonyPfsAccessState::NotPresent,
            image_offset: 0,
            image_size: 0,
            block_size: 0,
            status_message: "The package has no embedded PFS image.".to_string(),
            engine_access: Some(access),
        };
    }

    // The inner image is decoded lazily by the engine accessor. Describing a package only parses the CNT, so this
    // summary stays cheap and the real state/file list is materialized when the contents are asked for.
    SonyPfsSummary {
        access_state: SonyPfsAccessState::PlaintextIndexed,
        image_offset,
        image_size,
        block_size: BLOCK_SIZE,
        status_message: "Inner image, trophies, activities, and files load when the game is selected.".to_string(),
        engine_access: Some(access),
    }
}

fn map_kind(kind: ProsperoPackageKind) -> SonyPkgKind {
    match kind {
        ProsperoPackageKind::MetadataContainer => SonyPkgKind::MetadataContainer,
        ProsperoPackageKind::FinalizedPatchDebug => SonyPkgKind::FinalizedPatch,
        ProsperoPackageKind::FinalizedRetail => SonyPkgKind::FinalizedRetail,
        ProsperoPackageKind::FinalizedDebug => SonyPkgKind::FinalizedDebug,
    }
}

fn map_entry(entry: &ProsperoCntEntry) -> SonyPkgEntry {
    SonyPkgEntry {
        id: entry.id,
        name_table_offset: entry.name_offset,
        flags1: entry.flags1,
        flags2: entry.flags2,
        data_offset: entry.data_offset,
        data_size: entry.data_size,
        name: entry.display_name(),
    }
}
