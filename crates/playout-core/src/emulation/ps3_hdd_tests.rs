// Port of src/main/emulation/ps3-hdd.test.ts.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt;
use tempfile::TempDir;

use super::launch_command::{ReadShortcut, ShortcutLink};
use super::ps3_hdd::{
    active_ps3_hdd_dir, edat_content_id, ensure_ps3_hdd, is_ps3_hdd_transfer_path, iso_title_id,
    mark_ps3_hdd_in_use, move_ps3_hdd_to_updates, move_ps3_hdd_to_updates_with, ps3_dev0_dir,
    ps3_hdd_dir, ps3_hdd_files, ps3_title_ids, sfo_title_id, Ps3HddMove, Ps3HddMoveFs,
    Ps3HddMoveOutcome, PS3_HDD_IN_USE_MARKER,
};
use crate::emulator_setup::junction::{symlink_junction, test_hooks};
use crate::logger::Logger;

/// The TS `beforeEach`: a temp folder, removed when the test ends.
fn temp() -> TempDir {
    tempfile::Builder::new()
        .prefix("playout-ps3-hdd-")
        .tempdir()
        .expect("temp dir")
}

fn mkdirs(path: impl AsRef<Path>) {
    std::fs::create_dir_all(path).expect("mkdir");
}

fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
    std::fs::write(path, data).expect("write");
}

fn read_text(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).expect("read")
}

/// `fs.readdir(path)`, sorted.
fn readdir(path: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(path)
        .expect("readdir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// `fs.symlink(target, link, 'junction')`.
async fn junction(target: &Path, link: &Path) {
    symlink_junction(target, link).await.expect("junction");
}

fn moved() -> Ps3HddMove {
    Ps3HddMove {
        outcome: Ps3HddMoveOutcome::Moved,
        message: None,
    }
}

fn none() -> Ps3HddMove {
    Ps3HddMove {
        outcome: Ps3HddMoveOutcome::None,
        message: None,
    }
}

fn latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| c as u32 as u8).collect()
}

/// A PARAM.SFO with these string entries (format 0x0204, utf8 with a trailing null).
pub(super) fn sfo(entries: &[(&str, &str)]) -> Vec<u8> {
    let key_table: Vec<u8> = entries
        .iter()
        .flat_map(|(k, _)| latin1(&format!("{k}\0")))
        .collect();
    let values: Vec<Vec<u8>> = entries
        .iter()
        .map(|(_, v)| format!("{v}\0").into_bytes())
        .collect();
    let index_size = 16 * entries.len();
    let key_start = 20 + index_size;
    let data_start = key_start + key_table.len();
    let mut header = vec![0u8; 20];
    header[0..4].copy_from_slice(&0x0050_5346u32.to_be_bytes());
    header[4..8].copy_from_slice(&0x0101u32.to_le_bytes());
    header[8..12].copy_from_slice(&(key_start as u32).to_le_bytes());
    header[12..16].copy_from_slice(&(data_start as u32).to_le_bytes());
    header[16..20].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    let mut index = vec![0u8; index_size];
    let mut key_offset = 0usize;
    let mut data_offset = 0usize;
    for (i, (k, _)) in entries.iter().enumerate() {
        let at = i * 16;
        let length = values[i].len() as u32;
        index[at..at + 2].copy_from_slice(&(key_offset as u16).to_le_bytes());
        index[at + 2..at + 4].copy_from_slice(&0x0204u16.to_le_bytes());
        index[at + 4..at + 8].copy_from_slice(&length.to_le_bytes());
        index[at + 8..at + 12].copy_from_slice(&length.to_le_bytes());
        index[at + 12..at + 16].copy_from_slice(&(data_offset as u32).to_le_bytes());
        key_offset += k.len() + 1;
        data_offset += values[i].len();
    }
    let mut out = header;
    out.extend(index);
    out.extend(key_table);
    for value in values {
        out.extend(value);
    }
    out
}

const S: usize = 2048;

