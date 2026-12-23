// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from PS5PKGTool (c) pearlxcore, GPL-3.0: PS5PKGTool.Core/Parsers/SonyEnginePackageAccess.cs.
//
//! Adapts the package engine to PS5PKGTool's package model. The engine owns every byte of PS5 PKG/NAPS/PFS/CNT/FIH
//! parsing, reconstruction and decryption; this type only exposes the decoded inner image to the model layer.
//!
//! PORT-NOTE: the C# class counts its open mounts (`MountLease`) so that `ReleaseHandles` can close the package file
//! between reads and `ReopenFileBacked` can open it again, for an application that keeps a package listed while other
//! programs replace it. The helper reads one package and exits: here the file closes when the access is dropped, and
//! nothing reads after that, so the lease, the release and the re-open have nothing to do and are not carried over.
//! `ReadFile`, `ReadFileRange` and `ContentFileEntries` have no caller in the helper either.

use std::cell::OnceCell;

use crate::dotnet::{
    checked_i32, equals_ordinal_ignore_case, get_full_path, is_null_or_white_space, utf16_len, Error, MemoryStream,
    PResult, ReadStream,
};
use crate::prospero::crypto::{self, META_ROW_SIZE};
use crate::prospero::inner_pfs_reader::{self, Entry};
use crate::prospero::package_content::{self, ProsperoDecodedPackage, ProsperoFileBackedPackage};
use crate::prospero::package_reader::{self, ProsperoCntEntry, ProsperoPackageInspection, ProsperoPackageKind};
use crate::sony_pkg_models::DEFAULT_PASSCODE;

/// What the first use of the inner image produced.
struct Decoded {
    entries: Vec<Entry>,
    decoded: Option<ProsperoDecodedPackage>,
    file_backed: Option<ProsperoFileBackedPackage>,
    decode_error: Option<String>,
    decode_unsupported: bool,
}

pub struct SonyEnginePackageAccess {
    pub package_path: String,
    pub inspection: ProsperoPackageInspection,
    passcode: String,
    content_id: String,
    state: OnceCell<Decoded>,
}

/// Plaintext CNT content entries exposed under the same relative paths used inside the inner image, so the
/// metadata/artwork/trophy/UDS files are there even when the inner PFS needs a key.
const CONTENT_ENTRIES: [(u32, &str); 19] = [
    (0x0402, "sce_sys/nptitle.dat"),
    (0x0403, "sce_sys/npbind.dat"),
    (0x040A, "sce_sys/imagedigs.dat"),
    (0x1000, "sce_sys/param.sfo"),
    (0x1001, "sce_sys/playgo-chunk.dat"),
    (0x1200, "sce_sys/icon0.png"),
    (0x1220, "sce_sys/pic0.png"),
    (0x1240, "sce_sys/snd0.at9"),
    (0x1280, "sce_sys/icon0.dds"),
    (0x12A0, "sce_sys/pic0.dds"),
    (0x12C0, "sce_sys/pic1.dds"),
    (0x1480, "sce_sys/trophy2/trophy00.ucp"),
    (0x14A0, "sce_sys/uds/uds00.ucp"),
    (0x2000, "sce_sys/param.json"),
    (0x2010, "sce_sys/playgo-hash-table.dat"),
    (0x2011, "sce_sys/playgo-ficm.dat"),
    (0x2020, "sce_sys/uds/npbind.dat"),
    (0x2021, "sce_sys/trophy2/npbind.dat"),
    (0x2060, "sce_sys/pic2.dds"),
];

impl SonyEnginePackageAccess {
    /// Parses the CNT/FIH metadata only. The inner image is decoded lazily on first use.
    #[allow(dead_code)] // the entry point for a caller without an inspection; the tests use it
    pub fn open(package_path: &str, passcode: Option<&str>) -> PResult<Self> {
        let full_path = get_full_path(package_path)?;
        let inspection = package_reader::read(&full_path)?;
        Self::from_inspection(&full_path, inspection, passcode)
    }

    /// Creates an accessor from an inspection the caller has already parsed, so the package header/CNT is not parsed
    /// a second time.
    pub fn from_inspection(
        package_path: &str,
        inspection: ProsperoPackageInspection,
        passcode: Option<&str>,
    ) -> PResult<Self> {
        let content_id = inspection.cnt.content_id.clone();
        Ok(Self {
            package_path: get_full_path(package_path)?,
            inspection,
            passcode: passcode.unwrap_or("").to_string(),
            content_id,
            state: OnceCell::new(),
        })
    }

