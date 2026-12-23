use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::future::{BoxFuture, FutureExt};
use tokio_util::sync::CancellationToken;

use super::disc_id::{
    create_game_id_reader, dreamcast_ip_bin_id, game_cube_header_id, ids_from_name, image_ids,
    image_ids_checked, n3ds_header_id, normalize_game_id, serial_from_system_cnf, ChdReader,
    ChdSlice, GameIdKind, ImageIdsChecked,
};
use super::disc_test_helpers::{game_cube_header, raw_cd_image, synthetic_iso, synthetic_sfo};
use crate::convert::xbox_helper::{chd_read, ChdReadResult, HelperOnLine, HelperRun};

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-discid-")
        .tempdir()
        .unwrap()
}

async fn put(path: PathBuf, data: impl AsRef<[u8]>) -> PathBuf {
    tokio::fs::create_dir_all(path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&path, data.as_ref()).await.unwrap();
    path
}

const PS2_CNF: &str = "BOOT2 = cdrom0:\\SLUS_209.99;1\r\nVER = 1.00\r\nVMODE = NTSC\r\n";
const PSX_CNF: &str = "BOOT = cdrom:\\SCUS_999.98;1\r\nTCB = 4\r\nEVENT = 10\r\n";

fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

fn write_at(buf: &mut [u8], at: usize, bytes: &[u8]) {
    buf[at..at + bytes.len()].copy_from_slice(bytes);
}

fn chd_reader(
    f: impl Fn(PathBuf, u64, u64) -> BoxFuture<'static, anyhow::Result<Option<ChdSlice>>>
        + Send
        + Sync
        + 'static,
) -> ChdReader {
    Arc::new(f)
}

fn helper_run(
    f: impl Fn(
            PathBuf,
            Vec<String>,
            HelperOnLine,
            CancellationToken,
        ) -> BoxFuture<'static, anyhow::Result<i32>>
        + Send
        + Sync
        + 'static,
) -> HelperRun {
    Arc::new(f)
}

/// A ChdReader over an in-memory image (what the helper's `read` returns), and its number of calls.
fn fake_chd(image: Vec<u8>, classification: &str) -> (ChdReader, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let image = Arc::new(image);
    let classification = classification.to_string();
    let reader: ChdReader = {
        let calls = calls.clone();
        chd_reader(move |_path: PathBuf, offset: u64, length: u64| {
            calls.fetch_add(1, Ordering::SeqCst);
            let start = (offset as usize).min(image.len());
            let end = (offset.saturating_add(length) as usize).min(image.len());
            let slice = ChdSlice {
                classification: classification.clone(),
                image_bytes: image.len() as u64,
                data: image[start..end].to_vec(),
            };
            async move { Ok(Some(slice)) }.boxed()
        })
    };
    (reader, calls)
}