/// One ISO 9660 directory record; answers where the next one goes.
fn record(img: &mut [u8], at: usize, name: &str, lba: u32, size: u32, dir_flag: bool) -> usize {
    let name_buf = latin1(name);
    let len = 33 + name_buf.len() + usize::from(name_buf.len() % 2 == 0);
    img[at] = len as u8;
    img[at + 2..at + 6].copy_from_slice(&lba.to_le_bytes());
    img[at + 10..at + 14].copy_from_slice(&size.to_le_bytes());
    img[at + 25] = if dir_flag { 2 } else { 0 };
    img[at + 32] = name_buf.len() as u8;
    img[at + 33..at + 33 + name_buf.len()].copy_from_slice(&name_buf);
    at + len
}

/// An ISO 9660 image holding PS3_GAME/PARAM.SFO (and the PS3 disc header when `header` is given).
pub(super) fn iso(param: Option<&[u8]>, header: Option<&str>) -> Vec<u8> {
    let mut img = vec![0u8; S * 24];
    if let Some(header) = header {
        img[S..S + 12].copy_from_slice(b"PlayStation3");
        let bytes = latin1(header);
        img[S + 16..S + 16 + bytes.len()].copy_from_slice(&bytes);
    }
    let sector = S as u32;
    let pvd = 16 * S;
    img[pvd] = 1;
    img[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
    record(&mut img, pvd + 156, "\0", 20, sector, true);
    let mut at = record(&mut img, 20 * S, "\0", 20, sector, true);
    at = record(&mut img, at, "\x01", 20, sector, true);
    record(&mut img, at, "PS3_GAME", 21, sector, true);
    at = record(&mut img, 21 * S, "\0", 21, sector, true);
    at = record(&mut img, at, "\x01", 20, sector, true);
    if let Some(param) = param {
        record(&mut img, at, "PARAM.SFO;1", 22, param.len() as u32, false);
        img[22 * S..22 * S + param.len()].copy_from_slice(param);
    }
    img
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

// --- sfoTitleId ---

#[test]
fn reads_title_id_among_the_other_keys() {
    assert_eq!(
        sfo_title_id(&sfo(&[
            ("CATEGORY", "DG"),
            ("TITLE", "A Game"),
            ("TITLE_ID", "BLUS30443")
        ])),
        Some("BLUS30443".to_string())
    );
    assert_eq!(sfo_title_id(&sfo(&[("TITLE", "No id")])), None);
    assert_eq!(sfo_title_id(&sfo(&[("TITLE_ID", "not one")])), None);
    assert_eq!(sfo_title_id(b"not an sfo at all, just text"), None);
    assert_eq!(sfo_title_id(&sfo(&[("TITLE_ID", "BLUS30443")])[..40]), None);
}

// --- isoTitleId ---

#[tokio::test]
async fn reads_ps3_game_param_sfo_of_a_disc_image_else_the_disc_headers_serial() {
    let tmp = temp();
    let dir = tmp.path();
    let a = dir.join("a.iso");
    write(
        &a,
        iso(Some(&sfo(&[("TITLE_ID", "BLES01234")])), Some("BLUS-99999")),
    );
    assert_eq!(iso_title_id(&a).await, Some("BLES01234".to_string()));
    let b = dir.join("b.iso");
    write(&b, iso(None, Some("BLUS-30443  ")));
    assert_eq!(iso_title_id(&b).await, Some("BLUS30443".to_string()));
    let c = dir.join("c.iso");
    write(&c, vec![0u8; 4096]);
    assert_eq!(iso_title_id(&c).await, None);
    assert_eq!(iso_title_id(dir.join("missing.iso")).await, None);
}

// --- ps3TitleIds ---

#[tokio::test]
async fn reads_a_game_folder_a_serial_file_a_disc_image_else_the_name() {
    let tmp = temp();
    let dir = tmp.path();
    let disc = dir.join("Disc Game.ps3");
    mkdirs(disc.join("PS3_GAME"));
    write(
        disc.join("PS3_GAME").join("PARAM.SFO"),
        sfo(&[("TITLE_ID", "BLUS30443")]),
    );
    assert_eq!(ps3_title_ids(&disc, None).await, ids(&["BLUS30443"]));

    let psn = dir.join("PSN Game");
    mkdirs(&psn);
    write(psn.join("PARAM.SFO"), sfo(&[("TITLE_ID", "NPUB30024")]));
    assert_eq!(ps3_title_ids(&psn, None).await, ids(&["NPUB30024"]));

    // ES-DE's Game Serial layout, as a file and as a folder holding it.
    write(dir.join("Serial.ps3"), "npeb00001\n");
    assert_eq!(
        ps3_title_ids(dir.join("Serial.ps3"), None).await,
        ids(&["NPEB00001"])
    );
    let layout = dir.join("Inner.ps3");
    mkdirs(&layout);
    write(layout.join("Inner.ps3"), "BCUS98174");
    assert_eq!(ps3_title_ids(&layout, None).await, ids(&["BCUS98174"]));

    write(
        dir.join("Disc.iso"),
        iso(Some(&sfo(&[("TITLE_ID", "BLJM60001")])), None),
    );
    assert_eq!(
        ps3_title_ids(dir.join("Disc.iso"), None).await,
        ids(&["BLJM60001"])
    );

    // EBOOT.BIN of a disc folder: its PARAM.SFO is two folders up.
    let eboot = disc.join("PS3_GAME").join("USRDIR").join("EBOOT.BIN");
    mkdirs(disc.join("PS3_GAME").join("USRDIR"));
    write(&eboot, "x");
    assert_eq!(ps3_title_ids(&eboot, None).await, ids(&["BLUS30443"]));

    // Nothing inside says it: the serial in the name, if any.
    mkdirs(dir.join("Some Game [BLES-01807]"));
    assert_eq!(
        ps3_title_ids(dir.join("Some Game [BLES-01807]"), None).await,
        ids(&["BLES01807"])
    );
    mkdirs(dir.join("Some Game"));
    assert_eq!(
        ps3_title_ids(dir.join("Some Game"), None).await,
        Vec::<String>::new()
    );
    assert_eq!(
        ps3_title_ids(dir.join("gone.iso"), None).await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn reads_an_rpcs3_shortcuts_serial() {
    let tmp = temp();
    let lnk = tmp.path().join("Game.lnk");
    write(&lnk, "x");
    let read: ReadShortcut = Arc::new(|_file: &Path| {
        async {
            Ok(ShortcutLink {
                target: "C:\\RPCS3\\rpcs3.exe".to_string(),
                args: Some("--no-gui \"%RPCS3_GAMEID%:BLUS31142\"".to_string()),
                cwd: None,
            })
        }
        .boxed()
    });
    assert_eq!(ps3_title_ids(&lnk, Some(read)).await, ids(&["BLUS31142"]));
}

// --- PS3 HDD folders ---

#[tokio::test]
async fn lives_in_emulation_updates_and_dlc_ps3_dev_hdd0_and_is_made_when_missing() {
    let tmp = temp();
    let dir = tmp.path();
    assert_eq!(ps3_hdd_dir(dir), dir.join("Updates and DLC").join("PS3"));
    assert_eq!(
        ps3_dev0_dir(dir),
        dir.join("Updates and DLC").join("PS3").join("dev_hdd0")
    );
    ensure_ps3_hdd(dir).await.expect("ensure");
    ensure_ps3_hdd(dir).await.expect("ensure again");
    let made = readdir(ps3_dev0_dir(dir));
    assert!(made.contains(&"game".to_string()));
    assert!(made.contains(&"home".to_string()));
    assert_eq!(
        readdir(dir.join("Updates and DLC")),
        ids(&["PS3", "Switch", "Xbox360"])
    );
    assert!(ps3_dev0_dir(dir).join("home").join("00000001").exists());
    assert_eq!(readdir(dir), ids(&["Updates and DLC"]));
}

// --- movePs3HddToUpdates ---

fn old_hdd(dir: &Path) -> PathBuf {
    dir.join("roms").join("PS3 HDD")
}

#[tokio::test]
async fn moves_the_old_folder_whole_when_the_new_one_is_missing() {
    let tmp = temp();
    let dir = tmp.path();
    let log = Logger::silent();
    let game = old_hdd(dir)
        .join("dev_hdd0")
        .join("game")
        .join("BLUS30443")
        .join("USRDIR");
    mkdirs(&game);
    write(game.join("EBOOT.BIN"), "update");
    write(old_hdd(dir).join("dev_hdd0").join("note.txt"), "note");
    assert_eq!(
        move_ps3_hdd_to_updates(dir, &log).await.expect("move"),
        moved()
    );
    assert_eq!(
        read_text(
            ps3_dev0_dir(dir)
                .join("game")
                .join("BLUS30443")
                .join("USRDIR")
                .join("EBOOT.BIN")
        ),
        "update"
    );
    assert_eq!(read_text(ps3_dev0_dir(dir).join("note.txt")), "note");
    assert_eq!(readdir(dir.join("roms")), Vec::<String>::new());
}

#[tokio::test]
async fn merges_into_an_existing_new_folder_a_file_already_there_wins_the_old_one_is_kept() {
    let tmp = temp();
    let dir = tmp.path();
    let log = Logger::silent();
    let old_dev0 = old_hdd(dir).join("dev_hdd0");
    mkdirs(old_dev0.join("game").join("BLUS30443"));
    mkdirs(old_dev0.join("game").join("BLUS30444"));
    write(
        old_dev0.join("game").join("BLUS30443").join("PARAM.SFO"),
        "old",
    );
    write(
        old_dev0.join("game").join("BLUS30443").join("only-old.bin"),
        "only old",
    );
    write(
        old_dev0.join("game").join("BLUS30444").join("PARAM.SFO"),
        "other",
    );
    ensure_ps3_hdd(dir).await.expect("ensure");
    mkdirs(ps3_dev0_dir(dir).join("game").join("BLUS30443"));
    write(
        ps3_dev0_dir(dir)
            .join("game")
            .join("BLUS30443")
            .join("PARAM.SFO"),
        "new",
    );
    assert_eq!(
        move_ps3_hdd_to_updates(dir, &log).await.expect("move"),
        moved()
    );
    let new_game = ps3_dev0_dir(dir).join("game");
    assert_eq!(
        read_text(new_game.join("BLUS30443").join("PARAM.SFO")),
        "new"
    );
    assert_eq!(
        read_text(new_game.join("BLUS30443").join("only-old.bin")),
        "only old"
    );
    assert_eq!(
        read_text(new_game.join("BLUS30444").join("PARAM.SFO")),
        "other"
    );
    let kept = dir.join("roms").join("PS3 HDD.playout-old");
    assert_eq!(
        read_text(
            kept.join("dev_hdd0")
                .join("game")
                .join("BLUS30443")
                .join("PARAM.SFO")
        ),
        "old"
    );
    assert_eq!(readdir(dir.join("roms")), ids(&["PS3 HDD.playout-old"]));
}

#[tokio::test]
async fn does_nothing_when_there_is_no_old_folder() {
    let tmp = temp();
    let dir = tmp.path();
    let log = Logger::silent();
    assert_eq!(
        move_ps3_hdd_to_updates(dir, &log).await.expect("move"),
        none()
    );
    assert_eq!(readdir(dir), Vec::<String>::new());
    mkdirs(dir.join("roms").join("ps3"));
    assert_eq!(
        move_ps3_hdd_to_updates(dir, &log).await.expect("move"),
        none()
    );
    assert_eq!(readdir(dir), ids(&["roms"]));
    assert_eq!(readdir(dir.join("roms")), ids(&["ps3"]));
}

#[tokio::test]
async fn is_partial_when_a_file_cannot_be_moved_it_stays_in_the_old_folder_nothing_is_set_aside() {
    let tmp = temp();
    let dir = tmp.path();
    let log = Logger::silent();
    let old_game = old_hdd(dir).join("dev_hdd0").join("game");
    mkdirs(old_game.join("BLUS30443"));
    mkdirs(old_game.join("BLUS30444"));
    write(old_game.join("BLUS30443").join("EBOOT.BIN"), "held");
    write(old_game.join("BLUS30444").join("EBOOT.BIN"), "free");
    ensure_ps3_hdd(dir).await.expect("ensure");
    // The TS spied on fs.rename; junction.rs has the same seam for its tests.
    let held = [
        old_game.join("BLUS30443"),
        old_game.join("BLUS30443").join("EBOOT.BIN"),
    ];
    let rename: test_hooks::RenameHook = Arc::new(move |a: PathBuf, b: PathBuf| {
        let is_held = held.contains(&a);
        async move {
            if is_held {
                return Err(io::Error::other("held open"));
            }
            tokio::fs::rename(&a, &b).await
        }
        .boxed()
    });
    let mv = {
        let _hooks = test_hooks::install(test_hooks::Hooks {
            rename: Some(rename),
            readdir: None,
        });
        move_ps3_hdd_to_updates(dir, &log).await.expect("move")
    };
    assert_eq!(mv.outcome, Ps3HddMoveOutcome::Partial);
    assert!(mv
        .message
        .as_deref()
        .is_some_and(|m| m.contains(&*old_hdd(dir).to_string_lossy())));
    assert_eq!(
        read_text(
            ps3_dev0_dir(dir)
                .join("game")
                .join("BLUS30444")
                .join("EBOOT.BIN")
        ),
        "free"
    );
    assert_eq!(
        read_text(old_game.join("BLUS30443").join("EBOOT.BIN")),
        "held"
    );
    assert_eq!(readdir(dir.join("roms")), ids(&["PS3 HDD"]));
}

/// Fakes the old folder being on drive Z: (realpath) and `free_bytes` free on the new place's drive (statfs).
fn other_volume(dir: &Path, free_bytes: u64) -> Ps3HddMoveFs {
    let old = old_hdd(dir);
    Ps3HddMoveFs {
        realpath: Arc::new(move |path: &Path| {
            let path = path.to_path_buf();
            let old = old.clone();
            async move {
                if path == old {
                    Some(PathBuf::from("Z:\\Emulation\\roms\\PS3 HDD"))
                } else {
                    tokio::fs::canonicalize(&path).await.ok()
                }
            }
            .boxed()
        }),
        free_bytes: Arc::new(move |_path: &Path| async move { Some(free_bytes) }.boxed()),
    }
}

// PORT-NOTE: the two "across drives" tests tell the drives apart by a Windows drive letter ("Z:"), as the TS did
// (its fake real path only has a root on Windows).
#[cfg(windows)]
#[tokio::test]
async fn moves_nothing_across_drives_when_the_new_drive_lacks_room_for_it_plus_1_gb() {
    let tmp = temp();
    let dir = tmp.path();
    let log = Logger::silent();
    let game = old_hdd(dir).join("dev_hdd0").join("game").join("BLUS30443");
    mkdirs(&game);
    write(game.join("EBOOT.BIN"), vec![0u8; 4096]);
    ensure_ps3_hdd(dir).await.expect("ensure");
    // 1 GB free: the 4 KB tree plus the 1 GB headroom does not fit.
    let mv = move_ps3_hdd_to_updates_with(dir, &log, &other_volume(dir, 1024 * 1024 * 1024))
        .await
        .expect("move");
    assert_eq!(mv.outcome, Ps3HddMoveOutcome::NoSpace);
    assert!(mv
        .message
        .as_deref()
        .is_some_and(|m| m.contains("does not fit")));
    assert_eq!(
        std::fs::read(game.join("EBOOT.BIN")).expect("read").len(),
        4096
    );
    assert_eq!(
        readdir(ps3_dev0_dir(dir).join("game")),
        Vec::<String>::new()
    );
    assert_eq!(readdir(dir.join("roms")), ids(&["PS3 HDD"]));
}

#[cfg(windows)]
#[tokio::test]
async fn moves_across_drives_when_the_new_drive_has_room() {
    let tmp = temp();
    let dir = tmp.path();
    let log = Logger::silent();
    let game = old_hdd(dir).join("dev_hdd0").join("game").join("BLUS30443");
    mkdirs(&game);
    write(game.join("EBOOT.BIN"), "update");
    let mv = move_ps3_hdd_to_updates_with(dir, &log, &other_volume(dir, 2 * 1024 * 1024 * 1024))
        .await
        .expect("move");
    assert_eq!(mv, moved());
    assert_eq!(
        read_text(
            ps3_dev0_dir(dir)
                .join("game")
                .join("BLUS30443")
                .join("EBOOT.BIN")
        ),
        "update"
    );
}

/// `resolve(await readlink(link))`: where a junction points, without the `\??\` Windows may keep in front.
fn link_target(link: &Path) -> PathBuf {
    let target = std::fs::read_link(link).expect("readlink");
    let text = target.to_string_lossy().into_owned();
    let plain = text
        .strip_prefix("\\??\\")
        .or_else(|| text.strip_prefix("\\\\?\\"))
        .unwrap_or(&text);
    PathBuf::from(plain.trim_end_matches(['\\', '/']))
}

#[tokio::test]
async fn moves_a_junction_inside_as_a_junction_when_the_whole_folder_is_renamed_new_one_missing() {
    let tmp = temp();
    let dir = tmp.path();
    let log = Logger::silent();
    let target = dir.join("saves").join("rpcs3").join("savedata");
    mkdirs(&target);
    write(target.join("save.dat"), "save");
    let user = old_hdd(dir).join("dev_hdd0").join("home").join("00000001");
    mkdirs(&user);
    junction(&target, &user.join("savedata")).await;
    assert_eq!(
        move_ps3_hdd_to_updates(dir, &log).await.expect("move"),
        moved()
    );
    let moved_link = ps3_dev0_dir(dir)
        .join("home")
        .join("00000001")
        .join("savedata");
    assert!(std::fs::symlink_metadata(&moved_link)
        .expect("lstat")
        .file_type()
        .is_symlink());
    assert_eq!(link_target(&moved_link), target);
    assert_eq!(read_text(moved_link.join("save.dat")), "save");
    assert_eq!(read_text(target.join("save.dat")), "save");
}

#[tokio::test]
async fn drops_a_junction_inside_when_merging_into_an_existing_new_folder_keeping_its_target() {
    let tmp = temp();
    let dir = tmp.path();
    let log = Logger::silent();
    let target = dir.join("saves").join("rpcs3").join("savedata");
    mkdirs(&target);
    write(target.join("save.dat"), "save");
    let user = old_hdd(dir).join("dev_hdd0").join("home").join("00000001");
    mkdirs(&user);
    junction(&target, &user.join("savedata")).await;
    write(user.join("localusername"), "Me");
    ensure_ps3_hdd(dir).await.expect("ensure");
    assert_eq!(
        move_ps3_hdd_to_updates(dir, &log).await.expect("move"),
        moved()
    );
    let new_user = ps3_dev0_dir(dir).join("home").join("00000001");
    assert_eq!(readdir(&new_user), ids(&["localusername"]));
    assert_eq!(read_text(new_user.join("localusername")), "Me");
    assert_eq!(read_text(target.join("save.dat")), "save");
    assert_eq!(readdir(dir.join("roms")), Vec::<String>::new());
}

// --- activePs3HddDir ---

fn new_hdd(dir: &Path) -> PathBuf {
    dir.join("Updates and DLC").join("PS3")
}

#[tokio::test]
async fn is_the_new_folder_when_there_is_no_old_one() {
    let tmp = temp();
    let dir = tmp.path();
    assert_eq!(active_ps3_hdd_dir(dir).await, new_hdd(dir));
    ensure_ps3_hdd(dir).await.expect("ensure");
    assert_eq!(active_ps3_hdd_dir(dir).await, new_hdd(dir));
    // An old folder without dev_hdd0 does not count.
    mkdirs(old_hdd(dir));
    assert_eq!(active_ps3_hdd_dir(dir).await, new_hdd(dir));
}

#[tokio::test]
async fn is_the_old_folder_while_it_holds_dev_hdd0_and_the_marker_is_absent_even_with_games_in_the_new_one(
) {
    let tmp = temp();
    let dir = tmp.path();
    mkdirs(old_hdd(dir).join("dev_hdd0").join("game").join("BLUS30443"));
    assert_eq!(active_ps3_hdd_dir(dir).await, old_hdd(dir));
    // Made at start-up: an empty new game folder.
    ensure_ps3_hdd(dir).await.expect("ensure");
    assert_eq!(active_ps3_hdd_dir(dir).await, old_hdd(dir));
    // Without the marker, what is in the new place does not matter.
    mkdirs(new_hdd(dir).join("dev_hdd0").join("game").join("BLUS30444"));
    assert_eq!(active_ps3_hdd_dir(dir).await, old_hdd(dir));
}

#[tokio::test]
async fn is_the_new_folder_once_the_marker_is_there_even_with_an_old_one_left() {
    let tmp = temp();
    let dir = tmp.path();
    mkdirs(old_hdd(dir).join("dev_hdd0").join("game").join("BLUS30443"));
    mark_ps3_hdd_in_use(dir).await.expect("mark");
    assert!(readdir(new_hdd(dir)).contains(&PS3_HDD_IN_USE_MARKER.to_string()));
    assert_eq!(active_ps3_hdd_dir(dir).await, new_hdd(dir));
    std::fs::remove_file(new_hdd(dir).join(PS3_HDD_IN_USE_MARKER)).expect("rm");
    assert_eq!(active_ps3_hdd_dir(dir).await, old_hdd(dir));
}

#[tokio::test]
async fn counts_a_junctioned_old_folder_as_moved() {
    let tmp = temp();
    let dir = tmp.path();
    let elsewhere = dir.join("elsewhere");
    mkdirs(elsewhere.join("dev_hdd0").join("game").join("BLUS30443"));
    mkdirs(dir.join("roms"));
    junction(&elsewhere, &old_hdd(dir)).await;
    assert_eq!(active_ps3_hdd_dir(dir).await, new_hdd(dir));
}

// --- ps3HddFiles ---

#[tokio::test]
async fn lists_a_games_updates_dlc_and_licenses_and_nothing_of_other_games() {
    let tmp = temp();
    let dir = tmp.path();
    let hdd = dir.join("PS3 HDD");
    let dev0 = hdd.join("dev_hdd0");
    let game = dev0.join("game");
    mkdirs(game.join("BLUS30443").join("USRDIR").join("DLC"));
    write(game.join("BLUS30443").join("PARAM.SFO"), "sfo");
    write(
        game.join("BLUS30443").join("USRDIR").join("EBOOT.BIN"),
        "update",
    );
    write(
        game.join("BLUS30443")
            .join("USRDIR")
            .join("DLC")
            .join("pack.edat"),
        "dlc!",
    );
    mkdirs(game.join("BLUS30444"));
    write(game.join("BLUS30444").join("PARAM.SFO"), "other");
    // The game's own data folder (named after its serial) goes too; a longer serial's does not.
    mkdirs(game.join("BLUS30443DATA"));
    write(game.join("BLUS30443DATA").join("DATA.BIN"), "data");
    // A copy PlayOut was making when it closed: not the game's.
    mkdirs(game.join("BLUS30443.playout-new"));
    write(game.join("BLUS30443.playout-new").join("half"), "h");
    mkdirs(game.join("BLUS304431"));
    write(game.join("BLUS304431").join("PARAM.SFO"), "not ours");
    let exdata = dev0.join("home").join("00000001").join("exdata");
    mkdirs(&exdata);
    write(exdata.join("UP0001-BLUS30443_00-DLCPACK0000001.rap"), "r");
    write(exdata.join("UP0001-BLUS30444_00-DLCPACK0000001.rap"), "o");
    mkdirs(dev0.join("exdata"));
    write(
        dev0.join("exdata")
            .join("UP0001-BLUS30443_00-DLCPACK0000002.edat"),
        "e",
    );
    // savedata is a junction into the saves folder: never followed.
    let saves = dir.join("saves");
    mkdirs(saves.join("BLUS30443-SAVE"));
    write(saves.join("BLUS30443-SAVE").join("DATA"), "save");
    junction(&saves, &dev0.join("home").join("00000001").join("savedata")).await;
    junction(&saves, &game.join("BLUS30443").join("linked")).await;

    let files = ps3_hdd_files(&hdd, &["blus30443"]).await;
    let mut paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    paths.sort();
    let mut expected = vec![
        "dev_hdd0/exdata/UP0001-BLUS30443_00-DLCPACK0000002.edat",
        "dev_hdd0/game/BLUS30443/PARAM.SFO",
        "dev_hdd0/game/BLUS30443/USRDIR/DLC/pack.edat",
        "dev_hdd0/game/BLUS30443/USRDIR/EBOOT.BIN",
        "dev_hdd0/game/BLUS30443DATA/DATA.BIN",
        "dev_hdd0/home/00000001/exdata/UP0001-BLUS30443_00-DLCPACK0000001.rap",
    ];
    expected.sort();
    assert_eq!(paths, expected);
    assert_eq!(
        files
            .iter()
            .find(|f| f.path.ends_with("pack.edat"))
            .map(|f| f.size),
        Some(4)
    );
    assert!(ps3_hdd_files(&hdd, &[] as &[&str]).await.is_empty());
    assert!(ps3_hdd_files(&hdd, &["../game"]).await.is_empty());
    assert!(ps3_hdd_files(dir.join("nowhere"), &["BLUS30443"])
        .await
        .is_empty());
}

#[tokio::test]
async fn sends_the_licenses_of_the_games_dlc_filed_under_another_serial_the_content_id_its_edat_names(
) {
    let tmp = temp();
    let dir = tmp.path();
    let hdd = dir.join("Updates and DLC").join("PS3");
    let dev0 = hdd.join("dev_hdd0");
    // An EDAT's NPD header: "NPD\0", then the content id at 0x10 (0x30 bytes).
    let npd = |content_id: &str| -> Vec<u8> {
        let mut b = vec![0u8; 0x80];
        b[0..4].copy_from_slice(b"NPD\0");
        b[0x10..0x10 + content_id.len()].copy_from_slice(content_id.as_bytes());
        b
    };
    let dlc = "UP9000-NPUA80999_00-DLCMAPPACK000001";
    let usrdir = dev0.join("game").join("BCUS98176").join("USRDIR");
    mkdirs(usrdir.join("DLC"));
    write(usrdir.join("DLC").join("maps.edat"), npd(dlc));
    // Not an EDAT (no NPD header), and an EDAT with garbage where the id goes: no license from them.
    write(usrdir.join("other.edat"), "not npd");
    write(usrdir.join("bad.edat"), npd("../../x"));
    let exdata = dev0.join("home").join("00000001").join("exdata");
    mkdirs(&exdata);
    write(exdata.join(format!("{dlc}.rap")), "license");
    write(
        exdata.join("UP9000-NPUA80998_00-DLCMAPPACK000001.rap"),
        "another game",
    );
    let files = ps3_hdd_files(&hdd, &["BCUS98176"]).await;
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&format!("dev_hdd0/home/00000001/exdata/{dlc}.rap").as_str()));
    assert!(
        !paths.contains(&"dev_hdd0/home/00000001/exdata/UP9000-NPUA80998_00-DLCMAPPACK000001.rap")
    );
    assert_eq!(
        edat_content_id(usrdir.join("DLC").join("maps.edat")).await,
        Some(dlc.to_string())
    );
    assert_eq!(edat_content_id(usrdir.join("other.edat")).await, None);
    assert_eq!(edat_content_id(usrdir.join("bad.edat")).await, None);
}

// --- isPs3HddTransferPath ---

#[test]
fn takes_a_games_folders_and_licenses_only() {
    let ok = |p: &str| -> bool { is_ps3_hdd_transfer_path(&p.split('/').collect::<Vec<_>>()) };
    assert!(ok("dev_hdd0/game/BLUS30443/USRDIR/EBOOT.BIN"));
    assert!(ok("dev_hdd0/game/BLUS30443DATA/x"));
    assert!(ok("dev_hdd0/exdata/UP0001-BLUS30443_00-X.rap"));
    assert!(ok(
        "dev_hdd0/home/00000001/exdata/UP0001-BLUS30443_00-X.rap"
    ));
    assert!(!ok("dev_hdd0/home/00000001/savedata/BLUS30443-SAVE/DATA"));
    assert!(!ok("dev_hdd0/home/00000001/trophy/x"));
    assert!(!ok("dev_hdd0/game/BLUS30443"));
    assert!(!ok("dev_hdd0/exdata/sub/x.rap"));
    assert!(!ok("dev_flash/x"));
}
