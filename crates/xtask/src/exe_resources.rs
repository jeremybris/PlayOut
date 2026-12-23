//! The icon and the version information of PlayOut.exe.
//!
//! electron-builder wrote both into the program it packed (`win.executableName`, build/icon.ico, `productName`,
//! `copyright`); a Rust build has neither until something puts them there. [`stamp`] does it after the build,
//! with the Windows resource-update functions: the pictures of crates/xtask/assets/build/icon.ico become the
//! program's icon group 1 (what Explorer, the taskbar and shortcuts show) and a VS_VERSIONINFO block names the
//! product, its version and its copyright. The bytes of both resources are built here, in plain Rust, and tested
//! on every platform; only the write into the file needs Windows.

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::make_icon::{decode_ico, IcoEntry};

/// The Windows resource types used here (winuser.h).
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
/// English (United States), the language of the resources.
const LANG_EN_US: u16 = 0x0409;
/// The code page of the version strings: Unicode.
const CODEPAGE_UNICODE: u16 = 0x04B0;

/// What the version block says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionInfo {
    /// `ProductName` and `FileDescription` (the name Task Manager and the file's properties show).
    pub product_name: String,
    /// `CompanyName`.
    pub company_name: String,
    /// `LegalCopyright`.
    pub copyright: String,
    /// `OriginalFilename` and `InternalName`.
    pub file_name: String,
    /// The version as text ("0.9.137"): `FileVersion` and `ProductVersion`.
    pub version: String,
}

impl VersionInfo {
    /// PlayOut's own (electron-builder.yml: `productName`, `copyright`, `win.executableName`).
    pub fn playout(version: &str) -> Self {
        Self {
            product_name: "PlayOut".to_string(),
            company_name: "Jeremy Bristol".to_string(),
            copyright: "Copyright © 2026 Jeremy Bristol".to_string(),
            file_name: "PlayOut.exe".to_string(),
            version: version.to_string(),
        }
    }
}

/// The four numbers of a version ("0.9.137" -> [0, 9, 137, 0]; a pre-release or build suffix is left out, a part
/// that is no number or does not fit 16 bits counts as 0).
pub fn version_numbers(version: &str) -> [u16; 4] {
    let core = version.split(['-', '+']).next().unwrap_or("");
    let mut out = [0u16; 4];
    for (slot, part) in out.iter_mut().zip(core.split('.')) {
        *slot = part.trim().parse().unwrap_or(0);
    }
    out
}

/// The RT_GROUP_ICON resource for `entries`, whose pictures are the RT_ICON resources `first_id`, `first_id + 1`, ...
/// (GRPICONDIR: the .ico directory with a resource id in place of each file offset).
pub fn group_icon(entries: &[IcoEntry], first_id: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + 14 * entries.len());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for (i, entry) in entries.iter().enumerate() {
        // 0 stands for 256 in both size bytes.
        out.push(if entry.width >= 256 {
            0
        } else {
            entry.width as u8
        });
        out.push(if entry.height >= 256 {
            0
        } else {
            entry.height as u8
        });
        out.push(0); // colours in the palette (none)
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // colour planes
        out.extend_from_slice(&entry.bits_per_pixel.to_le_bytes());
        out.extend_from_slice(&(entry.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(first_id + i as u16).to_le_bytes());
    }
    out
}

fn utf16z(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn pad32(bytes: &mut Vec<u8>) {
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
}

/// One block of a version resource: `wLength, wValueLength, wType, szKey, padding, value, padding, children`.
/// `value_length` is in bytes for a binary value (`text == false`) and in UTF-16 units for a text one.
fn block(key: &str, text: bool, value: &[u8], value_length: u16, children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0u8, 0u8];
    out.extend_from_slice(&value_length.to_le_bytes());
    out.extend_from_slice(&u16::from(text).to_le_bytes());
    out.extend_from_slice(&utf16z(key));
    pad32(&mut out);
    out.extend_from_slice(value);
    for child in children {
        pad32(&mut out);
        out.extend_from_slice(child);
    }
    let length = out.len() as u16;
    out[..2].copy_from_slice(&length.to_le_bytes());
    out
}