fn deflate_raw(data: &[u8]) -> Vec<u8> {
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

// --- ids in names -----------------------------------------------------------

#[test]
fn normalizes_ids_for_matching() {
    assert_eq!(normalize_game_id("slus_207.77"), "SLUS20777");
    assert_eq!(normalize_game_id("SLUS-20777 HD"), "SLUS20777HD");
}

#[test]
fn finds_playstation_family_serials_however_they_are_written() {
    let serial = GameIdKind::Serial;
    assert_eq!(
        ids_from_name("God of War (USA) [SLUS-20777].iso", serial),
        strings(&["SLUS-20777"])
    );
    assert_eq!(
        ids_from_name("SLUS_207.77", serial),
        strings(&["SLUS-20777"])
    );
    assert_eq!(
        ids_from_name("ULUS10336.iso", serial),
        strings(&["ULUS-10336"])
    );
    assert_eq!(
        ids_from_name("NPUH-10001 Game", serial),
        strings(&["NPUH-10001"])
    );
    assert_eq!(
        ids_from_name("SCES_504.90", serial),
        strings(&["SCES-50490"])
    );
    // Too few or too many digits, or letters before: not a serial.
    assert_eq!(ids_from_name("SLUS-2077", serial), strings(&[]));
    assert_eq!(ids_from_name("SLUS-207770", serial), strings(&[]));
    assert_eq!(ids_from_name("XSLUS-20777", serial), strings(&[]));
    assert_eq!(ids_from_name("Game (USA).iso", serial), strings(&[]));
}

#[test]
fn finds_gamecube_wii_gameids_in_brackets_or_as_the_whole_name() {
    let gamecube = GameIdKind::Gamecube;
    assert_eq!(
        ids_from_name("Zelda [GALE01].rvz", gamecube),
        strings(&["GALE01"])
    );
    assert_eq!(
        ids_from_name("Mario Galaxy (RMGE01).iso", gamecube),
        strings(&["RMGE01"])
    );
    assert_eq!(ids_from_name("GALE01.iso", gamecube), strings(&["GALE01"]));
    assert_eq!(ids_from_name("Game (Europe).iso", gamecube), strings(&[]));
    assert_eq!(
        ids_from_name("Game (EUROPE).iso", gamecube),
        strings(&["EUROPE"])
    );
    assert_eq!(ids_from_name("Game.iso", gamecube), strings(&[]));
}

#[test]
fn finds_3ds_and_switch_title_ids_and_dreamcast_product_numbers() {
    assert_eq!(
        ids_from_name("Game [00040000000ee000].3ds", GameIdKind::N3ds),
        strings(&["00040000000EE000"])
    );
    assert_eq!(
        ids_from_name("Game [0100000000010000][v0].nsp", GameIdKind::Switch),
        strings(&["0100000000010000"])
    );
    assert_eq!(
        ids_from_name("Game [00040000000EE000].nsp", GameIdKind::Switch),
        strings(&[])
    );
    assert_eq!(
        ids_from_name("Shenmue (MK-51059).gdi", GameIdKind::Dreamcast),
        strings(&["MK-51059"])
    );
    assert_eq!(
        ids_from_name("Game T-8101N.cdi", GameIdKind::Dreamcast),
        strings(&["T-8101N"])
    );
}

#[test]
fn reads_the_serial_a_system_cnf_boots() {
    assert_eq!(
        serial_from_system_cnf(PS2_CNF).as_deref(),
        Some("SLUS-20999")
    );
    assert_eq!(
        serial_from_system_cnf(PSX_CNF).as_deref(),
        Some("SCUS-99998")
    );
    assert_eq!(
        serial_from_system_cnf("BOOT2=cdrom0:\\DATA\\SLES_123.45;1").as_deref(),
        Some("SLES-12345")
    );
    assert_eq!(serial_from_system_cnf("BOOT = cdrom:PSX.EXE;1"), None);
    assert_eq!(serial_from_system_cnf("nothing"), None);
}

fn ncsd_header() -> Vec<u8> {
    let mut ncsd = vec![0u8; 0x200];
    write_at(&mut ncsd, 0x100, b"NCSD");
    write_at(&mut ncsd, 0x108, &0x0004_0000_000e_e000u64.to_le_bytes());
    ncsd
}

#[test]
fn reads_disc_and_cartridge_headers() {
    assert_eq!(
        game_cube_header_id(&game_cube_header("GALE01", None)).as_deref(),
        Some("GALE01")
    );
    assert_eq!(
        game_cube_header_id(&game_cube_header("RMGE01", Some(true))).as_deref(),
        Some("RMGE01")
    );
    assert_eq!(game_cube_header_id(&[0u8; 0x40]), None);
    let mut ip = vec![0x20u8; 0x100];
    write_at(&mut ip, 0, b"SEGA SEGAKATANA");
    write_at(&mut ip, 0x40, b"MK-51059  ");
    assert_eq!(dreamcast_ip_bin_id(&ip).as_deref(), Some("MK-51059"));
    assert_eq!(
        n3ds_header_id(&ncsd_header()).as_deref(),
        Some("00040000000EE000")
    );
}

// --- ids in images ----------------------------------------------------------

#[tokio::test]
async fn reads_a_ps2_iso_and_a_playstation_raw_bin_through_its_cue_by_their_system_cnf() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let serial = GameIdKind::Serial;
    let ps2 = put(
        dir.join("ps2.iso"),
        synthetic_iso(&[("SYSTEM.CNF", PS2_CNF)], None),
    )
    .await;
    assert_eq!(
        image_ids(&ps2, serial, None).await,
        strings(&["SLUS-20999"])
    );
    let iso = synthetic_iso(&[("SYSTEM.CNF", PSX_CNF)], None);
    put(
        dir.join("Game (Track 1).bin"),
        raw_cd_image(&iso, Some(2), None),
    )
    .await;
    let cue = put(
        dir.join("Game.cue"),
        "FILE \"Game (Track 1).bin\" BINARY\r\n  TRACK 01 MODE2/2352\r\n    INDEX 01 00:00:00\r\n",
    )
    .await;
    assert_eq!(
        image_ids(&cue, serial, None).await,
        strings(&["SCUS-99998"])
    );
    // A Mode 1 raw image, and a raw image named .iso.
    let mode1 = put(dir.join("mode1.iso"), raw_cd_image(&iso, Some(1), None)).await;
    assert_eq!(
        image_ids(&mode1, serial, None).await,
        strings(&["SCUS-99998"])
    );
    // An .m3u's first disc.
    let m3u = put(dir.join("Game.m3u"), "Game.cue\n").await;
    assert_eq!(
        image_ids(&m3u, serial, None).await,
        strings(&["SCUS-99998"])
    );
}