    fn passcode_or_none(&self) -> Option<&str> {
        if self.passcode.is_empty() {
            None
        } else {
            Some(&self.passcode)
        }
    }

    /// Decodes the inner image on first use (the expensive outer PFS/NAPS/Kraken work), so describing a package
    /// stays cheap until its contents are asked for.
    fn ensure_decoded(&self) -> &Decoded {
        self.state.get_or_init(|| {
            let mut state = Decoded {
                entries: Vec::new(),
                decoded: None,
                file_backed: None,
                decode_error: None,
                decode_unsupported: false,
            };

            let is_debug = matches!(
                self.inspection.kind,
                ProsperoPackageKind::FinalizedDebug | ProsperoPackageKind::FinalizedPatchDebug
            );
            let has_image = self.inspection.fih.as_ref().is_some_and(|fih| fih.pfs_size != 0);
            if !has_image || !is_debug {
                return state;
            }

            let passcode = self.passcode_or_none();
            let attempt = (|| -> PResult<()> {
                if package_content::requires_file_backed(&self.package_path, passcode)? {
                    let file_backed = package_content::read_file_backed(&self.package_path, passcode, false)?;
                    state.entries = file_backed.entries.clone();
                    state.file_backed = Some(file_backed);
                } else {
                    let decoded = package_content::read(&self.package_path, passcode)?;
                    state.entries = inner_pfs_reader::enumerate(&decoded.mount, false)?;
                    state.decoded = Some(decoded);
                }
                Ok(())
            })();
            if let Err(error) = attempt {
                state.entries = Vec::new();
                state.decoded = None;
                state.file_backed = None;
                state.decode_error = Some(error.message.clone());
                state.decode_unsupported = error.unsupported;
            }
            state
        })
    }

    /// Reconstructed inner-image entries.
    pub fn entries(&self) -> &[Entry] {
        &self.ensure_decoded().entries
    }

    pub fn decode_error(&self) -> Option<&str> {
        self.ensure_decoded().decode_error.as_deref()
    }

    /// True when [`Self::decode_error`] is an unsupported format/layout rather than a wrong key or corruption, so the
    /// caller can report the real cause instead of blaming the passcode.
    pub fn decode_unsupported(&self) -> bool {
        self.ensure_decoded().decode_unsupported
    }

    pub fn files(&self) -> impl Iterator<Item = &Entry> {
        self.entries().iter().filter(|entry| !entry.is_directory)
    }

    pub fn read_cnt_entry(&self, id: u32, length: Option<i64>) -> PResult<Vec<u8>> {
        let Some(entry) = self.inspection.entries.iter().find(|candidate| candidate.id == id) else {
            return Err(Error::invalid_data(format!("CNT entry 0x{id:04X} is not present.")));
        };
        if entry.is_encrypted() {
            self.read_protected_cnt_entry(entry)
        } else {
            package_content::read_cnt_entry(&self.package_path, &self.inspection, entry, length)
        }
    }

    /// Decrypts a protected CNT entry (the `0x80000000` flag). The stored body is AES-128-CBC over the payload
    /// zero-padded to a 16-byte boundary; the key/IV seed binds the finalized entry meta row, the package content id
    /// and the passcode. Requires the 32-character passcode and the package content id (both known for debug
    /// packages). The PS5 publisher profile (SHA3) is tried first, then the legacy SHA-256 profile; a known-magic
    /// check guards against a wrong passcode.
    fn read_protected_cnt_entry(&self, entry: &ProsperoCntEntry) -> PResult<Vec<u8>> {
        let passcode = if self.passcode.is_empty() { DEFAULT_PASSCODE } else { self.passcode.as_str() };
        if utf16_len(passcode) != 32 {
            return Err(Error::invalid_data(format!(
                "CNT entry 0x{:08X} is encrypted and needs the 32-character passcode.",
                entry.id
            )));
        }
        if is_null_or_white_space(Some(&self.content_id)) {
            return Err(Error::invalid_data(format!(
                "CNT entry 0x{:08X} is encrypted but the package content id is unavailable.",
                entry.id
            )));
        }

        // `checked((int)entry.DataSize)`
        let padded = crypto::padded_length(checked_i32(i64::from(entry.data_size))?)?;
        let ciphertext =
            package_content::read_cnt_entry(&self.package_path, &self.inspection, entry, Some(i64::from(padded)))?;
        let meta_row = build_meta_row(entry);
        let key_index = (entry.flags2 >> 12) & 0xF;

        for ps5_profile in [true, false] {
            let plain = match crypto::decrypt_entry(
                &ciphertext,
                &meta_row,
                &self.content_id,
                passcode,
                key_index,
                ps5_profile,
            ) {
                Ok(plain) => plain,
                // `catch (Exception ex) when (ex is ArgumentException or CryptographicException)`
                Err(error) if error.is_argument() || error.kind == crate::dotnet::ErrorKind::Cryptographic => continue,
                Err(error) => return Err(error),
            };
            if plain.len() as u64 >= u64::from(entry.data_size) && is_recognized_protected_entry(entry.id, &plain) {
                return Ok(plain[..entry.data_size as usize].to_vec());
            }
        }

        Err(Error::invalid_data(format!(
            "CNT entry 0x{:08X} is encrypted and could not be decrypted with the supplied \
             passcode, or it uses an encryption profile this build does not support yet.",
            entry.id
        )))
    }

