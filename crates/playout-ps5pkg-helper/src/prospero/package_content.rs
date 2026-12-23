// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/ProsperoPackageContent.cs (the readers; the package
// verifier in the same file belongs to the engine's own command line and has no caller in the helper).
//
//! Opens a finalized debug package's payload: derives the keys from the content id and the passcode, reads the NAPS
//! layout and the inner image out of the outer PFS, and rebuilds (or lazily serves) the inner mount.

use std::cell::RefCell;
use std::rc::Rc;

use super::crypto::{compute_ekpfs, derive_outer_pfs_xts_keys, AesXts};
use super::inner_image_reader::{self, InnerBlock};
use super::inner_mount_stream::InnerMountStream;
use super::inner_pfs_reader::{self, Entry};
use super::naps_dialect_registry::{self, NapsBlockPlan};
use super::outer_pfs_reader::{self, OuterPfsReader};
use super::package_reader::{self, ProsperoCntEntry, ProsperoPackageInspection, ProsperoPackageKind};
use crate::dotnet::{
    array_len, checked_add, checked_i32, checked_i64_from_u64, get_full_path, read_u64_le, slice, Error, ErrorKind, PResult, PackageFile,
};

/// The passcode a package is made with when its maker gives none (`Gp5Constants.DefaultPasscode`).
pub const DEFAULT_PASSCODE: &str = "00000000000000000000000000000000";

/// Keyed payload of a package, rebuilt in memory.
///
/// PORT-NOTE: the C# record also keeps the decrypted `pfs_image.dat` (`InnerImage`) and the NAPS blob alive next to
/// the mount. Nothing in the helper reads them once the mount is rebuilt, so they are dropped here, which halves the
/// memory an extraction holds.
pub struct ProsperoDecodedPackage {
    pub mount: Vec<u8>,
    #[allow(dead_code)] // the block map and the ICV verdict describe the decode; the helper's tests read them
    pub blocks: NapsBlockPlan,
    #[allow(dead_code)]
    pub outer_pfs_icv_valid: bool,
}

/// Lazy, file-backed decode result for multi-GB packages: the outer PFS is opened once and the inner mount is served
/// on demand through [`InnerMountStream`]. Neither the inner image nor the mount is materialized in memory, and no
/// temporary mount file is written. `entries` is enumerated from the inner-PFS metadata only, so it never reads the
/// file data. Dropping the value releases the package file.
pub struct ProsperoFileBackedPackage {
    pub blocks: NapsBlockPlan,
    pub inner_image_length: i64,
    #[allow(dead_code)] // describes the decode; the helper's tests read it
    pub mount_length: i64,
    #[allow(dead_code)]
    pub outer_pfs_icv_valid: bool,
    pub entries: Vec<Entry>,
    pfs: OuterPfsReader,
    xts: AesXts,
}

impl ProsperoFileBackedPackage {
    /// Open a fresh lazy view of the reconstructed inner mount.
    pub fn open_mount(&self) -> PResult<InnerMountStream<'_>> {
        InnerMountStream::new(
            &self.blocks.blocks,
            self.inner_image_length,
            Box::new(move |offset, length| self.read_inner_image_region(offset, length)),
        )
    }

    /// Decrypt and return an arbitrary `pfs_image.dat` region on demand.
    pub fn read_inner_image_region(&self, offset: i64, length: i32) -> PResult<Vec<u8>> {
        self.pfs.read_inner_image_region(&self.xts, offset, length)
    }
}

fn open_package(package_path: &str) -> PResult<Rc<RefCell<PackageFile>>> {
    Ok(Rc::new(RefCell::new(PackageFile::open(&get_full_path(package_path)?)?)))
}

fn content_id_is_usable(inspection: &ProsperoPackageInspection) -> bool {
    inspection.cnt.content_id.chars().count() == 36
}

fn derive_xts(inspection: &ProsperoPackageInspection, passcode: Option<&str>, seed: &[u8]) -> PResult<AesXts> {
    let ekpfs = compute_ekpfs(&inspection.cnt.content_id, passcode.unwrap_or(DEFAULT_PASSCODE))?;
    let (tweak, data) = derive_outer_pfs_xts_keys(&ekpfs, seed)?;
    AesXts::new(&data, &tweak)
}