#[tokio::test]
async fn reads_a_psp_iso_by_umd_data_bin_else_its_param_sfo() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let umd = put(
        dir.join("a.iso"),
        synthetic_iso(
            &[
                ("UMD_DATA.BIN", "ULUS-10336|0000000000000001|0001|G"),
                ("PSP_GAME/PARAM.SFO", "x"),
            ],
            None,
        ),
    )
    .await;
    assert_eq!(
        image_ids(&umd, GameIdKind::Serial, None).await,
        strings(&["ULUS-10336"])
    );
    let sfo = put(
        dir.join("b.iso"),
        synthetic_iso(
            &[(
                "PSP_GAME/PARAM.SFO",
                synthetic_sfo(&[("DISC_ID", "ULES00151"), ("TITLE", "Game")]),
            )],
            None,
        ),
    )
    .await;
    assert_eq!(
        image_ids(&sfo, GameIdKind::Serial, None).await,
        strings(&["ULES-00151"])
    );
}

/// A v1 CSO of `iso` (2048-byte blocks). `plain(i)`: block i is stored as it is (the high bit), else deflated.
fn build_cso_with(iso: &[u8], plain: impl Fn(usize) -> bool) -> Vec<u8> {
    let block_size = 2048usize;
    let blocks = iso.len() / block_size;
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut index: Vec<u32> = Vec::new();
    let mut at = (0x18 + (blocks + 1) * 4) as u32;
    for i in 0..blocks {
        let raw = &iso[i * block_size..(i + 1) * block_size];
        let data = if plain(i) {
            raw.to_vec()
        } else {
            deflate_raw(raw)
        };
        index.push(if plain(i) { at | 0x8000_0000 } else { at });
        at += data.len() as u32;
        parts.push(data);
    }
    index.push(at);
    let mut head = vec![0u8; 0x18 + index.len() * 4];
    write_at(&mut head, 0, b"CISO");
    write_at(&mut head, 4, &0x18u32.to_le_bytes());
    write_at(&mut head, 8, &(iso.len() as u64).to_le_bytes());
    write_at(&mut head, 16, &(block_size as u32).to_le_bytes());
    head[20] = 1;
    for (i, v) in index.iter().enumerate() {
        write_at(&mut head, 0x18 + i * 4, &v.to_le_bytes());
    }
    head.extend(parts.concat());
    head
}

/// A v1 CSO of `iso` (2048-byte blocks, all deflated).
fn build_cso(iso: &[u8]) -> Vec<u8> {
    build_cso_with(iso, |_| false)
}

#[tokio::test]
async fn reads_a_cso_zlib_blocks_and_an_eboot_pbp() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = synthetic_iso(&[("UMD_DATA.BIN", "ULJM-05500|x")], Some(40));
    // Every other block stored plain (the high bit), the rest deflated.
    let cso = put(dir.join("game.cso"), build_cso_with(&iso, |i| i % 2 == 1)).await;
    assert_eq!(
        image_ids(&cso, GameIdKind::Serial, None).await,
        strings(&["ULJM-05500"])
    );

    let sfo = synthetic_sfo(&[("DISC_ID", "SLUS00594"), ("TITLE", "Game")]);
    let mut pbp_file = vec![0u8; 0x28];
    write_at(&mut pbp_file, 0, b"\0PBP");
    write_at(&mut pbp_file, 8, &0x28u32.to_le_bytes());
    write_at(
        &mut pbp_file,
        12,
        &((0x28 + sfo.len()) as u32).to_le_bytes(),
    );
    pbp_file.extend_from_slice(&sfo);
    pbp_file.extend_from_slice(&[0u8; 64]);
    let pbp = put(dir.join("EBOOT.PBP"), pbp_file).await;
    assert_eq!(
        image_ids(&pbp, GameIdKind::Serial, None).await,
        strings(&["SLUS-00594"])
    );
}

