use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use parking_lot::Mutex;
use rand::RngCore;
use tokio_util::sync::CancellationToken;

use super::ps4_pkg::{
    entry_name, parse_dirents, pfsc_block, read_pkg_header, unpack_ps4_pkg, unpacking_folder,
    xts_sectors, AbortError, Dirent, PfsKeys, PkgError, UnpackOptions, UnpackProgress,
    XtsDirection,
};
use super::test_helpers::{build_fake_pkg, FakePkgFile, FakePkgOptions};

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-ps4pkg-")
        .tempdir()
        .unwrap()
}

/// Bytes that do not compress (so a block is stored, not deflated).
fn noise(length: usize) -> Vec<u8> {
    let mut b = vec![0u8; length];
    // The original's arithmetic, in JavaScript's numbers: `(x * 1103515245 + 12345) >>> 0`.
    let mut x: f64 = 1.0;
    for byte in b.iter_mut() {
        x = (x * 1_103_515_245.0 + 12_345.0) % 4_294_967_296.0;
        *byte = ((x as u32) >> 24) as u8;
    }
    b
}

fn file(path: &str, data: Vec<u8>) -> FakePkgFile {
    FakePkgFile {
        path: path.to_string(),
        data,
    }
}

fn game() -> Vec<FakePkgFile> {
    // Three blocks: one that compresses, one stored, and a short tail.
    let mut big = vec![7u8; 0x10000];
    big.extend_from_slice(&noise(0x10000));
    big.extend_from_slice(b"tail");
    vec![
        file("eboot.bin", b"\x4f\x15\x3d\x1d the game".to_vec()),
        file("Media/big.dat", big),
        file("Media/Sub/deep.txt", b"deep".to_vec()),
        file("sce_module/libc.prx", b"module".to_vec()),
        file("empty.bin", Vec::new()),
    ]
}

fn pkg_of(files: Vec<FakePkgFile>) -> Vec<u8> {
    build_fake_pkg(FakePkgOptions {
        files,
        ..FakePkgOptions::default()
    })
}

fn write(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, data).unwrap();
    path
}

/// `join(dir, ...path.split('/'))`.
fn below(dir: &Path, path: &str) -> PathBuf {
    let mut out = dir.to_path_buf();
    for part in path.split('/') {
        out.push(part);
    }
    out
}

/// `readdir(dir)`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn random_bytes(length: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; length];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes
}

/// `deflateSync(data)`.
fn deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn is_pkg_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<PkgError>().is_some()
}

// --- entryName ---

#[test]
fn names_the_sce_sys_entries_numbered_ranges_included() {
    let name = |id: u32| entry_name(id);
    assert_eq!(name(0x1000).as_deref(), Some("param.sfo"));
    assert_eq!(name(0x1200).as_deref(), Some("icon0.png"));
    assert_eq!(name(0x1201).as_deref(), Some("icon0_00.png"));
    assert_eq!(name(0x121f).as_deref(), Some("icon0_30.png"));
    assert_eq!(
        name(0x1261).as_deref(),
        Some("changeinfo/changeinfo_00.xml")
    );
    assert_eq!(name(0x1400).as_deref(), Some("trophy/trophy00.trp"));
    assert_eq!(name(0x1463).as_deref(), Some("trophy/trophy99.trp"));
    assert_eq!(name(0x1600).as_deref(), Some("keymap_rp/001.png"));
    assert_eq!(name(0x1609).as_deref(), Some("keymap_rp/010.png"));
    assert_eq!(name(0x1610).as_deref(), Some("keymap_rp/00/001.png"));
    assert_eq!(name(0x17f9).as_deref(), Some("keymap_rp/30/010.png"));
    assert_eq!(name(0x160a), None);
    assert_eq!(name(0x161a), None);
    assert_eq!(name(0x10), None);
}

// --- xtsSectors ---

