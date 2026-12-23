//! Finding an SDL2.dll the controller reader can load (pad_reader.rs, pad_script.rs).

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// IMAGE_FILE_MACHINE_AMD64: the controller reader runs in 64-bit powershell.exe, so only an x64 SDL2.dll loads.
const MACHINE_AMD64: u16 = 0x8664;

fn u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    let b = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    let b = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// The PE machine type of a DLL's header bytes, or `None` when they are not a PE image. `e_lfanew` (offset 0x3C)
/// points at the "PE\0\0" signature, which the 2-byte machine field follows.
pub fn pe_machine(header: &[u8]) -> Option<u16> {
    if header.len() < 0x40 || u16_le(header, 0)? != 0x5a4d {
        return None;
    }
    let pe = u32_le(header, 0x3c)? as usize;
    if pe.checked_add(6)? > header.len() || u32_le(header, pe)? != 0x0000_4550 {
        return None;
    }
    u16_le(header, pe + 4)
}

fn machine_of(file: &Path) -> Option<u16> {
    let mut f = File::open(file).ok()?;
    let mut header = vec![0u8; 4096];
    // PORT-NOTE: readSync was one read call; this reads until the 4096 bytes are there or the file ends, so a short
    // first read (allowed by the OS) cannot cut the header.
    let mut read = 0;
    while read < header.len() {
        match f.read(&mut header[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    pe_machine(&header[..read])
}

/// The first folder of `candidates` holding an x64 SDL2.dll, for the controller reader's non-XInput pads (DualShock
/// 4, DualSense, Switch Pro); `None` when none does, and the reader then reads XInput pads only. A 32-bit copy is
/// skipped rather than chosen: loading it would fail inside the reader and leave those pads unread.
pub fn sdl_dir_for<P: AsRef<Path>>(candidates: &[P]) -> Option<PathBuf> {
    for dir in candidates {
        let dir = dir.as_ref();
        if dir.as_os_str().is_empty() {
            continue;
        }
        if machine_of(&dir.join("SDL2.dll")) == Some(MACHINE_AMD64) {
            return Some(dir.to_path_buf());
        }
    }
    None
}