#[tokio::test]
async fn reads_gamecube_wii_images_plain_rvz_wia_wbfs_and_ciso() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let gamecube = GameIdKind::Gamecube;
    let plain = put(dir.join("a.iso"), game_cube_header("GALE01", None)).await;
    assert_eq!(
        image_ids(&plain, gamecube, None).await,
        strings(&["GALE01"])
    );
    let mut rvz = vec![0u8; 0x200];
    write_at(&mut rvz, 0, b"RVZ\x01");
    write_at(
        &mut rvz,
        0x58,
        &game_cube_header("RMGE01", Some(true))[..0x80],
    );
    let rvz = put(dir.join("b.rvz"), rvz).await;
    assert_eq!(image_ids(&rvz, gamecube, None).await, strings(&["RMGE01"]));
    let mut wbfs = vec![0u8; 0x400];
    write_at(&mut wbfs, 0, b"WBFS");
    wbfs[8] = 9;
    write_at(
        &mut wbfs,
        0x200,
        &game_cube_header("RSBE01", Some(true))[..0x100],
    );
    let wbfs = put(dir.join("c.wbfs"), wbfs).await;
    assert_eq!(image_ids(&wbfs, gamecube, None).await, strings(&["RSBE01"]));
    let mut ciso = vec![0u8; 0x8000 + 0x100];
    write_at(&mut ciso, 0, b"CISO");
    write_at(&mut ciso, 4, &0x20_0000u32.to_le_bytes());
    ciso[8] = 1;
    write_at(
        &mut ciso,
        0x8000,
        &game_cube_header("GZ2E01", None)[..0x100],
    );
    let ciso = put(dir.join("d.ciso"), ciso).await;
    assert_eq!(image_ids(&ciso, gamecube, None).await, strings(&["GZ2E01"]));
    let empty = put(dir.join("e.iso"), vec![0u8; 0x100]).await;
    assert_eq!(image_ids(&empty, gamecube, None).await, strings(&[]));
}

#[tokio::test]
async fn reads_a_3ds_cartridge_and_a_dreamcast_gdis_ip_bin() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let cartridge = put(dir.join("g.3ds"), ncsd_header()).await;
    assert_eq!(
        image_ids(&cartridge, GameIdKind::N3ds, None).await,
        strings(&["00040000000EE000"])
    );
    let mut track3 = vec![0u8; 2352 * 2];
    track3[1..11].fill(255);
    track3[15] = 1;
    write_at(&mut track3, 16, b"SEGA SEGAKATANA");
    write_at(&mut track3, 16 + 0x40, b"T-8101N   ");
    put(dir.join("track01.bin"), vec![0u8; 2352]).await;
    put(dir.join("track03.bin"), track3).await;
    let gdi = put(
        dir.join("game.gdi"),
        "3\n1 0 4 2352 track01.bin 0\n2 600 0 2352 track02.raw 0\n3 45000 4 2352 track03.bin 0\n",
    )
    .await;
    assert_eq!(
        image_ids(&gdi, GameIdKind::Dreamcast, None).await,
        strings(&["T-8101N"])
    );
}

#[tokio::test]
async fn reads_a_chd_through_the_reader_a_dvd_2048_byte_sectors_and_a_cd_2448_byte_frames() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let serial = GameIdKind::Serial;
    let chd = put(dir.join("game.chd"), "not read directly").await;
    let (dvd, dvd_calls) = fake_chd(synthetic_iso(&[("SYSTEM.CNF", PS2_CNF)], Some(300)), "dvd");
    assert_eq!(
        image_ids(&chd, serial, Some(dvd)).await,
        strings(&["SLUS-20999"])
    );
    // One 256 KB slice covers the descriptor, the root and SYSTEM.CNF.
    assert_eq!(dvd_calls.load(Ordering::SeqCst), 1);
    let (cd, _) = fake_chd(
        raw_cd_image(
            &synthetic_iso(&[("SYSTEM.CNF", PSX_CNF)], None),
            Some(2),
            Some(2448),
        ),
        "cd",
    );
    assert_eq!(
        image_ids(&chd, serial, Some(cd)).await,
        strings(&["SCUS-99998"])
    );
    let (gc, _) = fake_chd(game_cube_header("GALE01", None), "dvd");
    assert_eq!(
        image_ids(&chd, GameIdKind::Gamecube, Some(gc)).await,
        strings(&["GALE01"])
    );
    // No reader (no helper): nothing from the image.
    assert_eq!(image_ids(&chd, serial, None).await, strings(&[]));
    let broken: ChdReader = chd_reader(|_, _, _| async { Ok(None) }.boxed());
    assert_eq!(image_ids(&chd, serial, Some(broken)).await, strings(&[]));
}