/// AES-XTS of one sector as IEEE 1619 writes it down, the tweak kept as one 128-bit number: what `xts_sectors` is
/// checked against.
///
/// PORT-NOTE: the original compared with OpenSSL's `aes-128-xts` where Node has it; no XTS implementation is among
/// the crate's dependencies, so the reference is this second, differently written one.
fn reference_xts_encrypt(keys: &PfsKeys, sector: u64, plain: &[u8]) -> Vec<u8> {
    let tweak_cipher = Aes128::new(GenericArray::from_slice(&keys.tweak_key));
    let data_cipher = Aes128::new(GenericArray::from_slice(&keys.data_key));
    let mut first = [0u8; 16];
    first[..8].copy_from_slice(&sector.to_le_bytes());
    tweak_cipher.encrypt_block(GenericArray::from_mut_slice(&mut first));
    let mut tweak = u128::from_le_bytes(first);
    let mut out = Vec::with_capacity(plain.len());
    for block in plain.chunks_exact(16) {
        let mut word = [0u8; 16];
        word.copy_from_slice(block);
        let mut x = (u128::from_le_bytes(word) ^ tweak).to_le_bytes();
        data_cipher.encrypt_block(GenericArray::from_mut_slice(&mut x));
        out.extend_from_slice(&(u128::from_le_bytes(x) ^ tweak).to_le_bytes());
        tweak = (tweak << 1) ^ if tweak >> 127 == 1 { 0x87 } else { 0 };
    }
    out
}

#[test]
fn matches_standard_aes_xts_openssl_and_leaves_the_first_16_sectors_as_they_are() {
    let mut data_key = [0u8; 16];
    let mut tweak_key = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut data_key);
    rand::thread_rng().fill_bytes(&mut tweak_key);
    let keys = PfsKeys {
        data_key,
        tweak_key,
    };
    let plain = random_bytes(0x1000 * 20);
    let mut data = plain.clone();
    xts_sectors(&keys, &mut data, 0, XtsDirection::Encrypt);
    assert_eq!(data[..0x10000], plain[..0x10000]);
    for sector in 16..20usize {
        let at = sector * 0x1000;
        let reference = reference_xts_encrypt(&keys, sector as u64, &plain[at..at + 0x1000]);
        assert_ne!(reference, plain[at..at + 0x1000]);
        assert_eq!(reference, data[at..at + 0x1000]);
    }
    xts_sectors(&keys, &mut data, 0, XtsDirection::Decrypt);
    assert_eq!(data, plain);
}

// --- pfscBlock ---

#[test]
fn passes_stored_blocks_inflates_compressed_ones_and_fills_empty_ones() {
    let raw = noise(0x100);
    assert_eq!(pfsc_block(&raw, 0x100).unwrap(), raw);
    assert_eq!(
        pfsc_block(&deflate(&[3u8; 0x100]), 0x100).unwrap(),
        vec![3u8; 0x100]
    );
    assert_eq!(pfsc_block(&[], 0x100).unwrap(), vec![0u8; 0x100]);
    assert!(is_pkg_error(&pfsc_block(b"not zlib", 0x100).unwrap_err()));
    // A block that would inflate past its size is refused without inflating it all.
    assert!(is_pkg_error(
        &pfsc_block(&deflate(&vec![0u8; 0x100000]), 0x100).unwrap_err()
    ));
    // (That one is larger than a block even compressed; this one is not, and inflates to more than a block.)
    let small = deflate(&vec![0u8; 0x8000]);
    assert!(small.len() < 0x100);
    assert!(is_pkg_error(&pfsc_block(&small, 0x100).unwrap_err()));
}

// --- parseDirents ---

