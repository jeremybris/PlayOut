// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from PS5PKGTool (c) pearlxcore, GPL-3.0: PS5PKGTool.Core/Models/SonyPkgModels.cs and
// PS5PKGTool.Core/Builders/SonyDebugPackageCredentials.cs.
//
//! PS5PKGTool's package model: what a package is, as the helper's commands see it.

use std::rc::Rc;

use crate::dotnet::is_null_or_white_space;
use crate::sony_engine_package_access::SonyEnginePackageAccess;

/// `SonyDebugPackageCredentials.DefaultPasscode`: the passcode of a fake package made without one.
pub const DEFAULT_PASSCODE: &str = "00000000000000000000000000000000";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SonyPkgKind {
    MetadataContainer,
    FinalizedDebug,
    FinalizedPatch,
    FinalizedRetail,
}

// The summary mirrors the C# model field for field; the helper's commands read only some of them.
#[allow(dead_code)]
pub struct SonyPkgSummary {
    pub kind: SonyPkgKind,
    pub file_size: i64,
    pub signed_byte: Option<u8>,
    pub format_version: Option<u16>,
    pub pfs_image_offset: u64,
    pub pfs_image_size: u64,
    pub pfs_superblock_offset: u64,
    pub embedded_cnt_offset: u64,
    pub header_flags: u32,
    pub system_entry_count: u16,
    pub body_offset: u64,
    pub body_size: u64,
    pub content_id: String,
    pub drm_type: u32,
    pub content_type: u32,
    pub content_flags: u32,
    pub entries: Vec<SonyPkgEntry>,
    pub segments: Vec<SonyPkgSegment>,
    pub nested_pfs: Option<SonyPfsSummary>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SonyPfsAccessState {
    NotPresent,
    PlaintextIndexed,
    EncryptedKeyRequired,
    UnsupportedLayout,
    Invalid,
}

/// The package's PFS image.
///
/// PORT-NOTE: the C# model also has `Files`, `CryptoContext` and the superblock fields (`Version`, `Magic`, `Mode`,
/// `InodeCount`, `DataBlockCount`) for a reader that indexes the PFS itself. `SonyPkgReader` never fills them (the
/// engine access does the reading), so they are always empty there and are left out here.
#[allow(dead_code)]
pub struct SonyPfsSummary {
    pub access_state: SonyPfsAccessState,
    pub image_offset: i64,
    pub image_size: i64,
    pub block_size: u32,
    pub status_message: String,
    pub engine_access: Option<Rc<SonyEnginePackageAccess>>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SonyPkgEntry {
    pub id: u32,
    pub name_table_offset: u32,
    pub flags1: u32,
    pub flags2: u32,
    pub data_offset: u32,
    pub data_size: u32,
    pub name: String,
}

impl SonyPkgEntry {
    pub fn is_encrypted(&self) -> bool {
        (self.flags1 & 0x8000_0000) != 0
    }

    pub fn display_name(&self) -> String {
        if is_null_or_white_space(Some(&self.name)) {
            format!("entry_0x{:04X}.bin", self.id)
        } else {
            self.name.clone()
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SonyPkgSegment {
    pub name: String,
    pub offset: i64,
    pub size: i64,
}
