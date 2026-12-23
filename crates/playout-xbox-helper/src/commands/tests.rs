//! The commands end to end on small images made here: every conversion there and back.

use std::collections::BTreeMap;

use super::*;

fn token() -> CancelToken {
    CancelToken::new()
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A small game folder: nested folders, an empty folder, an empty file, mixed-case and Latin-1 names, and a
/// `default.xbe` with a certificate.
fn make_game(root: &Path) {
    let write = |relative: &str, data: &[u8]| {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
    };
    let mut xbe = vec![0u8; 0x1000];
    xbe[..4].copy_from_slice(b"XBEH");
    xbe[0x104..0x108].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    xbe[0x118..0x11C].copy_from_slice(&0x0001_0178u32.to_le_bytes());
    xbe[0x178..0x17C].copy_from_slice(&0x1D0u32.to_le_bytes());
    xbe[0x180..0x184].copy_from_slice(&0x4D53_0004u32.to_le_bytes());
    for (i, unit) in " Test Game ".encode_utf16().enumerate() {
        xbe[0x184 + i * 2..0x186 + i * 2].copy_from_slice(&unit.to_le_bytes());
    }
    write("default.xbe", &xbe);
    write("a.txt", b"hello xbox\r\n");
    write("B.txt", b"upper");
    write("_under.bin", &[7u8; 3000]);
    write("caf\u{e9}.txt", b"latin-1 name");
    write("empty.bin", b"");
    let noise: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    write("media/big.dat", &noise);
    write("media/zeros.dat", &vec![0u8; 100_000]);
    for i in 0..40 {
        write(&format!("media/many/file{i:02}_{}.bin", "x".repeat(i % 9)), &vec![i as u8; i * 37 + 1]);
    }
    write("Media2/Sub/deep.bin", b"deep");
    fs::create_dir_all(root.join("EmptyDir")).unwrap();
    fs::create_dir_all(root.join("media/emptier/deeper")).unwrap();
}

/// path -> bytes of every file under a folder.
fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    image_tree::from_folder(root)
        .unwrap()
        .into_iter()
        .map(|file| {
            let data = read_all(&image_tree::host_path(root, &file.path));
            (file.path, data)
        })
        .collect()
}

fn assert_same_but_timestamp(a: &Path, b: &Path) {
    let (mut left, mut right) = (read_all(a), read_all(b));
    assert_eq!(left.len(), right.len());
    left[0x1001C..0x10024].fill(0);
    right[0x1001C..0x10024].fill(0);
    assert!(left == right, "{} and {} differ", a.display(), b.display());
}

#[test]
fn every_conversion_round_trips() {
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    make_game(&game);
    let files = snapshot(&game);
    let at = |name: &str| temp.path().join(name);

    // folder -> ISO -> folder
    assert_eq!(pack(&text(&game), &text(&at("out.iso")), false, &token()).unwrap(), 0);
    assert_eq!(fs::metadata(at("out.iso")).unwrap().len() % 0x10000, 0);
    assert!(!at("out.playout-partial.iso").exists());
    assert_eq!(extract(&text(&at("out.iso")), &text(&at("ex_iso")), false, &token()).unwrap(), 0);
    assert_eq!(snapshot(&at("ex_iso")), files);
    assert!(at("ex_iso/EmptyDir").is_dir() && at("ex_iso/media/emptier/deeper").is_dir());
    assert_eq!(info(&text(&at("out.iso"))).unwrap(), 0);

    // an optimized image is left alone, an existing output is not replaced without --overwrite
    assert_eq!(trim(&text(&at("out.iso")), &text(&at("trimmed.iso")), false, &token()).unwrap(), 0);
    assert!(!at("trimmed.iso").exists());
    assert!(matches!(
        pack(&text(&game), &text(&at("out.iso")), false, &token()),
        Err(HelperError::User(message)) if message.ends_with("already exists (pass --overwrite to replace it)")
    ));

    // ISO -> ZAR and folder -> ZAR, then back
    assert_eq!(zar(&text(&at("out.iso")), &text(&at("iso.zar")), false, &token()).unwrap(), 0);
    assert_eq!(zar(&text(&game), &text(&at("dir.zar")), false, &token()).unwrap(), 0);
    assert_eq!(info(&text(&at("dir.zar"))).unwrap(), 0);
    assert_eq!(extract(&text(&at("iso.zar")), &text(&at("ex_zar")), false, &token()).unwrap(), 0);
    assert_eq!(snapshot(&at("ex_zar")), files);
    assert_eq!(to_iso(&text(&at("dir.zar")), &text(&at("back_zar.iso")), false, &token()).unwrap(), 0);
    assert_eq!(extract(&text(&at("back_zar.iso")), &text(&at("ex_back")), false, &token()).unwrap(), 0);
    assert_eq!(snapshot(&at("ex_back")), files);

    // ISO -> CHD -> ISO, byte for byte
    assert_eq!(chd(&text(&at("out.iso")), &text(&at("out.chd")), false, &token()).unwrap(), 0);
    assert_eq!(info(&text(&at("out.chd"))).unwrap(), 0);
    assert_eq!(read(&text(&at("out.chd")), "65536", "20", &token()).unwrap(), 0);
    assert_eq!(extract(&text(&at("out.chd")), &text(&at("ex_chd")), false, &token()).unwrap(), 0);
    assert_eq!(snapshot(&at("ex_chd")), files);
    assert_eq!(to_iso(&text(&at("out.chd")), &text(&at("back_chd.iso")), false, &token()).unwrap(), 0);
    assert!(read_all(&at("out.iso")) == read_all(&at("back_chd.iso")));
    let mut stream = chd_io::ChdStream::new(chd_io::open(&at("out.chd")).unwrap());
    let mut magic = [0u8; 20];
    stream.read_exact_at(0x10000, &mut magic).unwrap();
    assert_eq!(&magic, b"MICROSOFT*XBOX*MEDIA");
    assert_eq!(chd_io::classify(&at("out.chd")).unwrap(), Some("dvd"));
}