    /// Every CNT entry, mirroring the engine's structural file listing. Known content IDs are mapped to their
    /// inner-image paths; the rest keep the engine name. Protected entries are listed too and decrypted on read when
    /// a passcode is available. This is what a package exposes when the inner PFS cannot be decoded.
    pub fn list_readable_entries(&self) -> Vec<(u32, String, i64)> {
        self.inspection
            .entries
            .iter()
            .map(|entry| {
                let mapped = CONTENT_ENTRIES.iter().find(|(id, _)| *id == entry.id).map(|(_, path)| *path);
                let name = match mapped {
                    Some(path) => path.to_string(),
                    None => match &entry.name {
                        Some(name) if !is_null_or_white_space(Some(name)) => name.clone(),
                        _ => {
                            let display_name = entry.display_name();
                            if !is_null_or_white_space(Some(&display_name)) && display_name != "(unnamed)" {
                                display_name
                            } else {
                                format!("entry_0x{:04X}.bin", entry.id)
                            }
                        }
                    },
                };
                (entry.id, name, i64::from(entry.data_size))
            })
            .collect()
    }

    pub fn to_relative_path(&self, entry: &Entry) -> String {
        normalize(&entry.path)
    }

    pub fn try_find_file(&self, relative_path: &str) -> Option<&Entry> {
        let key = normalize(relative_path);
        self.entries()
            .iter()
            .find(|candidate| !candidate.is_directory && equals_ordinal_ignore_case(&normalize(&candidate.path), &key))
    }

    /// A stream over one file of the inner image.
    pub fn open_inner_file(&self, entry: &Entry) -> PResult<BoundedStream<'_>> {
        if entry.is_directory {
            return Err(Error::invalid_data(format!("'{}' is a directory.", entry.path)));
        }
        let mount = self.open_mount()?;
        BoundedStream::new(mount, entry.logical_offset, entry.size)
    }

    fn open_mount(&self) -> PResult<Box<dyn ReadStream + '_>> {
        let state = self.ensure_decoded();
        if let Some(decode_error) = &state.decode_error {
            return Err(Error::invalid_data(format!("Package contents could not be decoded: {decode_error}")));
        }
        if let Some(file_backed) = &state.file_backed {
            return Ok(Box::new(file_backed.open_mount()?));
        }
        match &state.decoded {
            Some(decoded) => Ok(Box::new(MemoryStream::borrowed(&decoded.mount))),
            // PORT-NOTE: the C# dereferences a null `_decoded` here (a NullReferenceException). A package without a
            // decoded image has no entries, and a mount is only opened for an entry, so this cannot be reached.
            None => Err(Error::not_supported("The package has no decoded inner image.")),
        }
    }
}

/// The 32-byte finalized entry meta row the key seed is bound to (six big-endian fields, then 8 zero bytes).
fn build_meta_row(entry: &ProsperoCntEntry) -> [u8; META_ROW_SIZE] {
    let mut row = [0u8; META_ROW_SIZE];
    row[0..4].copy_from_slice(&entry.id.to_be_bytes());
    row[4..8].copy_from_slice(&entry.name_offset.to_be_bytes());
    row[8..12].copy_from_slice(&entry.flags1.to_be_bytes());
    row[12..16].copy_from_slice(&entry.flags2.to_be_bytes());
    row[16..20].copy_from_slice(&entry.data_offset.to_be_bytes());
    row[20..24].copy_from_slice(&entry.data_size.to_be_bytes());
    row
}

/// Known plaintext magics for protected entries, so a wrong passcode is rejected rather than returning garbage.
/// Unknown ids are accepted as-is.
fn is_recognized_protected_entry(id: u32, plain: &[u8]) -> bool {
    match id {
        0x0402 => plain.starts_with(b"NPTD"),
        0x2020 | 0x2021 | 0x0403 => plain.starts_with(&[0xD2, 0x94, 0xA0, 0x18]),
        _ => true,
    }
}