fn string(key: &str, value: &str) -> Vec<u8> {
    let bytes = utf16z(value);
    block(key, true, &bytes, (bytes.len() / 2) as u16, &[])
}

/// The RT_VERSION resource (VS_VERSIONINFO) for `info`.
pub fn version_resource(info: &VersionInfo) -> Vec<u8> {
    let [major, minor, patch, build] = version_numbers(&info.version);
    let ms = (u32::from(major) << 16) | u32::from(minor);
    let ls = (u32::from(patch) << 16) | u32::from(build);
    // VS_FIXEDFILEINFO
    let fixed: Vec<u8> = [
        0xFEEF_04BDu32, // signature
        0x0001_0000,    // structure version
        ms,             // file version
        ls,
        ms, // product version
        ls,
        0x3F,        // the flags that are valid
        0,           // flags: a release build
        0x0004_0004, // VOS_NT_WINDOWS32
        1,           // VFT_APP
        0,           // no subtype
        0,           // no date
        0,
    ]
    .iter()
    .flat_map(|v| v.to_le_bytes())
    .collect();
    let strings = [
        string("CompanyName", &info.company_name),
        string("FileDescription", &info.product_name),
        string("FileVersion", &info.version),
        string("InternalName", &info.file_name),
        string("LegalCopyright", &info.copyright),
        string("OriginalFilename", &info.file_name),
        string("ProductName", &info.product_name),
        string("ProductVersion", &info.version),
    ];
    let table = block(
        &format!("{LANG_EN_US:04X}{CODEPAGE_UNICODE:04X}"),
        true,
        &[],
        0,
        &strings,
    );
    let string_file_info = block("StringFileInfo", true, &[], 0, &[table]);
    let translation: Vec<u8> = [LANG_EN_US, CODEPAGE_UNICODE]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let var = block(
        "Translation",
        false,
        &translation,
        translation.len() as u16,
        &[],
    );
    let var_file_info = block("VarFileInfo", true, &[], 0, &[var]);
    block(
        "VS_VERSION_INFO",
        false,
        &fixed,
        fixed.len() as u16,
        &[string_file_info, var_file_info],
    )
}

/// The resources [`stamp`] writes: (type, id, bytes).
pub fn resources(ico: &[u8], info: &VersionInfo) -> Result<Vec<(u16, u16, Vec<u8>)>> {
    let entries = decode_ico(ico)?;
    if entries.is_empty() {
        bail!("the icon file holds no picture");
    }
    let mut out = Vec::with_capacity(entries.len() + 2);
    for (i, entry) in entries.iter().enumerate() {
        out.push((RT_ICON, 1 + i as u16, entry.data.clone()));
    }
    out.push((RT_GROUP_ICON, 1, group_icon(&entries, 1)));
    out.push((RT_VERSION, 1, version_resource(info)));
    Ok(out)
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn BeginUpdateResourceW(file_name: *const u16, delete_existing: i32) -> *mut c_void;
        pub fn UpdateResourceW(
            update: *mut c_void,
            kind: *const u16,
            name: *const u16,
            language: u16,
            data: *const c_void,
            size: u32,
        ) -> i32;
        pub fn EndUpdateResourceW(update: *mut c_void, discard: i32) -> i32;
        pub fn LoadLibraryExW(file_name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        pub fn FindResourceW(
            module: *mut c_void,
            name: *const u16,
            kind: *const u16,
        ) -> *mut c_void;
        pub fn SizeofResource(module: *mut c_void, resource: *mut c_void) -> u32;
        pub fn FreeLibrary(module: *mut c_void) -> i32;
    }

    /// `MAKEINTRESOURCEW(id)`: a resource id passed where a name is expected.
    pub fn int_resource(id: u16) -> *const u16 {
        id as usize as *const u16
    }

    pub fn wide(path: &std::path::Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
}

/// Write the icon (`ico`: the bytes of an .ico file) and the version block into the program at `exe`.
/// The program's other resources (its manifest) are kept.
#[cfg(windows)]
pub fn stamp(exe: &Path, ico: &[u8], info: &VersionInfo) -> Result<()> {
    let resources = resources(ico, info)?;
    let path = win::wide(exe);
    // SAFETY: `path` is a NUL-terminated UTF-16 string that outlives the call.
    let update = unsafe { win::BeginUpdateResourceW(path.as_ptr(), 0) };
    if update.is_null() {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("cannot open {} to write its resources", exe.display()));
    }
    for (kind, id, bytes) in &resources {
        // SAFETY: `update` is the live handle from BeginUpdateResourceW; the type and the name are integer
        // resource ids; `bytes` is valid for `bytes.len()` bytes for the duration of the call.
        let ok = unsafe {
            win::UpdateResourceW(
                update,
                win::int_resource(*kind),
                win::int_resource(*id),
                LANG_EN_US,
                bytes.as_ptr().cast(),
                bytes.len() as u32,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: the handle is still live; `1` discards what was queued.
            unsafe { win::EndUpdateResourceW(update, 1) };
            return Err(err)
                .with_context(|| format!("cannot add resource {kind}/{id} to {}", exe.display()));
        }
    }
    // SAFETY: the handle is live and is not used after this call.
    if unsafe { win::EndUpdateResourceW(update, 0) } == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("cannot write the resources of {}", exe.display()));
    }
    Ok(())
}