#[test]
fn an_unoptimized_image_and_a_full_dump_are_trimmed() {
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    make_game(&game);
    let files = snapshot(&game);
    let at = |name: &str| temp.path().join(name);
    assert_eq!(pack(&text(&game), &text(&at("out.iso")), false, &token()).unwrap(), 0);

    // Without the optimized tag the image is rewritten; the result holds the same files and timestamp.
    let mut plain = read_all(&at("out.iso"));
    plain[31337..31337 + 24].fill(0);
    fs::write(at("plain.iso"), &plain).unwrap();
    assert_eq!(trim(&text(&at("plain.iso")), &text(&at("trimmed.iso")), false, &token()).unwrap(), 0);
    let trimmed = read_all(&at("trimmed.iso"));
    assert_eq!(&trimmed[31337..31337 + 8], b"in!xiso!");
    assert_eq!(trimmed[0x1001C..0x10024], plain[0x1001C..0x10024]);
    assert_eq!(extract(&text(&at("trimmed.iso")), &text(&at("ex_trim")), false, &token()).unwrap(), 0);
    assert_eq!(snapshot(&at("ex_trim")), files);

    // A full dump: the game partition behind a video partition, at the XGD3 offset.
    {
        let mut dump = File::create(at("dump.iso")).unwrap();
        dump.set_len(0x0208_0000).unwrap();
        use std::io::{Seek, SeekFrom};
        dump.seek(SeekFrom::Start(0x0208_0000)).unwrap();
        dump.write_all(&plain).unwrap();
    }
    let located = locate(&text(&at("dump.iso"))).unwrap();
    assert!(located.is_redump());
    assert_eq!(located.partition_offset(), 0x0208_0000);
    assert_eq!(located.volume.disc_format, "XGD3");
    assert_eq!(trim(&text(&at("dump.iso")), &text(&at("game.iso")), false, &token()).unwrap(), 0);
    assert!(read_all(&at("game.iso")) == trimmed);
    assert_eq!(chd(&text(&at("dump.iso")), &text(&at("game.chd")), false, &token()).unwrap(), 0);
    assert!(!at("game.playout-partial-source.iso").exists());
    assert_eq!(to_iso(&text(&at("game.chd")), &text(&at("from_chd.iso")), false, &token()).unwrap(), 0);
    assert!(read_all(&at("from_chd.iso")) == trimmed);
}

/// A CSO of `image`: version 1 (DEFLATE, flagged sectors are raw) or 2 (LZ4 with a size word, flagged
/// sectors are compressed).
fn make_cso(image: &[u8], version: u8) -> Vec<u8> {
    let sectors = image.len().div_ceil(2048);
    let mut index = Vec::with_capacity(sectors + 1);
    let mut body = Vec::new();
    let base = 24 + (sectors + 1) * 4;
    for chunk in image.chunks(2048) {
        let mut sector = chunk.to_vec();
        sector.resize(2048, 0);
        let offset = (base + body.len()) as u32;
        let packed = if version == 1 {
            let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(&sector).unwrap();
            encoder.finish().unwrap()
        } else {
            let block = lz4_flex::block::compress(&sector);
            let mut packed = (block.len() as u32).to_le_bytes().to_vec();
            packed.extend_from_slice(&block);
            packed
        };
        let compressed = packed.len() + 16 < 2048;
        let flagged = if version == 1 { !compressed } else { compressed };
        index.push(offset | if flagged { 0x8000_0000 } else { 0 });
        body.extend_from_slice(if compressed { &packed } else { &sector });
    }
    index.push((base + body.len()) as u32);
    let mut out = b"CISO".to_vec();
    out.extend_from_slice(&24u32.to_le_bytes());
    out.extend_from_slice(&(image.len() as u64).to_le_bytes());
    out.extend_from_slice(&2048u32.to_le_bytes());
    out.extend_from_slice(&[version, 0, 0, 0]);
    for entry in index {
        out.extend_from_slice(&entry.to_le_bytes());
    }
    out.extend_from_slice(&body);
    out
}