/// Decode a finalized-debug package lazily: open the outer PFS once (using the FIH superblock hint so a multi-GB
/// image is not scanned linearly) and serve the inner mount on demand. No temporary mount file is written, and
/// enumerating the result touches only the inner-PFS metadata blocks, so listing a multi-GB package is fast.
pub fn read_file_backed(
    package_path: &str,
    passcode: Option<&str>,
    repair_truncated_offsets: bool,
) -> PResult<ProsperoFileBackedPackage> {
    let inspection = package_reader::read(package_path)?;
    let Some(fih) = inspection.fih.clone() else {
        return Err(Error::invalid_data("The package has no finalized FIH/PFS payload."));
    };
    if inspection.kind != ProsperoPackageKind::FinalizedDebug {
        return Err(Error::invalid_data("The file-backed reader supports finalized debug packages only."));
    }
    if !content_id_is_usable(&inspection) {
        return Err(Error::invalid_data("The package CNT has no usable content ID for outer-PFS key derivation."));
    }

    let stream = open_package(package_path)?;
    let pfs_offset = checked_i64_from_u64(fih.pfs_offset)?;
    let pfs_size = checked_i64_from_u64(fih.pfs_size)?;
    let hint = read_outer_superblock_index_hint(&stream, pfs_size)?;
    let pfs = OuterPfsReader::open(Rc::clone(&stream), pfs_offset, pfs_size, hint)?;
    let xts = derive_xts(&inspection, passcode, &pfs.seed)?;

    let naps = pfs.read_naps(&xts)?;
    let inner_length = pfs.inner_image_length();
    let read_region = |offset: i64, length: i32| pfs.read_inner_image_region(&xts, offset, length);
    let probe = |candidate: &[InnerBlock]| -> PResult<()> {
        naps_dialect_registry::probe_pfs(candidate, inner_length, &read_region, read_inner_superblock_hint(&stream)?)
    };
    let blocks = naps_dialect_registry::select(&naps, inner_length, Some(&probe))?;
    let mount_length = inner_image_reader::mount_size(&blocks.blocks);

    let entries = {
        let mut mount = InnerMountStream::new(&blocks.blocks, inner_length, Box::new(read_region))?;
        inner_pfs_reader::enumerate_stream(&mut mount, read_inner_superblock_hint(&stream)?, repair_truncated_offsets)?
    };

    let outer_pfs_icv_valid = pfs.verify_superblock_icv();
    Ok(ProsperoFileBackedPackage {
        blocks,
        inner_image_length: inner_length,
        mount_length,
        outer_pfs_icv_valid,
        entries,
        pfs,
        xts,
    })
}