/// Not on Windows: the resource-update functions do not exist, so a program built here keeps no icon of its own.
#[cfg(not(windows))]
pub fn stamp(exe: &Path, ico: &[u8], info: &VersionInfo) -> Result<()> {
    // The resources are still built, so that a bad icon file is reported on every platform.
    resources(ico, info)?;
    bail!(
        "{}: the icon and version information can only be written on Windows (build the Windows package there, \
         or pass --no-stamp)",
        exe.display()
    )
}

/// The size in bytes of resource `kind`/`id` of the program at `exe`, or `None` when it has none.
#[cfg(windows)]
pub fn resource_size(exe: &Path, kind: u16, id: u16) -> Option<u32> {
    const LOAD_LIBRARY_AS_DATAFILE: u32 = 0x2;
    let path = win::wide(exe);
    // SAFETY: `path` is NUL-terminated; the file is mapped as data only (no code of it runs).
    let module = unsafe {
        win::LoadLibraryExW(
            path.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_AS_DATAFILE,
        )
    };
    if module.is_null() {
        return None;
    }
    // SAFETY: `module` is a live module handle; the name and the type are integer resource ids.
    let size = unsafe {
        let resource = win::FindResourceW(module, win::int_resource(id), win::int_resource(kind));
        let size = if resource.is_null() {
            None
        } else {
            Some(win::SizeofResource(module, resource))
        };
        win::FreeLibrary(module);
        size
    };
    size
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::make_icon::encode_ico;

    fn u16_at(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([bytes[at], bytes[at + 1]])
    }

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    #[test]
    fn version_numbers_reads_up_to_four_parts() {
        assert_eq!(version_numbers("0.9.137"), [0, 9, 137, 0]);
        assert_eq!(version_numbers("1.2.3.4"), [1, 2, 3, 4]);
        assert_eq!(version_numbers("1.2.3-beta.1+build"), [1, 2, 3, 0]);
        assert_eq!(version_numbers("x.70000"), [0, 0, 0, 0]);
    }

    #[test]
    fn group_icon_lists_every_picture_with_its_resource_id() {
        let ico = encode_ico(&[(16, vec![1, 2, 3]), (256, vec![9; 10])]).unwrap();
        let entries = decode_ico(&ico).unwrap();
        let group = group_icon(&entries, 1);
        assert_eq!(group.len(), 6 + 2 * 14);
        assert_eq!(
            (u16_at(&group, 0), u16_at(&group, 2), u16_at(&group, 4)),
            (0, 1, 2)
        );
        // 16 px: sizes 16, 32 bits, 3 bytes, id 1.
        assert_eq!((group[6], group[7]), (16, 16));
        assert_eq!((u16_at(&group, 10), u16_at(&group, 12)), (1, 32));
        assert_eq!((u32_at(&group, 14), u16_at(&group, 18)), (3, 1));
        // 256 px is written as 0; id 2.
        assert_eq!((group[20], group[21]), (0, 0));
        assert_eq!((u32_at(&group, 28), u16_at(&group, 32)), (10, 2));
    }

    #[test]
    fn version_resource_is_a_well_formed_vs_versioninfo() {
        let info = VersionInfo::playout("0.9.137");
        let bytes = version_resource(&info);
        // The root block: its length is the whole resource, its value the 52 bytes of VS_FIXEDFILEINFO.
        assert_eq!(u16_at(&bytes, 0) as usize, bytes.len());
        assert_eq!(u16_at(&bytes, 2), 52);
        assert_eq!(u16_at(&bytes, 4), 0);
        let key: Vec<u8> = utf16z("VS_VERSION_INFO");
        assert_eq!(&bytes[6..6 + key.len()], key.as_slice());
        let fixed = (6 + key.len() + 3) & !3;
        assert_eq!(u32_at(&bytes, fixed), 0xFEEF_04BD);
        assert_eq!(u32_at(&bytes, fixed + 8), 9); // 0.9
        assert_eq!(u32_at(&bytes, fixed + 12), 137 << 16); // 137.0
        let text: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let text = String::from_utf16_lossy(&text);
        for needle in [
            "StringFileInfo",
            "040904B0",
            "ProductName",
            "PlayOut",
            "0.9.137",
            "VarFileInfo",
            "Translation",
        ] {
            assert!(text.contains(needle), "{needle}");
        }
        assert!(text.contains("Copyright © 2026 Jeremy Bristol"));
        assert_eq!(bytes.len() % 2, 0);
    }

    #[test]
    fn resources_are_the_pictures_their_group_and_the_version() {
        let ico = encode_ico(&[(16, vec![1]), (32, vec![2, 2])]).unwrap();
        let list = resources(&ico, &VersionInfo::playout("1.0.0")).unwrap();
        let kinds: Vec<(u16, u16)> = list.iter().map(|(kind, id, _)| (*kind, *id)).collect();
        assert_eq!(
            kinds,
            vec![
                (RT_ICON, 1),
                (RT_ICON, 2),
                (RT_GROUP_ICON, 1),
                (RT_VERSION, 1)
            ]
        );
        assert_eq!(list[1].2, vec![2, 2]);
        assert!(resources(&[0, 0, 1, 0, 0, 0], &VersionInfo::playout("1.0.0")).is_err());
        assert!(resources(b"not an icon", &VersionInfo::playout("1.0.0")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn stamps_a_program_with_the_shipped_icon() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("PlayOut.exe");
        // Any Windows program will do: a copy of this test program.
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let ico = std::fs::read(
            crate::assets_dir(&crate::workspace_root())
                .join("build")
                .join("icon.ico"),
        )
        .unwrap();
        let info = VersionInfo::playout("0.9.137");
        stamp(&exe, &ico, &info).unwrap();
        let entries = decode_ico(&ico).unwrap();
        assert_eq!(
            resource_size(&exe, RT_GROUP_ICON, 1),
            Some(group_icon(&entries, 1).len() as u32)
        );
        assert_eq!(
            resource_size(&exe, RT_ICON, entries.len() as u16),
            Some(entries.last().unwrap().data.len() as u32)
        );
        assert_eq!(
            resource_size(&exe, RT_VERSION, 1),
            Some(version_resource(&info).len() as u32)
        );
        assert_eq!(resource_size(&exe, RT_ICON, 99), None);
    }
}
