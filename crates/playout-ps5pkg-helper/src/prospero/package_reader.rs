// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Containers/ProsperoPackageReader.cs.
//
//! The public CNT/FIH/LIH metadata layer of a PS5 package.

use crate::dotnet::{
    ascii_get_string, checked_add, checked_i64_from_u64, checked_mul, read_u16_be, read_u16_le, read_u32_be,
    read_u32_le, read_u64_be, read_u64_le, utf8_get_string, Error, PResult, PackageFile,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProsperoPackageKind {
    MetadataContainer,
    FinalizedDebug,
    FinalizedRetail,
    FinalizedPatchDebug,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProsperoFihHeader {
    pub signed_byte: u8,
    pub format_version: u16,
    pub pfs_offset: u64,
    pub pfs_size: u64,
    pub cnt_offset: u64,
}

/// Structural fields from the leading layer-image header observed on debug/nwonly patch packages. This describes
/// physical package geometry only; it is not a patch-writer contract.
#[derive(Debug, Clone, PartialEq)]
pub struct ProsperoLihHeader {
    pub format_version: u16,
    pub unknown10_high: u32,
    pub fih_offset: u64,
    pub package_size: u64,
    pub lih_size: u64,
    pub fih_size: u64,
    pub cnt_offset: u64,
    pub cnt_size: u64,
    pub si_offset: u64,
    pub si_size: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProsperoCntHeader {
    pub version: u16,
    pub flags: u16,
    pub unk0c: u32,
    pub entry_count: u32,
    pub sc_entry_count: u16,
    pub entry_count2: u16,
    pub entry_table_offset: u32,
    pub main_ent_data_size: u32,
    pub body_offset: u64,
    pub body_size: u64,
    pub content_id: String,
    pub drm_type: u32,
    pub content_type: u32,
    pub content_flags: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProsperoPackageSegment {
    pub name: String,
    pub offset: i64,
    pub size: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProsperoCntEntry {
    pub id: u32,
    pub name_offset: u32,
    pub flags1: u32,
    pub flags2: u32,
    pub data_offset: u32,
    pub data_size: u32,
    pub name: Option<String>,
}

impl ProsperoCntEntry {
    pub fn is_encrypted(&self) -> bool {
        (self.flags1 & 0x8000_0000) != 0
    }

    pub fn display_name(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        match self.id {
            0x0000_0001 => "digests",
            0x0000_0010 => "entry-keys",
            0x0000_0020 => "image-key",
            0x0000_0080 => "general-digests",
            0x0000_0100 => "metas",
            0x0000_0200 => "entry-names",
            0x0000_040A => "imagedigs.dat",
            0x0000_1001 => "playgo-chunk.dat",
            0x0000_1200 => "icon0.png",
            0x0000_1220 => "pic0.png",
            0x0000_1240 => "snd0.at9",
            0x0000_1280 => "icon0.dds",
            0x0000_12A0 => "pic0.dds",
            0x0000_12C0 => "pic1.dds",
            0x0000_2000 => "param.json",
            0x0000_2010 => "playgo-hash-table.dat",
            0x0000_2011 => "playgo-ficm.dat",
            0x0000_2060 => "pic2.dds",
            _ => "(unnamed)",
        }
        .to_string()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VerificationIssue {
    pub code: String,
    pub message: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VerificationResult {
    pub is_valid: bool,
    pub issues: Vec<VerificationIssue>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProsperoPackageInspection {
    pub path: String,
    pub file_size: i64,
    pub kind: ProsperoPackageKind,
    pub fih: Option<ProsperoFihHeader>,
    pub cnt: ProsperoCntHeader,
    pub entries: Vec<ProsperoCntEntry>,
    pub segments: Vec<ProsperoPackageSegment>,
    pub structure: VerificationResult,
    pub lih: Option<ProsperoLihHeader>,
}

const FIH_MAGIC: [u8; 4] = [0x7F, b'F', b'I', b'H'];
const LIH_MAGIC: [u8; 4] = [0x7F, b'L', b'I', b'H'];
const CNT_MAGIC: [u8; 4] = [0x7F, b'C', b'N', b'T'];
const FIH_REGION_SIZE: i64 = 0x10000;
const CNT_HEADER_SIZE: i64 = 0x5A0;
const SEGMENT_ALIGNMENT: i64 = 0x10000;

/// `ProsperoPackageReader.Read`. `path` is already a full path.
pub fn read(path: &str) -> PResult<ProsperoPackageInspection> {
    let mut stream = PackageFile::open(path)?;
    if stream.len() < 4 {
        return Err(Error::invalid_data("File is too small to contain a PS5 package header."));
    }

    let mut magic = [0u8; 4];
    stream.read_exactly_at(0, &mut magic)?;
    if magic == FIH_MAGIC {
        read_finalized(&mut stream, path)
    } else if magic == LIH_MAGIC {
        read_patch(&mut stream, path)
    } else if magic == CNT_MAGIC {
        read_metadata(&mut stream, path)
    } else {
        Err(Error::invalid_data("Unknown package magic; expected FIH, LIH, or CNT."))
    }
}

fn read_patch(stream: &mut PackageFile, path: &str) -> PResult<ProsperoPackageInspection> {
    if stream.len() < FIH_REGION_SIZE {
        return Err(Error::invalid_data("Patch image is smaller than the 0x10000-byte LIH region."));
    }

    let mut header = [0u8; 0x50];
    stream.read_exactly_at(0, &mut header)?;
    let lih = ProsperoLihHeader {
        format_version: read_u16_le(&header, 0x06),
        unknown10_high: read_u32_le(&header, 0x14),
        fih_offset: u64::from(read_u32_le(&header, 0x10)),
        package_size: read_u64_le(&header, 0x18),
        lih_size: read_u64_le(&header, 0x20),
        fih_size: read_u64_le(&header, 0x28),
        cnt_offset: read_u64_le(&header, 0x30),
        cnt_size: read_u64_le(&header, 0x38),
        si_offset: read_u64_le(&header, 0x40),
        si_size: read_u64_le(&header, 0x48),
    };

    let mut issues = Vec::new();
    if lih.format_version != 1 {
        issues.push(error("LIH_VERSION", format!("LIH format version is {}; expected 1.", lih.format_version)));
    }
    if lih.lih_size != FIH_REGION_SIZE as u64 || lih.fih_offset != lih.lih_size {
        issues.push(error(
            "LIH_FIH_OFFSET",
            "LIH does not place the FIH immediately after its 0x10000-byte region.".to_string(),
        ));
    }
    let (fih_in_range, fih_offset, fih_size) = try_range(lih.fih_offset, lih.fih_size, stream.len());
    if !fih_in_range {
        return Err(Error::invalid_data("LIH FIH segment lies outside the package."));
    }
    if lih.package_size != stream.len() as u64 {
        issues.push(error(
            "LIH_PACKAGE_SIZE",
            "LIH package size does not match the physical file length.".to_string(),
        ));
    }
    let (cnt_in_range, cnt_offset, cnt_size) = try_range(lih.cnt_offset, lih.cnt_size, stream.len());
    if !cnt_in_range {
        return Err(Error::invalid_data("LIH SC/CNT segment lies outside the package."));
    }
    let (si_in_range, si_offset, si_size) = try_range(lih.si_offset, lih.si_size, stream.len());
    if !si_in_range {
        return Err(Error::invalid_data("LIH SI segment lies outside the package."));
    }

    let pfs_offset = checked_add(fih_offset, fih_size)?;
    let pfs_size = crate::dotnet::checked_sub(cnt_offset, pfs_offset)?;
    if pfs_size < 0 {
        return Err(Error::invalid_data("LIH SC/CNT begins before the end of FIH."));
    }
    if si_offset != cnt_offset + cnt_size {
        issues.push(error("LIH_SEGMENT_GAP", "LIH SI offset does not immediately follow SC/CNT.".to_string()));
    }
    if si_offset + si_size != stream.len() {
        issues.push(error(
            "LIH_SI_SIZE",
            "LIH SI segment does not end at the physical package length.".to_string(),
        ));
    }

    let mut fih_prefix = [0u8; 8];
    stream.read_exactly_at(fih_offset, &mut fih_prefix)?;
    if fih_prefix[..4] != FIH_MAGIC {
        return Err(Error::invalid_data("LIH FIH segment does not begin with FIH magic."));
    }
    let signed_byte = fih_prefix[5];
    if signed_byte != 0x00 {
        return Err(Error::unsupported(format!(
            "Unsupported patch FIH signed byte 0x{signed_byte:02X}; only observed debug patches are supported structurally."
        )));
    }

    let fih = ProsperoFihHeader {
        signed_byte,
        format_version: read_u16_le(&fih_prefix, 6),
        pfs_offset: pfs_offset as u64,
        pfs_size: pfs_size as u64,
        cnt_offset: cnt_offset as u64,
    };
    let cnt = read_cnt_header(stream, cnt_offset)?;
    let (entries, cnt_logical_size) = read_cnt_entries(stream, cnt_offset, &cnt, &mut issues)?;
    if cnt_logical_size > cnt_size {
        issues.push(error(
            "CNT_RANGE",
            "CNT entry payloads extend beyond the LIH SC/CNT segment.".to_string(),
        ));
    }
    if si_size >= 4 {
        let mut zip_magic = [0u8; 4];
        stream.read_exactly_at(si_offset, &mut zip_magic)?;
        if zip_magic != [b'P', b'K', 0x03, 0x04] {
            issues.push(VerificationIssue {
                code: "SI_MAGIC".to_string(),
                message: "LIH SI segment does not begin with a ZIP local-file header.".to_string(),
                is_error: false,
            });
        }
    }

    let segments = vec![
        segment("LIH", 0, checked_i64_from_u64(lih.lih_size)?),
        segment("FIH", fih_offset, fih_size),
        segment("PFS", pfs_offset, pfs_size),
        segment("SC", cnt_offset, cnt_size),
        segment("SI", si_offset, si_size),
    ];
    Ok(ProsperoPackageInspection {
        path: path.to_string(),
        file_size: stream.len(),
        kind: ProsperoPackageKind::FinalizedPatchDebug,
        fih: Some(fih),
        cnt,
        entries,
        segments,
        structure: structure(issues),
        lih: Some(lih),
    })
}

fn read_finalized(stream: &mut PackageFile, path: &str) -> PResult<ProsperoPackageInspection> {
    if stream.len() < FIH_REGION_SIZE {
        return Err(Error::invalid_data("Finalized image is smaller than the 0x10000-byte FIH region."));
    }

    let mut header = [0u8; 0x100];
    stream.read_exactly_at(0, &mut header)?;
    let signed_byte = header[0x05];
    let kind = match signed_byte {
        0x00 => ProsperoPackageKind::FinalizedDebug,
        0x80 => ProsperoPackageKind::FinalizedRetail,
        _ => return Err(Error::unsupported(format!("Unsupported FIH signed byte 0x{signed_byte:02X}."))),
    };
    let fih = ProsperoFihHeader {
        signed_byte,
        format_version: read_u16_le(&header, 0x06),
        pfs_offset: read_u64_le(&header, 0x10),
        pfs_size: read_u64_le(&header, 0x18),
        cnt_offset: read_u64_le(&header, 0x58),
    };

    let mut issues = Vec::new();
    if fih.format_version != 3 {
        issues.push(error("FIH_VERSION", format!("FIH format version is {}; expected 3.", fih.format_version)));
    }
    if fih.pfs_offset != FIH_REGION_SIZE as u64 {
        issues.push(error(
            "PFS_OFFSET",
            format!("PFS starts at 0x{:X}; expected 0x{:X}.", fih.pfs_offset, FIH_REGION_SIZE),
        ));
    }
    let (pfs_in_range, pfs_offset, pfs_size) = try_range(fih.pfs_offset, fih.pfs_size, stream.len());
    if !pfs_in_range {
        issues.push(error("PFS_RANGE", "PFS segment lies outside the package.".to_string()));
    }
    if fih.cnt_offset > (stream.len() - CNT_HEADER_SIZE).max(0) as u64 {
        return Err(Error::invalid_data("Embedded CNT header lies outside the package."));
    }
    if pfs_in_range && (pfs_offset + pfs_size) as u64 != fih.cnt_offset {
        issues.push(error("SEGMENT_GAP", "PFS end does not equal the embedded CNT offset.".to_string()));
    }

    let cnt_offset = checked_i64_from_u64(fih.cnt_offset)?;
    let cnt = read_cnt_header(stream, cnt_offset)?;
    let (entries, cnt_logical_size) = read_cnt_entries(stream, cnt_offset, &cnt, &mut issues)?;
    let mut cnt_size = align_up(cnt_logical_size, SEGMENT_ALIGNMENT)?;
    if !is_range_within(cnt_offset, cnt_size, stream.len()) {
        issues.push(error("CNT_RANGE", "Aligned embedded CNT segment lies outside the package.".to_string()));
        cnt_size = (stream.len() - cnt_offset).max(0);
    }

    let si_offset = checked_add(cnt_offset, cnt_size)?;
    let si_size = (stream.len() - si_offset).max(0);
    if si_size >= 4 {
        let mut zip_magic = [0u8; 4];
        stream.read_exactly_at(si_offset, &mut zip_magic)?;
        if zip_magic != [b'P', b'K', 0x03, 0x04] {
            issues.push(VerificationIssue {
                code: "SI_MAGIC".to_string(),
                message: "Trailing SI segment does not begin with a ZIP local-file header.".to_string(),
                is_error: false,
            });
        }
    } else if si_size > 0 {
        issues.push(error("SI_RANGE", "Trailing SI segment is too small to contain a ZIP header.".to_string()));
    } else {
        issues.push(VerificationIssue {
            code: "SI_MISSING".to_string(),
            message: "Finalized image has no trailing SI segment.".to_string(),
            is_error: false,
        });
    }

    let segments = vec![
        segment("FIH", 0, FIH_REGION_SIZE),
        segment("PFS", pfs_offset, pfs_size),
        segment("SC", cnt_offset, cnt_size),
        segment("SI", si_offset, si_size),
    ];
    Ok(ProsperoPackageInspection {
        path: path.to_string(),
        file_size: stream.len(),
        kind,
        fih: Some(fih),
        cnt,
        entries,
        segments,
        structure: structure(issues),
        lih: None,
    })
}

fn read_metadata(stream: &mut PackageFile, path: &str) -> PResult<ProsperoPackageInspection> {
    let cnt = read_cnt_header(stream, 0)?;
    let mut issues = Vec::new();
    if i64::from(cnt.entry_table_offset) < CNT_HEADER_SIZE {
        issues.push(error("ENTRY_TABLE_OFFSET", "CNT entry table overlaps the fixed header.".to_string()));
    }
    let (entries, logical_size) = read_cnt_entries(stream, 0, &cnt, &mut issues)?;
    if logical_size > stream.len() {
        issues.push(error("CNT_RANGE", "CNT body lies outside the file.".to_string()));
    }
    Ok(ProsperoPackageInspection {
        path: path.to_string(),
        file_size: stream.len(),
        kind: ProsperoPackageKind::MetadataContainer,
        fih: None,
        cnt,
        entries,
        segments: vec![segment("CNT", 0, stream.len())],
        structure: structure(issues),
        lih: None,
    })
}

fn read_cnt_header(stream: &mut PackageFile, offset: i64) -> PResult<ProsperoCntHeader> {
    if !is_range_within(offset, CNT_HEADER_SIZE, stream.len()) {
        return Err(Error::invalid_data("CNT header lies outside the package."));
    }
    let mut header = vec![0u8; CNT_HEADER_SIZE as usize];
    stream.read_exactly_at(offset, &mut header)?;
    if header[..4] != CNT_MAGIC {
        return Err(Error::invalid_data("Embedded container does not have CNT magic."));
    }

    // CNT header field map (big-endian):
    //   0x04 u16 version (2)        0x06 u16 flags (1)
    //   0x0C u32 constant 0x0C (NOT the entry count)
    //   0x10 u32 entry count        0x14 u16 sc-entry count      0x16 u16 entry count 2
    //   0x18 u32 entry-table offset 0x1C u32 main-ent data size
    //   0x20 u64 body offset        0x28 u64 body size
    //   0x40 content id (0x24 = 36 bytes, ASCII NUL-padded)
    //   0x70 drm type  0x74 content type  0x78 content flags
    Ok(ProsperoCntHeader {
        version: read_u16_be(&header, 0x04),
        flags: read_u16_be(&header, 0x06),
        unk0c: read_u32_be(&header, 0x0C),
        entry_count: read_u32_be(&header, 0x10),
        sc_entry_count: read_u16_be(&header, 0x14),
        entry_count2: read_u16_be(&header, 0x16),
        entry_table_offset: read_u32_be(&header, 0x18),
        main_ent_data_size: read_u32_be(&header, 0x1C),
        body_offset: read_u64_be(&header, 0x20),
        body_size: read_u64_be(&header, 0x28),
        content_id: read_ascii(&header[0x40..0x40 + 0x24]),
        drm_type: read_u32_be(&header, 0x70),
        content_type: read_u32_be(&header, 0x74),
        content_flags: read_u32_be(&header, 0x78),
    })
}

/// The entries and the container's logical size (the highest end offset across all entry payloads).
fn read_cnt_entries(
    stream: &mut PackageFile,
    cnt_offset: i64,
    cnt: &ProsperoCntHeader,
    issues: &mut Vec<VerificationIssue>,
) -> PResult<(Vec<ProsperoCntEntry>, i64)> {
    const ENTRY_SIZE: i64 = 0x20;
    // The container's extent is the highest end offset across all entry payloads (entries can extend well past the
    // fixed "body size" fields, which describe only the header/metas region). It is clamped to the file size, and a
    // maliciously large entry count is refused.
    let cnt_available = (stream.len() - cnt_offset).max(0);
    if cnt.entry_count > 0x10000 {
        issues.push(error(
            "ENTRY_COUNT",
            format!("CNT entry count {} exceeds the safety limit.", cnt.entry_count),
        ));
        return Ok((Vec::new(), cnt_available.min(CNT_HEADER_SIZE)));
    }
    let table_size = checked_mul(i64::from(cnt.entry_count), ENTRY_SIZE)?;
    let table_offset = checked_add(cnt_offset, i64::from(cnt.entry_table_offset))?;
    if !is_range_within(i64::from(cnt.entry_table_offset), table_size, cnt_available)
        || !is_range_within(table_offset, table_size, stream.len())
    {
        issues.push(error("ENTRY_TABLE_RANGE", "CNT entry table lies outside the container.".to_string()));
        return Ok((Vec::new(), cnt_available.min(CNT_HEADER_SIZE)));
    }

    let mut entries = Vec::with_capacity(cnt.entry_count as usize);
    let mut table = vec![0u8; table_size as usize];
    stream.read_exactly_at(table_offset, &mut table)?;

    let mut max_end = CNT_HEADER_SIZE;
    for index in 0..cnt.entry_count as usize {
        let record = &table[index * ENTRY_SIZE as usize..(index + 1) * ENTRY_SIZE as usize];
        let entry = ProsperoCntEntry {
            id: read_u32_be(record, 0x00),
            name_offset: read_u32_be(record, 0x04),
            flags1: read_u32_be(record, 0x08),
            flags2: read_u32_be(record, 0x0C),
            data_offset: read_u32_be(record, 0x10),
            data_size: read_u32_be(record, 0x14),
            name: None,
        };
        if !is_range_within(i64::from(entry.data_offset), i64::from(entry.data_size), cnt_available) {
            issues.push(error(
                "ENTRY_DATA_RANGE",
                format!("CNT entry 0x{:08X} data lies outside the container.", entry.id),
            ));
        } else {
            let end = i64::from(entry.data_offset) + i64::from(entry.data_size);
            if end > max_end {
                max_end = end;
            }
        }
        entries.push(entry);
    }
    let logical_size = max_end;

    let Some(name_table_entry) = entries.iter().find(|entry| entry.id == 0x0000_0200).cloned() else {
        return Ok((entries, logical_size));
    };
    if name_table_entry.data_size == 0
        || name_table_entry.data_size > 16 * 1024 * 1024
        || !is_range_within(
            i64::from(name_table_entry.data_offset),
            i64::from(name_table_entry.data_size),
            cnt_available,
        )
    {
        return Ok((entries, logical_size));
    }

    let mut names = vec![0u8; name_table_entry.data_size as usize];
    stream.read_exactly_at(checked_add(cnt_offset, i64::from(name_table_entry.data_offset))?, &mut names)?;
    for entry in &mut entries {
        if entry.name_offset == u32::MAX || entry.name_offset as usize >= names.len() {
            continue;
        }
        let tail = &names[entry.name_offset as usize..];
        let Some(terminator) = tail.iter().position(|&b| b == 0) else {
            issues.push(error(
                "ENTRY_NAME",
                format!("CNT entry 0x{:08X} name is not NUL-terminated.", entry.id),
            ));
            continue;
        };
        let name = utf8_get_string(&tail[..terminator]);
        entry.name = if name.is_empty() { None } else { Some(name) };
    }
    Ok((entries, logical_size))
}

/// `TryRange`: whether the range lies in the file, and the offset/size as `long` (0 where they do not fit).
fn try_range(offset: u64, size: u64, file_size: i64) -> (bool, i64, i64) {
    let result_offset = i64::try_from(offset).unwrap_or(0);
    let result_size = i64::try_from(size).unwrap_or(0);
    let ok = offset <= i64::MAX as u64
        && size <= i64::MAX as u64
        && is_range_within(result_offset, result_size, file_size);
    (ok, result_offset, result_size)
}

fn is_range_within(offset: i64, size: i64, file_size: i64) -> bool {
    offset >= 0 && size >= 0 && offset <= file_size && size <= file_size - offset
}

fn align_up(value: i64, alignment: i64) -> PResult<i64> {
    let remainder = value % alignment;
    if remainder == 0 {
        Ok(value)
    } else {
        checked_add(value, alignment - remainder)
    }
}

fn read_ascii(bytes: &[u8]) -> String {
    let length = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    ascii_get_string(&bytes[..length])
}

fn error(code: &str, message: String) -> VerificationIssue {
    VerificationIssue { code: code.to_string(), message, is_error: true }
}

fn segment(name: &str, offset: i64, size: i64) -> ProsperoPackageSegment {
    ProsperoPackageSegment { name: name.to_string(), offset, size }
}

fn structure(issues: Vec<VerificationIssue>) -> VerificationResult {
    VerificationResult { is_valid: issues.iter().all(|issue| !issue.is_error), issues }
}