#[tokio::test]
async fn a_game_id_reader_adds_the_names_and_reads_an_unchanged_file_once() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let serial = GameIdKind::Serial;
    let chd = put(
        dir.join("SLUS-20777").join("God of War [SLUS-20778].chd"),
        "x",
    )
    .await;
    let (dvd, calls) = fake_chd(synthetic_iso(&[("SYSTEM.CNF", PS2_CNF)], Some(300)), "dvd");
    let reader = create_game_id_reader(Some(dvd), None);
    let all = strings(&["SLUS-20999", "SLUS-20778", "SLUS-20777"]);
    assert_eq!(reader.ids(&chd, serial).await, all);
    assert_eq!(reader.ids(&chd, serial).await, all);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Changed (another size): read again.
    tokio::fs::write(&chd, "xy").await.unwrap();
    reader.ids(&chd, serial).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // A folder game: its name only; a missing path: nothing.
    assert_eq!(
        reader.ids(dir.join("SLUS-20777"), serial).await,
        strings(&["SLUS-20777"])
    );
    assert_eq!(reader.ids(dir.join("gone.iso"), serial).await, strings(&[]));
}

// --- ids in images: sheets, CSO names, CHD reads ------------------------------

#[tokio::test]
async fn an_m3u_gives_every_discs_ids_a_cue_keeps_its_first_tracks() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let cnf = |serial: &str| format!("BOOT2 = cdrom0:\\{serial};1\r\n");
    put(
        dir.join("Disc 1.iso"),
        synthetic_iso(&[("SYSTEM.CNF", cnf("SLUS_201.01"))], None),
    )
    .await;
    put(
        dir.join("Disc 2.iso"),
        synthetic_iso(&[("SYSTEM.CNF", cnf("SLUS_201.02"))], None),
    )
    .await;
    let m3u = put(dir.join("Game.m3u"), "Disc 1.iso\nDisc 2.iso\nDisc 1.iso\n").await;
    assert_eq!(
        image_ids(&m3u, GameIdKind::Serial, None).await,
        strings(&["SLUS-20101", "SLUS-20102"])
    );
    let cue = put(
        dir.join("Two.cue"),
        "FILE \"Disc 1.iso\" BINARY\r\n  TRACK 01 MODE1/2048\r\nFILE \"Disc 2.iso\" BINARY\r\n  TRACK 02 MODE1/2048\r\n",
    )
    .await;
    assert_eq!(
        image_ids(&cue, GameIdKind::Serial, None).await,
        strings(&["SLUS-20101"])
    );
}

#[tokio::test]
async fn reads_a_psp_cso_named_ciso() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let iso = synthetic_iso(&[("UMD_DATA.BIN", "ULUS-10041|x")], Some(40));
    let cso = put(dir.join("game.ciso"), build_cso(&iso)).await;
    assert_eq!(
        image_ids(&cso, GameIdKind::Serial, None).await,
        strings(&["ULUS-10041"])
    );
    // A plain ISO named .ciso still reads as one.
    let plain = put(dir.join("plain.ciso"), &iso).await;
    assert_eq!(
        image_ids(&plain, GameIdKind::Serial, None).await,
        strings(&["ULUS-10041"])
    );
}