fn normalize(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let value = replaced.trim_start_matches('/');
    // `StartsWith("uroot/", OrdinalIgnoreCase)` / `Equals("uroot", OrdinalIgnoreCase)`: the prefix is ASCII.
    if value.get(..6).is_some_and(|prefix| prefix.eq_ignore_ascii_case("uroot/")) {
        value[6..].to_string()
    } else if value.eq_ignore_ascii_case("uroot") {
        String::new()
    } else {
        value.to_string()
    }
}

/// A window of `length` bytes at `start` of another stream.
pub struct BoundedStream<'a> {
    inner: Box<dyn ReadStream + 'a>,
    start: i64,
    length: i64,
    position: i64,
}

impl<'a> BoundedStream<'a> {
    pub fn new(inner: Box<dyn ReadStream + 'a>, start: i64, length: i64) -> PResult<Self> {
        if start < 0 || length < 0 {
            return Err(Error::argument_out_of_range_param("start"));
        }
        Ok(Self { inner, start, length, position: 0 })
    }
}

impl ReadStream for BoundedStream<'_> {
    fn length(&self) -> i64 {
        self.length
    }

    fn set_position(&mut self, position: i64) -> PResult<()> {
        if position < 0 {
            return Err(Error::io("Cannot seek before the start of the stream."));
        }
        self.position = position;
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8]) -> PResult<usize> {
        let remaining = self.length - self.position;
        if remaining <= 0 || buffer.is_empty() {
            return Ok(0);
        }
        // `(int)Math.Min(buffer.Length, remaining)`
        let wanted = (buffer.len() as i64).min(remaining) as usize;
        self.inner.set_position(self.start.wrapping_add(self.position))?;
        let read = self.inner.read(&mut buffer[..wanted])?;
        self.position += read as i64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_the_content_root() {
        assert_eq!(normalize("/uroot/eboot.bin"), "eboot.bin");
        assert_eq!(normalize("\\UROOT\\sce_sys\\param.json"), "sce_sys/param.json");
        assert_eq!(normalize("/uroot"), "");
        assert_eq!(normalize("uRoot"), "");
        assert_eq!(normalize("/urootx/a"), "urootx/a");
        assert_eq!(normalize("///inode_flat_path_table"), "inode_flat_path_table");
        assert_eq!(normalize("/é/uroot/a"), "é/uroot/a");
    }

    #[test]
    fn protected_entries_are_recognized_by_their_magic() {
        assert!(is_recognized_protected_entry(0x0402, b"NPTD...."));
        assert!(!is_recognized_protected_entry(0x0402, b"NPT"));
        assert!(is_recognized_protected_entry(0x2020, &[0xD2, 0x94, 0xA0, 0x18, 0]));
        assert!(!is_recognized_protected_entry(0x0403, &[0xD2, 0x94, 0xA0, 0x19]));
        assert!(is_recognized_protected_entry(0x1234, &[]));
    }

    #[test]
    fn the_meta_row_is_six_big_endian_fields_and_padding() {
        let entry = ProsperoCntEntry {
            id: 0x0402,
            name_offset: 0x11,
            flags1: 0x8000_0000,
            flags2: 0x3000,
            data_offset: 0x2000,
            data_size: 0x84,
            name: None,
        };
        let row = build_meta_row(&entry);
        assert_eq!(&row[..4], &[0, 0, 4, 2]);
        assert_eq!(&row[8..12], &[0x80, 0, 0, 0]);
        assert_eq!(&row[20..24], &[0, 0, 0, 0x84]);
        assert_eq!(&row[24..], &[0u8; 8]);
    }

    #[test]
    fn a_bounded_stream_reads_its_window_only() {
        let data: Vec<u8> = (0..100u8).collect();
        let mut stream = BoundedStream::new(Box::new(MemoryStream::borrowed(&data)), 10, 20).unwrap();
        let mut buffer = [0u8; 64];
        assert_eq!(stream.read(&mut buffer).unwrap(), 20);
        assert_eq!(&buffer[..20], &data[10..30]);
        assert_eq!(stream.read(&mut buffer).unwrap(), 0);
        stream.set_position(15).unwrap();
        assert_eq!(stream.read(&mut buffer[..2]).unwrap(), 2);
        assert_eq!(&buffer[..2], &data[25..27]);
        assert!(BoundedStream::new(Box::new(MemoryStream::borrowed(&data)), -1, 1).err().unwrap().is_argument());
        assert!(stream.set_position(-1).unwrap_err().is_io());
    }
}