/// True when a finalized-debug package's decoded inner mount is too large to materialize in memory (its uncompressed
/// size exceeds `int.MaxValue`), so callers must use [`read_file_backed`]. The compressed PFS size is not a reliable
/// proxy: a ~1.3 GiB package can decode to a ~3.5 GiB mount and would otherwise fail the in-memory size check.
pub fn requires_file_backed(package_path: &str, passcode: Option<&str>) -> PResult<bool> {
    let inspection = package_reader::read(package_path)?;
    let Some(fih) = inspection.fih.clone() else {
        return Ok(false);
    };
    if inspection.kind != ProsperoPackageKind::FinalizedDebug {
        return Ok(false);
    }
    if fih.pfs_size > (1u64 << 31) {
        return Ok(true);
    }
    if !content_id_is_usable(&inspection) {
        return Ok(false);
    }
    let measured = (|| -> PResult<bool> {
        let stream = open_package(package_path)?;
        let pfs_offset = checked_i64_from_u64(fih.pfs_offset)?;
        let pfs_size = checked_i64_from_u64(fih.pfs_size)?;
        // `(long)fih.PfsSize`
        let hint = read_outer_superblock_index_hint(&stream, fih.pfs_size as i64)?;
        let pfs = OuterPfsReader::open(Rc::clone(&stream), pfs_offset, pfs_size, hint)?;
        let xts = derive_xts(&inspection, passcode, &pfs.seed)?;
        let naps = pfs.read_naps(&xts)?;
        let inner_length = pfs.inner_image_length();
        let read_region = |offset: i64, length: i32| pfs.read_inner_image_region(&xts, offset, length);
        let probe = |candidate: &[InnerBlock]| -> PResult<()> {
            naps_dialect_registry::probe_pfs(
                candidate,
                inner_length,
                &read_region,
                read_inner_superblock_hint(&stream)?,
            )
        };
        let plan = naps_dialect_registry::select(&naps, inner_length, Some(&probe))?;
        Ok(inner_image_reader::mount_size(&plan.blocks) > i64::from(i32::MAX))
    })();
    match measured {
        Ok(result) => Ok(result),
        // `catch (Exception ex) when (ex is IOException or InvalidDataException or CryptographicException or
        // NotSupportedException or ArgumentException)`: let the normal path surface the real error.
        Err(error)
            if error.is_io()
                || error.is_invalid_data()
                || error.is_argument()
                || matches!(error.kind, ErrorKind::Cryptographic | ErrorKind::NotSupported) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Derive the outer-PFS superblock block index from the FIH header field at 0x20 (`0x10000 + superblockOffset`), or
/// -1 when it is absent/implausible. The hint only speeds up [`OuterPfsReader::open`]; a wrong hint falls back to a
/// full scan.
fn read_outer_superblock_index_hint(stream: &Rc<RefCell<PackageFile>>, pfs_size: i64) -> PResult<i32> {
    let mut header = [0u8; 0x60];
    stream.borrow_mut().read_exactly_at(0, &mut header)?;
    let field = read_u64_le(&header, 0x20);
    if field < outer_pfs_reader::BLOCK_SIZE as u64 {
        return Ok(-1);
    }
    let offset = (field as i64).wrapping_sub(outer_pfs_reader::BLOCK_SIZE);
    if offset % outer_pfs_reader::BLOCK_SIZE != 0 {
        return Ok(-1);
    }
    let index = offset / outer_pfs_reader::BLOCK_SIZE;
    let block_count = (pfs_size / outer_pfs_reader::BLOCK_SIZE) as i32;
    Ok(if index >= 0 && index < i64::from(block_count) { index as i32 } else { -1 })
}

/// Derive the inner-PFS superblock logical mount offset from the FIH metadata-base field at 0x50 (a 64 KiB block
/// count), or -1 when absent. A wrong/absent hint falls back to a scan.
fn read_inner_superblock_hint(stream: &Rc<RefCell<PackageFile>>) -> PResult<i64> {
    let mut header = [0u8; 0x58];
    stream.borrow_mut().read_exactly_at(0, &mut header)?;
    let blocks = read_u64_le(&header, 0x50);
    Ok(if blocks > 0 { (blocks as i64).wrapping_mul(inner_pfs_reader::BLOCK_SIZE) } else { -1 })
}

/// Decode a package's payload into memory.
///
/// PORT-NOTE: the C# `Read` takes an optional reference (base) package for patch packages and hands a patch to
/// `ReadPatch`, whose first check fails when no reference is given. The helper never has one to give
/// (`SonyEnginePackageAccess` calls `Read(path, passcode)`), so a patch always ends at that check; the
/// reconstruction behind it (`ProsperoPatchRelocation`, `ReconstructRunEncryptedMount`) can never run here and is
/// not carried over.
pub fn read(package_path: &str, passcode: Option<&str>) -> PResult<ProsperoDecodedPackage> {
    let inspection = package_reader::read(package_path)?;
    let Some(fih) = inspection.fih.clone() else {
        return Err(Error::invalid_data("The package has no finalized FIH/PFS payload."));
    };
    if inspection.kind == ProsperoPackageKind::FinalizedPatchDebug {
        return Err(Error::invalid_data("Patch payload reconstruction requires the base/reference package path."));
    }
    if inspection.kind == ProsperoPackageKind::FinalizedRetail {
        return Err(Error::invalid_data(
            "Encrypted payload: key required (retail payload keys are not available to this clean-room reader).",
        ));
    }
    if !content_id_is_usable(&inspection) {
        return Err(Error::invalid_data("The package CNT has no usable content ID for outer-PFS key derivation."));
    }

    let stream = open_package(package_path)?;
    let pfs = OuterPfsReader::open(
        Rc::clone(&stream),
        checked_i64_from_u64(fih.pfs_offset)?,
        checked_i64_from_u64(fih.pfs_size)?,
        -1,
    )?;
    let xts = derive_xts(&inspection, passcode, &pfs.seed)?;
    let naps = pfs.read_naps(&xts)?;
    let image = pfs.read_inner_image(&xts)?;
    let image_length = image.len() as i64;
    let read_region = |offset: i64, length: i32| -> PResult<Vec<u8>> {
        // `image.AsSpan(checked((int)offset), length).ToArray()`
        Ok(slice(&image, i64::from(checked_i32(offset)?), i64::from(length))?.to_vec())
    };
    let probe = |candidate: &[InnerBlock]| -> PResult<()> {
        naps_dialect_registry::probe_pfs(candidate, image_length, &read_region, read_inner_superblock_hint(&stream)?)
    };
    let blocks = naps_dialect_registry::select(&naps, image_length, Some(&probe))?;
    let mount = inner_image_reader::reconstruct_mount(&image, &blocks.blocks)?;
    Ok(ProsperoDecodedPackage { mount, blocks, outer_pfs_icv_valid: pfs.verify_superblock_icv() })
}

/// The stored bytes of one CNT entry (`length` bytes of it when given, else its declared size).
pub fn read_cnt_entry(
    package_path: &str,
    inspection: &ProsperoPackageInspection,
    entry: &ProsperoCntEntry,
    length: Option<i64>,
) -> PResult<Vec<u8>> {
    let cnt_base = match &inspection.fih {
        None => 0,
        Some(fih) => checked_i64_from_u64(fih.cnt_offset)?,
    };
    let start = checked_add(cnt_base, i64::from(entry.data_offset))?;
    let size = length.unwrap_or(i64::from(entry.data_size));
    let mut stream = PackageFile::open(&get_full_path(package_path)?)?;
    if start < 0 || size < 0 || size > stream.len() - start {
        return Err(Error::invalid_data(format!("CNT entry 0x{:08X} is outside the package.", entry.id)));
    }
    let mut result = vec![0u8; array_len(size)?];
    stream.read_exactly_at(start, &mut result)?;
    Ok(result)
}