#[tokio::test]
async fn tries_both_sector_layouts_on_a_chd_classified_neither_cd_nor_dvd_and_the_gamecube_header_on_any_but_a_cd(
) {
    let tmp = temp_dir();
    let dir = tmp.path();
    let chd = put(dir.join("game.chd"), "not read directly").await;
    let iso = synthetic_iso(&[("SYSTEM.CNF", PS2_CNF)], Some(300));
    assert_eq!(
        image_ids(&chd, GameIdKind::Serial, Some(fake_chd(iso, "unknown").0)).await,
        strings(&["SLUS-20999"])
    );
    let raw = raw_cd_image(
        &synthetic_iso(&[("SYSTEM.CNF", PSX_CNF)], None),
        Some(2),
        Some(2448),
    );
    assert_eq!(
        image_ids(&chd, GameIdKind::Serial, Some(fake_chd(raw, "hdd").0)).await,
        strings(&["SCUS-99998"])
    );
    let header = || game_cube_header("GALE01", None);
    let gamecube = GameIdKind::Gamecube;
    assert_eq!(
        image_ids(&chd, gamecube, Some(fake_chd(header(), "unknown").0)).await,
        strings(&["GALE01"])
    );
    assert_eq!(
        image_ids(&chd, gamecube, Some(fake_chd(header(), "hdd").0)).await,
        strings(&["GALE01"])
    );
    assert_eq!(
        image_ids(&chd, gamecube, Some(fake_chd(header(), "cd").0)).await,
        strings(&[])
    );
    // Not a disc header: nothing.
    assert_eq!(
        image_ids(&chd, gamecube, Some(fake_chd(vec![0u8; 0x100], "hdd").0)).await,
        strings(&[])
    );
}

#[tokio::test]
async fn does_not_keep_a_result_whose_chd_read_went_unanswered_past_a_minute() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let serial = GameIdKind::Serial;
    let chd = put(dir.join("Game [SLUS-20778].chd"), "x").await;
    let (good, _) = fake_chd(synthetic_iso(&[("SYSTEM.CNF", PS2_CNF)], Some(300)), "dvd");
    let answer = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let flaky: ChdReader = {
        let (answer, calls, good) = (answer.clone(), calls.clone(), good.clone());
        chd_reader(move |path: PathBuf, offset: u64, length: u64| {
            calls.fetch_add(1, Ordering::SeqCst);
            if answer.load(Ordering::SeqCst) {
                good(path, offset, length)
            } else {
                async { Ok(None) }.boxed()
            }
        })
    };
    let t = Arc::new(AtomicI64::new(1_000_000));
    let now: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let t = t.clone();
        Arc::new(move || t.load(Ordering::SeqCst))
    };
    let reader = create_game_id_reader(Some(flaky.clone()), Some(now));
    assert!(
        !image_ids_checked(&chd, serial, Some(flaky.clone()), None)
            .await
            .complete
    );
    calls.store(0, Ordering::SeqCst);
    assert_eq!(reader.ids(&chd, serial).await, strings(&["SLUS-20778"]));
    answer.store(true, Ordering::SeqCst);
    // Within the minute: kept.
    t.fetch_add(30_000, Ordering::SeqCst);
    assert_eq!(reader.ids(&chd, serial).await, strings(&["SLUS-20778"]));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // After it: read again, and the full result is kept for good.
    t.fetch_add(31_000, Ordering::SeqCst);
    assert_eq!(
        reader.ids(&chd, serial).await,
        strings(&["SLUS-20999", "SLUS-20778"])
    );
    let after = calls.load(Ordering::SeqCst);
    t.fetch_add(10 * 60_000, Ordering::SeqCst);
    assert_eq!(
        reader.ids(&chd, serial).await,
        strings(&["SLUS-20999", "SLUS-20778"])
    );
    assert_eq!(calls.load(Ordering::SeqCst), after);
    // A throwing reader counts as unanswered too.
    let throwing: ChdReader =
        chd_reader(|_, _, _| async { Err(anyhow::anyhow!("helper missing")) }.boxed());
    assert_eq!(
        image_ids_checked(&chd, serial, Some(throwing), None).await,
        ImageIdsChecked {
            ids: strings(&[]),
            complete: false
        }
    );
    assert_eq!(
        image_ids_checked(&chd, serial, Some(good), None).await,
        ImageIdsChecked {
            ids: strings(&["SLUS-20999"]),
            complete: true
        }
    );
}

