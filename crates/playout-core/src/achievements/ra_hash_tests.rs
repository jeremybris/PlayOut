use std::io::Write;

use md5::{Digest, Md5};

use super::ra_hash::{can_hash, hash_buffer, match_title, ra_console_for, ra_hash_rom, RA_CONSOLE};

fn md5(parts: &[&[u8]]) -> String {
    let mut hash = Md5::new();
    for p in parts {
        hash.update(p);
    }
    hex::encode(hash.finalize())
}

/// `size` bytes of a deterministic, non-repeating-looking pattern.
fn bytes(size: usize, seed: usize) -> Vec<u8> {
    (0..size)
        .map(|i| ((i * 31 + seed * 17 + (i >> 8)) & 0xff) as u8)
        .collect()
}

struct ZipEntry {
    name: &'static str,
    data: Vec<u8>,
    /// 0 (stored) or 8 (deflated).
    method: u16,
}

fn deflate_raw(data: &[u8]) -> Vec<u8> {
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).expect("deflate");
    encoder.finish().expect("deflate")
}

/// A minimal zip: a local header per entry, a central directory and an end-of-central-directory record.
fn build_zip(entries: &[ZipEntry]) -> Vec<u8> {
    let mut locals: Vec<u8> = Vec::new();
    let mut centrals: Vec<u8> = Vec::new();
    let mut offset: u32 = 0;
    for entry in entries {
        let method = entry.method;
        let name = entry.name.as_bytes();
        let body = if method == 8 {
            deflate_raw(&entry.data)
        } else {
            entry.data.clone()
        };
        let mut local = [0u8; 30];
        local[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
        local[4..6].copy_from_slice(&20u16.to_le_bytes());
        local[6..8].copy_from_slice(&0u16.to_le_bytes());
        local[8..10].copy_from_slice(&method.to_le_bytes());
        local[14..18].copy_from_slice(&0u32.to_le_bytes()); // crc32: not checked by the reader
        local[18..22].copy_from_slice(&(body.len() as u32).to_le_bytes());
        local[22..26].copy_from_slice(&(entry.data.len() as u32).to_le_bytes());
        local[26..28].copy_from_slice(&(name.len() as u16).to_le_bytes());
        local[28..30].copy_from_slice(&0u16.to_le_bytes());
        locals.extend_from_slice(&local);
        locals.extend_from_slice(name);
        locals.extend_from_slice(&body);

        let mut central = [0u8; 46];
        central[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
        central[4..6].copy_from_slice(&20u16.to_le_bytes());
        central[6..8].copy_from_slice(&20u16.to_le_bytes());
        central[8..10].copy_from_slice(&0u16.to_le_bytes());
        central[10..12].copy_from_slice(&method.to_le_bytes());
        central[16..20].copy_from_slice(&0u32.to_le_bytes());
        central[20..24].copy_from_slice(&(body.len() as u32).to_le_bytes());
        central[24..28].copy_from_slice(&(entry.data.len() as u32).to_le_bytes());
        central[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        central[30..32].copy_from_slice(&0u16.to_le_bytes());
        central[32..34].copy_from_slice(&0u16.to_le_bytes());
        central[42..46].copy_from_slice(&offset.to_le_bytes());
        centrals.extend_from_slice(&central);
        centrals.extend_from_slice(name);

        offset += 30 + name.len() as u32 + body.len() as u32;
    }
    let mut eocd = [0u8; 22];
    eocd[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd[8..10].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    eocd[10..12].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    eocd[12..16].copy_from_slice(&(centrals.len() as u32).to_le_bytes());
    eocd[16..20].copy_from_slice(&offset.to_le_bytes());
    let mut out = locals;
    out.extend_from_slice(&centrals);
    out.extend_from_slice(&eocd);
    out
}

fn nes_rom(body: &[u8]) -> Vec<u8> {
    let mut rom = b"NES\x1a".to_vec();
    rom.extend_from_slice(&[0xaa; 12]);
    rom.extend_from_slice(body);
    rom
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn some(hash: String) -> Option<String> {
    Some(hash)
}

// hashBuffer

#[test]
fn strips_the_ines_and_fds_headers() {
    let body = bytes(0x4000, 1);
    assert_eq!(
        hash_buffer(&nes_rom(&body), RA_CONSOLE.nes),
        some(md5(&[&body]))
    );
    let fds = concat(&[b"FDS\x1a", &[1u8; 12], &body]);
    assert_eq!(hash_buffer(&fds, RA_CONSOLE.fds), some(md5(&[&body])));
    assert_eq!(hash_buffer(&fds, RA_CONSOLE.nes), some(md5(&[&body])));
}

#[test]
fn hashes_a_headerless_nes_rom_whole() {
    let body = bytes(0x4000, 1);
    assert_eq!(hash_buffer(&body, RA_CONSOLE.nes), some(md5(&[&body])));
    // A bare 16-byte header has nothing after it: hashed as is.
    let header = concat(&[b"NES\x1a", &[0u8; 12]]);
    assert_eq!(hash_buffer(&header, RA_CONSOLE.nes), some(md5(&[&header])));
}

#[test]
fn strips_a_512_byte_snes_copier_header() {
    let body = bytes(0x8000, 1);
    let headered = concat(&[&[0xffu8; 512], &body]);
    assert_eq!(hash_buffer(&headered, RA_CONSOLE.snes), some(md5(&[&body])));
    assert_eq!(hash_buffer(&body, RA_CONSOLE.snes), some(md5(&[&body])));
    let odd = bytes(1000, 1);
    assert_eq!(hash_buffer(&odd, RA_CONSOLE.snes), some(md5(&[&odd])));
}

#[test]
fn strips_the_lynx_header() {
    let body = bytes(0x2000, 1);
    let mut header = [3u8; 64];
    header[..5].copy_from_slice(b"LYNX\0");
    assert_eq!(
        hash_buffer(&concat(&[&header, &body]), RA_CONSOLE.lynx),
        some(md5(&[&body]))
    );
    assert_eq!(hash_buffer(&body, RA_CONSOLE.lynx), some(md5(&[&body])));
}

#[test]
fn strips_the_atari_7800_header() {
    let body = bytes(0x4000, 1);
    let mut header = [0u8; 128];
    header[0] = 1;
    header[1..10].copy_from_slice(b"ATARI7800");
    assert_eq!(
        hash_buffer(&concat(&[&header, &body]), RA_CONSOLE.atari7800),
        some(md5(&[&body]))
    );
    assert_eq!(
        hash_buffer(&body, RA_CONSOLE.atari7800),
        some(md5(&[&body]))
    );
}

#[test]
fn strips_the_pc_engine_header_only_when_the_size_is_a_multiple_of_128_kib_plus_512_rcheevos() {
    let body = bytes(0x20000, 1);
    let headered = concat(&[&[9u8; 512], &body]);
    assert_eq!(
        hash_buffer(&headered, RA_CONSOLE.pcengine),
        some(md5(&[&body]))
    );
    assert_eq!(hash_buffer(&body, RA_CONSOLE.pcengine), some(md5(&[&body])));
    // A 32 KiB HuCard with a header: 512 bit set, but not 128 KiB-aligned, so it is hashed whole.
    let small = concat(&[&[9u8; 512], &bytes(0x8000, 1)]);
    assert_eq!(
        hash_buffer(&small, RA_CONSOLE.pcengine),
        some(md5(&[&small]))
    );
}

#[test]
fn gives_the_same_n64_hash_for_z64_v64_and_n64_byte_orders() {
    let mut z64 = bytes(0x1000, 1);
    z64[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    let mut v64 = vec![0u8; z64.len()];
    for i in (0..z64.len()).step_by(2) {
        v64[i] = z64[i + 1];
        v64[i + 1] = z64[i];
    }
    let mut n64 = vec![0u8; z64.len()];
    for i in (0..z64.len()).step_by(4) {
        n64[i] = z64[i + 3];
        n64[i + 1] = z64[i + 2];
        n64[i + 2] = z64[i + 1];
        n64[i + 3] = z64[i];
    }
    assert_eq!(v64[0], 0x37);
    assert_eq!(n64[0], 0x40);
    let expected = some(md5(&[&z64]));
    assert_eq!(hash_buffer(&z64, RA_CONSOLE.n64), expected);
    assert_eq!(hash_buffer(&v64, RA_CONSOLE.n64), expected);
    assert_eq!(hash_buffer(&n64, RA_CONSOLE.n64), expected);
    // The input buffer is not swapped in place.
    assert_eq!(v64[0], 0x37);
}

#[test]
fn returns_null_for_an_n64_file_in_no_known_byte_order() {
    assert_eq!(hash_buffer(&[0x12, 0x34, 0x56, 0x78], RA_CONSOLE.n64), None);
}

// Nintendo DS

fn nds_rom(size: usize, icon_offset: u32) -> Vec<u8> {
    let mut rom = bytes(size, 5);
    rom[0x20..0x24].copy_from_slice(&0x4000u32.to_le_bytes()); // arm9 offset
    rom[0x2c..0x30].copy_from_slice(&0x800u32.to_le_bytes()); // arm9 size
    rom[0x30..0x34].copy_from_slice(&0x5000u32.to_le_bytes()); // arm7 offset
    rom[0x3c..0x40].copy_from_slice(&0x400u32.to_le_bytes()); // arm7 size
    rom[0x68..0x6c].copy_from_slice(&icon_offset.to_le_bytes());
    rom
}

#[test]
fn hashes_the_header_the_arm9_and_arm7_code_and_the_icon_block() {
    let rom = nds_rom(0x8000, 0x6000);
    let expected = md5(&[
        &rom[..0x160],
        &rom[0x4000..0x4800],
        &rom[0x5000..0x5400],
        &rom[0x6000..0x6a00],
    ]);
    assert_eq!(hash_buffer(&rom, RA_CONSOLE.nds), some(expected));
}

#[test]
fn pads_a_block_that_runs_past_the_end_of_the_file_with_zeros() {
    let rom = nds_rom(0x6400, 0x6000);
    let mut icon = vec![0u8; 0xa00];
    icon[..0x400].copy_from_slice(&rom[0x6000..]);
    let expected = md5(&[
        &rom[..0x160],
        &rom[0x4000..0x4800],
        &rom[0x5000..0x5400],
        &icon,
    ]);
    assert_eq!(hash_buffer(&rom, RA_CONSOLE.nds), some(expected));
}

#[test]
fn skips_a_supercard_loader_in_front_of_the_rom() {
    let rom = nds_rom(0x8000, 0x6000);
    let mut loader = vec![0u8; 0x200];
    loader[0..4].copy_from_slice(&0x2e00_00eau32.to_be_bytes());
    loader[0xb0..0xb4].copy_from_slice(&0x4446_9600u32.to_be_bytes());
    assert_eq!(
        hash_buffer(&concat(&[&loader, &rom]), RA_CONSOLE.nds),
        hash_buffer(&rom, RA_CONSOLE.nds)
    );
}

#[test]
fn returns_null_for_a_file_shorter_than_the_header() {
    assert_eq!(hash_buffer(&[0u8; 0x100], RA_CONSOLE.nds), None);
}

#[test]
fn hashes_the_whole_file_for_other_consoles() {
    let data = bytes(0x3000, 1);
    for id in [
        RA_CONSOLE.gb,
        RA_CONSOLE.gba,
        RA_CONSOLE.megadrive,
        RA_CONSOLE.atari2600,
    ] {
        assert_eq!(hash_buffer(&data, id), some(md5(&[&data])));
    }
}

// raHashRom

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-rahash-")
        .tempdir()
        .expect("a temp dir")
}

#[tokio::test]
async fn hashes_a_plain_rom_file_with_the_console_rules() {
    let dir = temp_dir();
    let body = bytes(0x4000, 1);
    let nes = dir.path().join("game.nes");
    std::fs::write(&nes, nes_rom(&body)).unwrap();
    assert_eq!(
        ra_hash_rom(&nes, RA_CONSOLE.nes).await.unwrap(),
        some(md5(&[&body]))
    );
    let gb = dir.path().join("game.gb");
    std::fs::write(&gb, &body).unwrap();
    assert_eq!(
        ra_hash_rom(&gb, RA_CONSOLE.gb).await.unwrap(),
        some(md5(&[&body]))
    );
}

#[tokio::test]
async fn hashes_the_rom_inside_a_deflated_zip() {
    let dir = temp_dir();
    let body = bytes(0x4000, 1);
    let zip = dir.path().join("game.zip");
    std::fs::write(
        &zip,
        build_zip(&[ZipEntry {
            name: "Game (USA).nes",
            data: nes_rom(&body),
            method: 8,
        }]),
    )
    .unwrap();
    assert_eq!(
        ra_hash_rom(&zip, RA_CONSOLE.nes).await.unwrap(),
        some(md5(&[&body]))
    );
}

/// Not in the original tests: Node's inflate fails on a cut-off stream, and the part read must not be hashed.
#[tokio::test]
async fn fails_on_a_deflated_entry_that_is_cut_off() {
    let dir = temp_dir();
    let zip = dir.path().join("game.zip");
    let mut data = build_zip(&[ZipEntry {
        name: "game.nes",
        data: nes_rom(&bytes(0x4000, 1)),
        method: 8,
    }]);
    // Half the compressed size in the central directory: the reader gets half of the stream.
    let eocd = data.len() - 22;
    let central = u32::from_le_bytes(data[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
    let size = u32::from_le_bytes(data[central + 20..central + 24].try_into().unwrap());
    data[central + 20..central + 24].copy_from_slice(&(size / 2).to_le_bytes());
    std::fs::write(&zip, data).unwrap();
    let err = ra_hash_rom(&zip, RA_CONSOLE.nes).await.unwrap_err();
    assert_eq!(err.to_string(), "unexpected end of file");
}

#[tokio::test]
async fn hashes_the_rom_inside_a_stored_zip() {
    let dir = temp_dir();
    let body = bytes(0x2000, 3);
    let zip = dir.path().join("game.zip");
    std::fs::write(
        &zip,
        build_zip(&[ZipEntry {
            name: "game.gba",
            data: body.clone(),
            method: 0,
        }]),
    )
    .unwrap();
    assert_eq!(
        ra_hash_rom(&zip, RA_CONSOLE.gba).await.unwrap(),
        some(md5(&[&body]))
    );
}

#[tokio::test]
async fn skips_text_files_and_folders_in_a_zip() {
    let dir = temp_dir();
    let body = bytes(0x2000, 4);
    let zip = dir.path().join("game.zip");
    std::fs::write(
        &zip,
        build_zip(&[
            ZipEntry {
                name: "readme.txt",
                data: b"not the rom".to_vec(),
                method: 8,
            },
            ZipEntry {
                name: "roms/",
                data: Vec::new(),
                method: 0,
            },
            ZipEntry {
                name: "roms/game.gb",
                data: body.clone(),
                method: 8,
            },
        ]),
    )
    .unwrap();
    assert_eq!(
        ra_hash_rom(&zip, RA_CONSOLE.gb).await.unwrap(),
        some(md5(&[&body]))
    );
}

#[tokio::test]
async fn returns_null_for_a_zip_with_no_rom_in_it() {
    let dir = temp_dir();
    let zip = dir.path().join("game.zip");
    std::fs::write(
        &zip,
        build_zip(&[ZipEntry {
            name: "info.nfo",
            data: b"nothing".to_vec(),
            method: 8,
        }]),
    )
    .unwrap();
    assert_eq!(ra_hash_rom(&zip, RA_CONSOLE.gb).await.unwrap(), None);
}

#[tokio::test]
async fn returns_null_for_a_directory_a_7z_an_empty_file_and_a_disc_console() {
    let dir = temp_dir();
    assert_eq!(ra_hash_rom(dir.path(), RA_CONSOLE.gb).await.unwrap(), None);
    let seven_zip = dir.path().join("game.7z");
    std::fs::write(&seven_zip, bytes(100, 1)).unwrap();
    assert_eq!(ra_hash_rom(&seven_zip, RA_CONSOLE.gb).await.unwrap(), None);
    let empty = dir.path().join("empty.gb");
    std::fs::write(&empty, Vec::<u8>::new()).unwrap();
    assert_eq!(ra_hash_rom(&empty, RA_CONSOLE.gb).await.unwrap(), None);
    let bin = dir.path().join("game.bin");
    std::fs::write(&bin, bytes(2048, 1)).unwrap();
    assert_eq!(ra_hash_rom(&bin, RA_CONSOLE.psx).await.unwrap(), None);
    assert_eq!(
        ra_hash_rom(dir.path().join("missing.iso"), RA_CONSOLE.saturn)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn hashes_an_arcade_set_by_its_name() {
    let dir = temp_dir();
    assert_eq!(
        ra_hash_rom(dir.path().join("galaga.zip"), RA_CONSOLE.arcade)
            .await
            .unwrap(),
        some(md5(&[b"galaga"]))
    );
    assert_eq!(
        ra_hash_rom(dir.path().join("mame").join("sf2.7z"), RA_CONSOLE.arcade)
            .await
            .unwrap(),
        some(md5(&[b"sf2"]))
    );
}

#[tokio::test]
async fn prefixes_an_fbneo_console_set_with_its_folder() {
    let dir = temp_dir();
    assert_eq!(
        ra_hash_rom(dir.path().join("nes").join("smb.zip"), RA_CONSOLE.arcade)
            .await
            .unwrap(),
        some(md5(&[b"nes_smb"]))
    );
    assert_eq!(
        ra_hash_rom(
            dir.path().join("MegaDrive").join("sonic.zip"),
            RA_CONSOLE.arcade
        )
        .await
        .unwrap(),
        some(md5(&[b"megadrive_sonic"]))
    );
}

// raConsoleFor

#[test]
fn maps_playout_systems_and_their_aliases() {
    assert_eq!(ra_console_for("nes"), Some(RA_CONSOLE.nes));
    assert_eq!(ra_console_for("famicom"), Some(RA_CONSOLE.nes));
    assert_eq!(ra_console_for("sfc"), Some(RA_CONSOLE.snes));
    assert_eq!(ra_console_for("genesis"), Some(RA_CONSOLE.megadrive));
    assert_eq!(ra_console_for("megadrive"), Some(RA_CONSOLE.megadrive));
    assert_eq!(ra_console_for("tg16"), Some(RA_CONSOLE.pcengine));
    assert_eq!(ra_console_for("tg-cd"), Some(RA_CONSOLE.pcenginecd));
    assert_eq!(ra_console_for("atarilynx"), Some(RA_CONSOLE.lynx));
    assert_eq!(ra_console_for("fbneo"), Some(RA_CONSOLE.arcade));
    assert_eq!(ra_console_for("gc"), Some(RA_CONSOLE.gamecube));
}

#[test]
fn ignores_case_and_returns_null_for_unknown_systems() {
    assert_eq!(ra_console_for("SNES"), Some(RA_CONSOLE.snes));
    assert_eq!(ra_console_for("switch"), None);
    assert_eq!(ra_console_for(""), None);
}

// canHash

#[test]
fn is_false_for_disc_consoles_only() {
    for id in [
        RA_CONSOLE.psx,
        RA_CONSOLE.ps2,
        RA_CONSOLE.saturn,
        RA_CONSOLE.dreamcast,
    ] {
        assert!(!can_hash(id));
    }
    for id in [
        RA_CONSOLE.nes,
        RA_CONSOLE.snes,
        RA_CONSOLE.n64,
        RA_CONSOLE.arcade,
    ] {
        assert!(can_hash(id));
    }
}

// matchTitle

#[test]
fn drops_region_and_revision_tags() {
    assert_eq!(match_title("Super Mario World (USA)"), "super mario world");
    assert_eq!(
        match_title("Super Mario Bros. 3 (USA) (Rev 1) [!]"),
        "super mario bros 3"
    );
}

#[test]
fn moves_a_trailing_the_out_of_the_way() {
    assert_eq!(
        match_title("Legend of Zelda, The - A Link to the Past (USA)"),
        "legend of zelda a link to the past"
    );
    assert_eq!(
        match_title("The Legend of Zelda: A Link to the Past"),
        "legend of zelda a link to the past"
    );
}

#[test]
fn drops_leading_articles() {
    assert_eq!(match_title("A Boy and His Blob"), "boy and his blob");
    assert_eq!(match_title("An American Tail"), "american tail");
    // Only whole words: "Theme Park" keeps its first word.
    assert_eq!(match_title("Theme Park"), "theme park");
}

#[test]
fn removes_punctuation_and_spells_out_ampersand() {
    assert_eq!(match_title("Sonic & Knuckles"), "sonic and knuckles");
    assert_eq!(match_title("Kirby's Dream Land 2"), "kirby s dream land 2");
    assert_eq!(match_title("Mega Man X3!!"), "mega man x3");
}

#[test]
fn strips_accents_and_hack_tags() {
    assert_eq!(match_title("Pokémon Stadium (Europe)"), "pokemon stadium");
    assert_eq!(
        match_title("~Hack~ Super Metroid Redesign"),
        "super metroid redesign"
    );
}