#[test]
fn reads_entries_up_to_an_empty_one() {
    let mut b = vec![0u8; 64];
    b[0..4].copy_from_slice(&5u32.to_le_bytes());
    b[4..8].copy_from_slice(&2u32.to_le_bytes());
    b[8..12].copy_from_slice(&3u32.to_le_bytes());
    b[12..16].copy_from_slice(&24u32.to_le_bytes());
    b[16..19].copy_from_slice(b"abc");
    assert_eq!(
        parse_dirents(&b),
        vec![Dirent {
            ino: 5,
            r#type: 2,
            name: "abc".to_string()
        }]
    );
}

// --- unpackPs4Pkg ---

#[tokio::test]
async fn unpacks_a_fake_package_game_files_from_its_file_system_sce_sys_from_its_entries() {
    let tmp = temp();
    let dir = tmp.path();
    let sfo = b"\0PSF fake param".to_vec();
    let license = b"license data, locked with DK3".to_vec();
    let pkg = write(
        dir,
        "Game.pkg",
        &build_fake_pkg(FakePkgOptions {
            files: game(),
            entries: Some(BTreeMap::from([
                (0x1000, sfo.clone()),
                (0x1200, b"png".to_vec()),
                (0x1400, b"trophy".to_vec()),
                (0x400, license.clone()),
            ])),
            locked: Some(vec![0x400]),
            ..FakePkgOptions::default()
        }),
    );
    let out = dir.join("Game");
    let reports: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let result = unpack_ps4_pkg(
        &pkg,
        &out,
        UnpackOptions {
            signal: None,
            on_progress: Some({
                let reports = reports.clone();
                Arc::new(move |p: UnpackProgress| reports.lock().push(p.done))
            }),
        },
    )
    .await
    .unwrap();
    for f in game() {
        assert_eq!(std::fs::read(below(&out, &f.path)).unwrap(), f.data);
    }
    assert_eq!(
        std::fs::read(out.join("sce_sys").join("param.sfo")).unwrap(),
        sfo
    );
    assert_eq!(
        std::fs::read_to_string(out.join("sce_sys").join("icon0.png")).unwrap(),
        "png"
    );
    assert_eq!(
        std::fs::read_to_string(out.join("sce_sys").join("trophy").join("trophy00.trp")).unwrap(),
        "trophy"
    );
    assert_eq!(
        std::fs::read(out.join("sce_sys").join("license.dat")).unwrap(),
        license
    );
    assert_eq!(result.header.title_id, "CUSA99999");
    assert_eq!(result.files, game().len() as u64 + 4);
    assert_eq!(
        result.bytes,
        game().iter().map(|f| f.data.len() as u64).sum::<u64>()
    );
    assert_eq!(reports.lock().last().copied(), Some(result.bytes));
    assert_eq!(
        read_pkg_header(&pkg)
            .await
            .unwrap()
            .map(|header| header.content_id),
        Some("UP0000-CUSA99999_00-PLAYOUTTEST00001".to_string())
    );
}

#[tokio::test]
async fn refuses_a_retail_package_its_image_key_is_not_locked_with_the_fake_key() {
    let tmp = temp();
    let dir = tmp.path();
    let pkg = write(
        dir,
        "Retail.pkg",
        &build_fake_pkg(FakePkgOptions {
            files: game(),
            retail: Some(true),
            ..FakePkgOptions::default()
        }),
    );
    let out = dir.join("Retail");
    let err = unpack_ps4_pkg(&pkg, &out, UnpackOptions::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("retail package"), "{err}");
    assert!(!out.exists());
}