/// A CCI of `image`: sectors raw or LZ4 behind a padding-length byte, aligned to 4, index at the end.
fn make_cci(image: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 32];
    let mut index = Vec::new();
    for sector in image.chunks(2048) {
        let block = lz4_flex::block::compress(sector);
        let position = (out.len() / 4) as u32;
        if block.len() + 1 + 3 < 2048 {
            let padding = (4 - (block.len() + 1) % 4) % 4;
            out.push(padding as u8);
            out.extend_from_slice(&block);
            out.extend(std::iter::repeat(0).take(padding));
            index.push(position | 0x8000_0000);
        } else {
            out.extend_from_slice(sector);
            index.push(position);
        }
    }
    index.push((out.len() / 4) as u32);
    let index_offset = out.len() as u64;
    for entry in index {
        out.extend_from_slice(&entry.to_le_bytes());
    }
    out[..4].copy_from_slice(b"CCIM");
    out[4..8].copy_from_slice(&32u32.to_le_bytes());
    out[8..16].copy_from_slice(&(image.len() as u64).to_le_bytes());
    out[16..24].copy_from_slice(&index_offset.to_le_bytes());
    out[24..28].copy_from_slice(&2048u32.to_le_bytes());
    out[28] = 1;
    out[29] = 2;
    out
}

#[test]
fn compressed_containers_decompress_to_the_same_image() {
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    make_game(&game);
    let files = snapshot(&game);
    let at = |name: &str| temp.path().join(name);
    assert_eq!(pack(&text(&game), &text(&at("out.iso")), false, &token()).unwrap(), 0);
    let image = read_all(&at("out.iso"));

    fs::write(at("v1.cso"), make_cso(&image, 1)).unwrap();
    fs::write(at("v2.cso"), make_cso(&image, 2)).unwrap();
    fs::write(at("game.cci"), make_cci(&image)).unwrap();
    // a container is known by its content when its name does not say
    fs::write(at("renamed.bin"), make_cci(&image)).unwrap();
    assert_eq!(detect(&text(&at("v1.cso"))).unwrap(), "cso");
    assert_eq!(detect(&text(&at("renamed.bin"))).unwrap(), "cci");
    assert_eq!(detect(&text(&at("out.iso"))).unwrap(), "iso");

    for (name, back) in [("v1.cso", "v1.iso"), ("v2.cso", "v2.iso"), ("game.cci", "cci.iso")] {
        assert_eq!(info(&text(&at(name))).unwrap(), 0);
        assert_eq!(to_iso(&text(&at(name)), &text(&at(back)), false, &token()).unwrap(), 0);
        assert!(read_all(&at(back)) == image, "{name} did not decompress to the image");
    }
    assert_eq!(extract(&text(&at("v2.cso")), &text(&at("ex_cso")), false, &token()).unwrap(), 0);
    assert_eq!(snapshot(&at("ex_cso")), files);
    assert_same_but_timestamp(&at("out.iso"), &at("v1.iso"));
}

#[test]
fn wrong_inputs_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let at = |name: &str| temp.path().join(name);
    let refused = |result: Result<i32>| match result {
        Err(error) => {
            assert!(error.is_refusal(), "{error}");
            error.describe()
        }
        Ok(code) => panic!("expected a refusal, got exit code {code}"),
    };

    assert!(refused(info(&text(&at("missing.iso")))).ends_with("missing.iso not found"));
    fs::write(at("noise.iso"), vec![0x55u8; 0x20000]).unwrap();
    assert_eq!(
        refused(info(&text(&at("noise.iso")))),
        "not an Xbox or Xbox 360 disc image (no XDVDFS file system found)"
    );
    assert_eq!(refused(to_iso(&text(&at("noise.iso")), &text(&at("x.iso")), false, &token())),
        "toiso needs a .chd, .zar, .cso or .cci file, not iso");
    assert_eq!(refused(read(&text(&at("noise.iso")), "0", "16", &token())), "read needs a CHD file");
    assert_eq!(
        refused(read(&text(&at("noise.iso")), "-1", "16", &token())),
        "read: the offset must be a whole number of bytes"
    );
    assert_eq!(
        refused(read(&text(&at("noise.iso")), "0", "1048577", &token())),
        "read: the length must be 1 to 1048576 bytes"
    );
    fs::create_dir_all(at("empty")).unwrap();
    assert_eq!(refused(pack(&text(&at("empty")), &text(&at("e.iso")), false, &token())), "the folder holds no files");
    assert_eq!(
        refused(pack(&text(&at("empty")), &text(&at("empty/in.iso")), false, &token())),
        "the image cannot be written inside the folder it is made from"
    );
}

#[test]
fn partial_names_keep_the_extension() {
    let partial = partial_file("some/dir/game.iso");
    assert_eq!(file_name(&partial), "game.playout-partial.iso");
    assert_eq!(file_name(&partial_file("noext")), "noext.playout-partial");
    assert_eq!(split_extension("a.b.chd"), ("a.b", ".chd"));
    assert_eq!(split_extension("dot."), ("dot", ""));
}