#[tokio::test]
async fn stops_reading_at_its_deadline_keeping_the_ids_in_the_name_marked_incomplete() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let serial = GameIdKind::Serial;
    let chd = put(dir.join("Game [SLUS-20778].chd"), "x").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let stuck: ChdReader = {
        let calls = calls.clone();
        chd_reader(move |_, _, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            futures::future::pending().boxed()
        })
    };
    let deadline = CancellationToken::new();
    {
        let deadline = deadline.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            deadline.cancel();
        });
    }
    let reader = create_game_id_reader(Some(stuck.clone()), None);
    assert_eq!(
        reader
            .ids_checked(&chd, serial, Some(deadline.clone()))
            .await,
        ImageIdsChecked {
            ids: strings(&["SLUS-20778"]),
            complete: false
        }
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Already past it: no read is made at all.
    assert_eq!(
        image_ids_checked(&chd, serial, Some(stuck), Some(deadline)).await,
        ImageIdsChecked {
            ids: strings(&[]),
            complete: false
        }
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// --- chd_read ---------------------------------------------------------------

#[tokio::test]
async fn kills_a_helper_that_does_not_finish_in_time_and_answers_null() {
    let killed = Arc::new(AtomicBool::new(false));
    let stuck: HelperRun = {
        let killed = killed.clone();
        helper_run(
            move |_exe: PathBuf,
                  _args: Vec<String>,
                  _on_line: HelperOnLine,
                  signal: CancellationToken| {
                let killed = killed.clone();
                async move {
                    signal.cancelled().await;
                    killed.store(true, Ordering::SeqCst);
                    Ok(1)
                }
                .boxed()
            },
        )
    };
    assert_eq!(
        chd_read("helper.exe", "game.chd", 0, 16, Some(stuck), Some(50)).await,
        None
    );
    assert!(killed.load(Ordering::SeqCst));
    let ok: HelperRun = helper_run(
        |_exe: PathBuf, _args: Vec<String>, on_line: HelperOnLine, _signal: CancellationToken| {
            async move {
                on_line(
                    &serde_json::json!({
                        "type": "done",
                        "classification": "dvd",
                        "imageBytes": 4,
                        // 'abcd' in base64.
                        "data": "YWJjZA=="
                    })
                    .to_string(),
                );
                Ok(0)
            }
            .boxed()
        },
    );
    assert_eq!(
        chd_read("helper.exe", "game.chd", 0, 16, Some(ok), Some(50)).await,
        Some(ChdReadResult {
            classification: "dvd".to_string(),
            image_bytes: 4,
            data: b"abcd".to_vec()
        })
    );
}

// The real helper (resources\xbox) on synthetic CHDs (fixtures/: a PS2 DVD and a PlayStation CD made from synthetic
// ISO 9660 images holding only a SYSTEM.CNF, encoded with CHDSharp).
fn real_helper() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("xbox")
        .join("PlayOutXbox.exe")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("emulation")
        .join("fixtures")
}

#[tokio::test]
async fn reads_the_serial_of_a_ps2_dvd_chd_and_a_playstation_cd_chd() {
    // `describe.runIf(process.platform === 'win32' && existsSync(REAL_HELPER))`.
    if !cfg!(windows) || !real_helper().exists() {
        return;
    }
    let read: ChdReader = chd_reader(|path: PathBuf, offset: u64, length: u64| {
        async move {
            Ok(chd_read(real_helper(), path, offset, length, None, None)
                .await
                .map(ChdSlice::from))
        }
        .boxed()
    });
    assert_eq!(
        image_ids(
            fixtures().join("synthetic-ps2-dvd.chd"),
            GameIdKind::Serial,
            Some(read.clone())
        )
        .await,
        strings(&["SLUS-20999"])
    );
    assert_eq!(
        image_ids(
            fixtures().join("synthetic-psx-cd.chd"),
            GameIdKind::Serial,
            Some(read)
        )
        .await,
        strings(&["SCUS-99998"])
    );
    let slice = chd_read(
        real_helper(),
        fixtures().join("synthetic-psx-cd.chd"),
        0,
        16,
        None,
        None,
    )
    .await
    .expect("a slice of the CD CHD");
    assert_eq!(slice.classification, "cd");
    assert_eq!(hex::encode(&slice.data[..12]), "00ffffffffffffffffffff00");
    // Past the end: nothing; not a CHD: None.
    assert_eq!(
        chd_read(
            real_helper(),
            fixtures().join("synthetic-ps2-dvd.chd"),
            10u64.pow(9),
            16,
            None,
            None
        )
        .await
        .map(|slice| slice.data.len()),
        Some(0)
    );
    assert_eq!(
        chd_read(
            real_helper(),
            Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
            0,
            16,
            None,
            None
        )
        .await,
        None
    );
}