#[tokio::test]
async fn refuses_a_file_that_is_not_a_ps4_package_and_a_cut_off_one() {
    let tmp = temp();
    let dir = tmp.path();
    let mut ps3 = vec![0u8; 0x1000];
    ps3[0..4].copy_from_slice(&0x7f50_4b47u32.to_be_bytes());
    let err = unpack_ps4_pkg(
        write(dir, "PS3.pkg", &ps3),
        dir.join("a"),
        UnpackOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not a PS4 package"), "{err}");
    let whole = pkg_of(game());
    let err = unpack_ps4_pkg(
        write(dir, "Cut.pkg", &whole[..whole.len() - 0x20000]),
        dir.join("b"),
        UnpackOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(is_pkg_error(&err), "{err}");
}

#[tokio::test]
async fn stops_when_told_to_half_way_leaving_nothing_behind() {
    let tmp = temp();
    let dir = tmp.path();
    let pkg = write(dir, "Game.pkg", &pkg_of(game()));
    let controller = CancellationToken::new();
    let out = dir.join("Game");
    let err = unpack_ps4_pkg(
        &pkg,
        &out,
        UnpackOptions {
            signal: Some(controller.clone()),
            on_progress: Some({
                let controller = controller.clone();
                Arc::new(move |_p: UnpackProgress| controller.cancel())
            }),
        },
    )
    .await
    .unwrap_err();
    assert!(err.downcast_ref::<AbortError>().is_some(), "{err}");
    assert_eq!(names(dir), vec!["Game.pkg"]);
}

#[tokio::test]
async fn writes_into_a_hidden_folder_first_replacing_one_an_earlier_quit_left_behind() {
    let tmp = temp();
    let dir = tmp.path();
    let pkg = write(dir, "Game.pkg", &pkg_of(game()));
    let out = dir.join("Game");
    assert_eq!(unpacking_folder(&out), dir.join(".Game.unpacking"));
    std::fs::create_dir(unpacking_folder(&out)).unwrap();
    std::fs::write(unpacking_folder(&out).join("stale.bin"), "old").unwrap();
    unpack_ps4_pkg(&pkg, &out, UnpackOptions::default())
        .await
        .unwrap();
    assert_eq!(names(dir), vec!["Game", "Game.pkg"]);
    assert_eq!(
        names(&out),
        vec!["Media", "eboot.bin", "empty.bin", "sce_module"]
    );
}

#[tokio::test]
async fn leaves_a_folder_of_the_same_name_that_appears_meanwhile_alone() {
    let tmp = temp();
    let dir = tmp.path();
    let pkg = write(dir, "Game.pkg", &pkg_of(game()));
    let out = dir.join("Game");
    let made = Arc::new(AtomicBool::new(false));
    let err = unpack_ps4_pkg(
        &pkg,
        &out,
        UnpackOptions {
            signal: None,
            on_progress: Some({
                let out = out.clone();
                Arc::new(move |_p: UnpackProgress| {
                    if made.swap(true, Ordering::SeqCst) {
                        return;
                    }
                    std::fs::create_dir(&out).unwrap();
                    std::fs::write(out.join("theirs.txt"), "theirs").unwrap();
                })
            }),
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("appeared while unpacking"),
        "{err}"
    );
    assert_eq!(names(&out), vec!["theirs.txt"]);
    assert!(!unpacking_folder(&out).exists());
}

/// Not in the original: Rust's rename would replace an empty folder on Windows, where Node's refused to.
#[cfg(windows)]
#[tokio::test]
async fn leaves_an_empty_folder_of_the_same_name_alone_too() {
    let tmp = temp();
    let dir = tmp.path();
    let pkg = write(dir, "Game.pkg", &pkg_of(game()));
    let out = dir.join("Game");
    std::fs::create_dir(&out).unwrap();
    let err = unpack_ps4_pkg(&pkg, &out, UnpackOptions::default())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("appeared while unpacking"),
        "{err}"
    );
    assert_eq!(names(&out), Vec::<String>::new());
    assert!(!unpacking_folder(&out).exists());
}

#[tokio::test]
async fn never_writes_outside_the_game_folder() {
    let tmp = temp();
    let dir = tmp.path();
    let pkg = write(
        dir,
        "Evil.pkg",
        &pkg_of(vec![file("../escape.txt", b"x".to_vec())]),
    );
    let err = unpack_ps4_pkg(&pkg, dir.join("Evil"), UnpackOptions::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unusable name"), "{err}");
    assert!(!dir.join("escape.txt").exists());
}
