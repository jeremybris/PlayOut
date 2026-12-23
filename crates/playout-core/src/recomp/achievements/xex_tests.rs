use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use indexmap::IndexMap;

use super::lzx::{lzx_decompress, lzx_decompress_async, position_slots};
use super::testing::{
    build_xdbf, build_xex, build_xiso, canonical_codes, fake_image, lzx_stored, write_lens,
    BuildXdbfOptions, BuildXexOptions, CanonicalCode, FakeAchievement, LzxBits,
};
use super::xdbf::{parse_xdbf, XdbfAchievement};
use super::xdvdfs::read_xdvdfs_root_file;
use super::xex::{
    read_xex_headers, read_xex_title_data, read_xex_title_data_async, xex_image, XexError,
    XexResource,
};

fn achievements() -> Vec<FakeAchievement> {
    vec![
        FakeAchievement {
            id: 1,
            name: "First Blood".into(),
            description: "Win a race.".into(),
            gamerscore: 10,
            ..Default::default()
        },
        FakeAchievement {
            id: 7,
            name: "Secret Road".into(),
            description: "Find the hidden road.".into(),
            unachieved: Some("Keep exploring.".into()),
            gamerscore: 25,
            flags: Some(0x2),
        },
        FakeAchievement {
            id: 12,
            name: "Champion".into(),
            description: "Win every cup.".into(),
            gamerscore: 50,
            ..Default::default()
        },
    ]
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

fn xex(image: &[u8], compression: u8) -> BuildXexOptions {
    BuildXexOptions {
        image: image.to_vec(),
        title_id: "4D5307E6".into(),
        compression,
        ..Default::default()
    }
}

// lzxDecompress

#[test]
fn unpacks_an_uncompressed_block_odd_sized_with_its_padding_byte() {
    let data = b"Hello, recompiled world!"; // 24 bytes
    assert_eq!(
        lzx_decompress(&lzx_stored(data), data.len(), 15).unwrap(),
        data
    );
    let odd = b"odd";
    assert_eq!(lzx_decompress(&lzx_stored(odd), 3, 16).unwrap(), odd);
}

#[test]
fn unpacks_uncompressed_verbatim_and_aligned_blocks_in_one_stream() {
    let mut w = LzxBits::new();
    // No x86 translation.
    w.bits(0, 1);
    // Block 1: uncompressed, 14 bytes.
    let first = b"Hello, world!!";
    w.bits(3, 3)
        .bits(0, 16)
        .bits(first.len() as u32, 8)
        .align_for_raw();
    let mut r = [0u8; 12];
    r[0] = 1;
    r[4] = 1;
    r[8] = 1;
    w.bytes(&r).bytes(first);

    let main_count = 256 + position_slots(15) * 8;
    let mut main_prev = vec![0u32; main_count];
    let mut length_prev = vec![0u32; 249];
    let no_lengths = vec![0u32; 249];

    fn sym(w: &mut LzxBits, codes: &std::collections::HashMap<usize, CanonicalCode>, s: usize) {
        let c = codes[&s];
        w.bits(c.code, c.len);
    }

    // Block 2: verbatim, 7 bytes: A B A, a match (slot 4, one extra bit = offset 3, length 3), B.
    const MATCH_A: usize = 256 + (4 << 3) + 1;
    let mut main2 = vec![0u32; main_count];
    main2[0x41] = 2;
    main2[0x42] = 2;
    main2[MATCH_A] = 1;
    w.bits(1, 3).bits(0, 16).bits(7, 8);
    write_lens(&mut w, &mut main_prev, &main2, 0, 256);
    write_lens(&mut w, &mut main_prev, &main2, 256, main_count);
    write_lens(&mut w, &mut length_prev, &no_lengths, 0, 249);
    let c2 = canonical_codes(&main2);
    sym(&mut w, &c2, 0x41);
    sym(&mut w, &c2, 0x42);
    sym(&mut w, &c2, 0x41);
    sym(&mut w, &c2, MATCH_A);
    w.bits(1, 1); // extra bit: offset 4 - 2 + 1 = 3
    sym(&mut w, &c2, 0x42);

    // Block 3: aligned, 5 bytes: Z, a match (slot 8, 3 extra bits from the aligned tree: offset 14 + 5, length 4).
    const MATCH_B: usize = 256 + (8 << 3) + 2;
    let mut main3 = vec![0u32; main_count];
    main3[0x5a] = 1;
    main3[MATCH_B] = 1;
    w.bits(2, 3).bits(0, 16).bits(5, 8);
    for _ in 0..8 {
        w.bits(3, 3);
    }
    write_lens(&mut w, &mut main_prev, &main3, 0, 256);
    write_lens(&mut w, &mut main_prev, &main3, 256, main_count);
    write_lens(&mut w, &mut length_prev, &no_lengths, 0, 249);
    let c3 = canonical_codes(&main3);
    sym(&mut w, &c3, 0x5a);
    sym(&mut w, &c3, MATCH_B);
    w.bits(5, 3); // aligned symbol 5 (all eight aligned codes are 3 bits: the symbol itself)

    let out = lzx_decompress(&w.done(), 26, 15).unwrap();
    assert_eq!(latin1(&out), "Hello, world!!ABAABABZlo, ");
}

#[test]
fn refuses_a_corrupt_stream() {
    let mut w = LzxBits::new();
    w.bits(0, 1).bits(5, 3).bits(0, 16).bits(4, 8); // block type 5
    assert!(lzx_decompress(&w.done(), 4, 15).is_err());
    assert!(lzx_decompress(&lzx_stored(b"abcd"), 4, 9).is_err());
    // A stored block shorter than the output it claims.
    let stored = lzx_stored(b"abcdefgh");
    assert!(lzx_decompress(&stored[..10], 8, 15).is_err());
}

// lzxDecompress on hostile input

/// A verbatim block claiming `length` bytes of two literals (1-bit codes), with no symbols written after its trees.
fn truncated_verbatim(length: u32) -> Vec<u8> {
    let mut w = LzxBits::new();
    w.bits(0, 1);
    let main_count = 256 + position_slots(15) * 8;
    let mut main = vec![0u32; main_count];
    main[0x41] = 1;
    main[0x42] = 1;
    w.bits(1, 3).bits(length >> 8, 16).bits(length & 0xff, 8);
    write_lens(&mut w, &mut vec![0u32; main_count], &main, 0, 256);
    write_lens(&mut w, &mut vec![0u32; main_count], &main, 256, main_count);
    write_lens(&mut w, &mut vec![0u32; 249], &vec![0u32; 249], 0, 249);
    w.done()
}

#[test]
fn refuses_a_truncated_stream_instead_of_decoding_made_up_bits() {
    // Before: the missing input read as zeros, and this tiny stream decoded to 96 KB of "A".
    let stream = truncated_verbatim(3 * 32768);
    assert!(stream.len() < 200);
    assert!(lzx_decompress(&stream, 3 * 32768, 15).is_err());
    // A stored block cut short is refused too.
    assert!(lzx_decompress(&lzx_stored(&vec![0u8; 40_000])[..1000], 40_000, 15).is_err());
}

#[tokio::test]
async fn gives_the_event_loop_turns_while_it_decodes_a_big_stream() {
    let data = vec![7u8; 1024 * 1024];
    let turn = Arc::new(AtomicBool::new(false));
    let set = turn.clone();
    // (setImmediate: runs when the decoder gives the executor a turn.)
    tokio::spawn(async move { set.store(true, Ordering::SeqCst) });
    let out = lzx_decompress_async(&lzx_stored(&data), data.len(), 17)
        .await
        .unwrap();
    assert!(out == data);
    assert!(turn.load(Ordering::SeqCst));
}

// parseXdbf

#[test]
fn reads_the_achievement_table_with_its_english_texts() {
    let info = parse_xdbf(&build_xdbf(&achievements(), None), None).unwrap();
    assert_eq!(
        info.achievements,
        vec![
            XdbfAchievement {
                id: 1,
                name: "First Blood".into(),
                description: "Win a race.".into(),
                unachieved: "".into(),
                gamerscore: 10,
                flags: 8,
            },
            XdbfAchievement {
                id: 7,
                name: "Secret Road".into(),
                description: "Find the hidden road.".into(),
                unachieved: "Keep exploring.".into(),
                gamerscore: 25,
                flags: 2,
            },
            XdbfAchievement {
                id: 12,
                name: "Champion".into(),
                description: "Win every cup.".into(),
                unachieved: "".into(),
                gamerscore: 50,
                flags: 8,
            },
        ]
    );
}

#[test]
fn uses_the_games_default_language_when_it_has_no_english_texts() {
    fn fr(s: &str) -> String {
        format!("FR {s}")
    }
    fn de(s: &str) -> String {
        format!("DE {s}")
    }
    let other: BTreeMap<u32, fn(&str) -> String> =
        BTreeMap::from([(3, fr as fn(&str) -> String), (5, de as fn(&str) -> String)]);
    let french = build_xdbf(
        &achievements(),
        Some(BuildXdbfOptions {
            default_language: Some(3),
            other: other.clone(),
            no_english: true,
        }),
    );
    assert_eq!(
        parse_xdbf(&french, None).unwrap().achievements[0].name,
        "FR First Blood"
    );
    // English wins over the default language when the game has it.
    let with_english = build_xdbf(
        &achievements(),
        Some(BuildXdbfOptions {
            default_language: Some(3),
            other,
            no_english: false,
        }),
    );
    assert_eq!(
        parse_xdbf(&with_english, None).unwrap().achievements[0].name,
        "First Blood"
    );
}

#[test]
fn refuses_what_is_not_an_xdbf_block_with_achievements() {
    assert!(parse_xdbf(b"not xdbf at all, nothing here", None).is_none());
    assert!(parse_xdbf(&[0u8; 10], None).is_none());
}

// XEX2

fn image() -> Vec<u8> {
    fake_image(&build_xdbf(&achievements(), None))
}

#[test]
fn reads_the_headers_title_id_image_base_and_size_resources() {
    let image = image();
    let h = read_xex_headers(&build_xex(xex(&image, 1))).unwrap();
    assert_eq!(h.title_id.as_deref(), Some("4D5307E6"));
    assert_eq!(h.image_base, 0x82000000);
    assert_eq!(h.image_size as usize, image.len());
    assert_eq!(h.encryption, 1);
    assert_eq!(h.compression, 1);
    assert_eq!(
        h.resources,
        vec![XexResource {
            name: "4D5307E6".into(),
            address: 0x82000400,
            size: image.len() as u32 - 0x500,
        }]
    );
}

#[test]
fn decrypts_and_unpacks_an_uncompressed_basic_and_lzx_image() {
    let image = image();
    // uncompressed, basic, LZX
    for compression in [0u8, 1, 2] {
        let encrypted = build_xex(xex(&image, compression));
        assert!(
            xex_image(&encrypted, None).unwrap() == image,
            "compression {compression}"
        );
        let plain = build_xex(BuildXexOptions {
            encrypt: Some(false),
            ..xex(&image, compression)
        });
        assert!(
            xex_image(&plain, None).unwrap() == image,
            "compression {compression}, not encrypted"
        );
    }
}

#[test]
fn opens_a_development_kit_executable_too() {
    let image = image();
    let devkit = build_xex(BuildXexOptions {
        devkit: true,
        ..xex(&image, 1)
    });
    assert!(xex_image(&devkit, None).unwrap() == image);
}

#[test]
fn finds_the_games_achievement_table_in_its_resources() {
    let data = read_xex_title_data(&build_xex(xex(&image(), 2))).unwrap();
    assert_eq!(data.title_id.as_deref(), Some("4D5307E6"));
    let names: Vec<String> = parse_xdbf(&data.xdbf.unwrap(), None)
        .unwrap()
        .achievements
        .into_iter()
        .map(|a| a.name)
        .collect();
    assert_eq!(names, ["First Blood", "Secret Road", "Champion"]);
}

#[test]
fn refuses_a_file_that_is_not_an_xex2_executable_or_that_cannot_be_decrypted() {
    assert!(read_xex_headers(b"MZ not an xex")
        .unwrap_err()
        .is::<XexError>());
    let mut file = build_xex(xex(&image(), 1));
    file[0x300 + 0x150..0x300 + 0x160].fill(0x55); // a wrong file key
    assert!(xex_image(&file, None).unwrap_err().is::<XexError>());
}

#[tokio::test]
async fn refuses_an_lzx_image_far_bigger_than_its_compressed_data_a_decompression_bomb() {
    let image = image();
    let mut file = build_xex(BuildXexOptions {
        encrypt: Some(false),
        ..xex(&image, 2)
    });
    // Claim 100 MB from a stream of a few kilobytes.
    file[0x300 + 0x04..0x300 + 0x08].copy_from_slice(&(100u32 * 1024 * 1024).to_be_bytes());
    let err = xex_image(&file, None).unwrap_err();
    assert!(err.to_string().contains("too big"), "{err}");
    // And anything over 128 MB, whatever the compression.
    let mut basic = build_xex(BuildXexOptions {
        encrypt: Some(false),
        ..xex(&image, 1)
    });
    basic[0x300 + 0x04..0x300 + 0x08].copy_from_slice(&(200u32 * 1024 * 1024).to_be_bytes());
    let err = xex_image(&basic, None).unwrap_err();
    assert!(err.to_string().contains("bad image size"), "{err}");
    assert!(read_xex_title_data_async(&file)
        .await
        .unwrap_err()
        .is::<XexError>());
}

#[tokio::test]
async fn reads_the_title_data_in_steps_for_the_main_process_with_the_same_answer() {
    let file = build_xex(xex(&image(), 2));
    let steps = read_xex_title_data_async(&file).await.unwrap();
    let once = read_xex_title_data(&file).unwrap();
    assert_eq!(steps.title_id, once.title_id);
    assert!(once.xdbf.is_some());
    assert!(steps.xdbf == once.xdbf);
}

// readXdvdfsRootFile

#[tokio::test]
async fn takes_default_xex_out_of_a_disc_image_any_case() {
    let dir = tempfile::Builder::new()
        .prefix("playout-xiso-")
        .tempdir()
        .unwrap();
    let xex = b"pretend executable bytes".to_vec();
    let iso = dir.path().join("game.iso");
    let files: IndexMap<String, Vec<u8>> = IndexMap::from([
        ("a.txt".to_string(), b"readme".to_vec()),
        ("Default.xex".to_string(), xex.clone()),
        ("z.bin".to_string(), vec![0u8; 5]),
    ]);
    std::fs::write(&iso, build_xiso(&files)).unwrap();
    assert_eq!(
        read_xdvdfs_root_file(&iso, "default.xex").await.unwrap(),
        Some(xex)
    );
    assert_eq!(
        read_xdvdfs_root_file(&iso, "missing.xex").await.unwrap(),
        None
    );
    let plain = dir.path().join("plain.bin");
    std::fs::write(&plain, vec![0u8; 100_000]).unwrap();
    assert_eq!(
        read_xdvdfs_root_file(&plain, "default.xex").await.unwrap(),
        None
    );
}
