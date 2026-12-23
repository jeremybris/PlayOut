use std::fs;
use std::path::{Path, PathBuf};

use super::sdl::{pe_machine, sdl_dir_for};

/// A minimal PE header: "MZ", e_lfanew = 0x80, "PE\0\0", then the machine field.
fn pe(machine: u16) -> Vec<u8> {
    let mut b = vec![0u8; 0x100];
    b[0..2].copy_from_slice(b"MZ");
    b[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    b[0x80..0x84].copy_from_slice(b"PE\0\0");
    b[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    b
}

fn folder(root: &Path, name: &str, dll: Option<&[u8]>) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    if let Some(dll) = dll {
        fs::write(dir.join("SDL2.dll"), dll).unwrap();
    }
    dir
}

// describe('peMachine')

#[test]
fn reads_the_machine_of_a_pe_header() {
    assert_eq!(pe_machine(&pe(0x8664)), Some(0x8664));
    assert_eq!(pe_machine(&pe(0x14c)), Some(0x14c));
}

#[test]
fn rejects_what_is_not_a_pe_image() {
    assert_eq!(
        pe_machine(b"not a dll at all, just some text padding it out to 64 bytes......"),
        None
    );
    assert_eq!(pe_machine(&[0u8; 10]), None);
    let mut bad = pe(0x8664);
    bad[0x3c..0x40].copy_from_slice(&0x1000u32.to_le_bytes()); // e_lfanew past the end
    assert_eq!(pe_machine(&bad), None);
}

// describe('sdlDirFor')

#[test]
fn picks_the_first_folder_with_an_x64_sdl2_dll_skipping_missing_and_32_bit_copies() {
    let root = tempfile::Builder::new()
        .prefix("playout-sdl-")
        .tempdir()
        .unwrap();
    let empty = folder(root.path(), "empty", None);
    let x86 = folder(root.path(), "x86", Some(&pe(0x14c)));
    let x64 = folder(root.path(), "x64", Some(&pe(0x8664)));
    let later = folder(root.path(), "later", Some(&pe(0x8664)));
    assert_eq!(
        sdl_dir_for(&[
            PathBuf::new(),
            root.path().join("missing"),
            empty,
            x86,
            x64.clone(),
            later
        ]),
        Some(x64)
    );
}

#[test]
fn returns_none_when_no_folder_has_one() {
    let root = tempfile::Builder::new()
        .prefix("playout-sdl-")
        .tempdir()
        .unwrap();
    assert_eq!(sdl_dir_for::<PathBuf>(&[]), None);
    assert_eq!(
        sdl_dir_for(&[
            folder(root.path(), "none", None),
            folder(root.path(), "junk", Some(b"junk"))
        ]),
        None
    );
}
