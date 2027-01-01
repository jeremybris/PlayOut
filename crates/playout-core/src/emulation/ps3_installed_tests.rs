use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, ScannedGame};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::disc_id::{ChdReader, ChdSlice};
use super::ps3_hdd::{chd_title_id, ps3_disc_encrypted, ps3_hdd_dir, ps3_title_ids};
use super::ps3_hdd_tests::{iso, sfo};
use super::ps3_installed::*;
use super::types::ScanRomsResult;
use super::{create_emulation_service, EmulationServiceDeps};
use crate::emulator_setup::junction::symlink_junction;
use crate::logger::Logger;
use crate::providers::types::ScanContext;
use crate::store::settings_store::SettingsStore;

fn put(path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, data).expect("write");
}

/// What RPCS3 leaves in dev_hdd0\game for one title.
pub(crate) fn install(games: &Path, folder: &str, category: &str, title: &str) -> PathBuf {
    let dir = games.join(folder);
    put(
        dir.join("PARAM.SFO"),
        sfo(&[
            ("CATEGORY", category),
            ("TITLE", title),
            ("TITLE_ID", &folder[..9]),
        ]),
    );
    put(dir.join("USRDIR").join("EBOOT.BIN"), "SCE");
    dir
}

/// A library game at `path`.
fn card(id: &str, path: &Path, extra: Value) -> Game {
    serde_json::from_value(json!({
        "id": id, "source": "rom", "externalId": id, "platformId": "ps3", "title": id, "sortTitle": id,
        "installed": true, "romPath": path, "extra": extra,
        "launch": { "kind": "uri", "uri": "x" }, "tracking": { "mode": "none" }, "hidden": false,
        "favorite": false, "playtimeMinutes": 0, "playCount": 0, "addedAt": "2026-01-01T00:00:00Z",
        "metadata": {}, "media": {}, "metadataStatus": "none", "user": {}
    }))
    .expect("a game")
}

/// An Emulation folder, and a scan of it by the emulation service.
struct Fixture {
    tmp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("temp dir");
        std::fs::create_dir_all(tmp.path().join("roms").join("ps3")).expect("mkdir");
        Fixture { tmp }
    }

    fn emu(&self) -> &Path {
        self.tmp.path()
    }

    fn games(&self) -> PathBuf {
        ps3_game_dir(ps3_hdd_dir(self.emu()))
    }

    async fn scan(&self) -> Vec<ScannedGame> {
        let scanned = self.scan_result().await;
        assert!(!scanned.ps3_games_unlisted);
        assert!(scanned.unknown_folders.is_empty());
        scanned.games
    }

    async fn scan_result(&self) -> ScanRomsResult {
        let service = create_emulation_service(EmulationServiceDeps {
            settings: Arc::new(SettingsStore::new(self.emu().join("settings.json"))),
            resources_dir: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/systems"),
            log: Logger::silent(),
            managed: None,
        })
        .expect("the service");
        let mut settings = default_settings();
        settings.library.emulation_dir = Some(self.emu().to_string_lossy().into_owned());
        settings.library.roms_root = Some(self.emu().join("roms").to_string_lossy().into_owned());
        service
            .scan_roms(&ScanContext {
                settings,
                log: Logger::silent(),
                resources_dir: PathBuf::new(),
                progress: Arc::new(|_, _| {}),
            })
            .await
    }
}

fn titles(games: &[ScannedGame]) -> Vec<&str> {
    games.iter().map(|g| g.title.as_str()).collect()
}

#[tokio::test]
async fn lists_the_hard_drive_games_rpcs3_has_installed_and_none_of_its_other_folders() {
    let f = Fixture::new();
    let games = f.games();
    let cars = install(&games, "NPUA80088", "HG", "Calling All\nCars!\u{2122}");
    // An update with a program of its own, a game's data, one without a program, a folder PlayOut set aside, RPCS3's own.
    install(&games, "BLUS30090", "GD", "Update");
    install(&games, "NPUB30001GAMEDATA", "GD", "Data");
    install(&games, "NPUA80002.playout-old", "HG", "Set aside");
    let half = install(&games, "NPUA80001", "HG", "Half installed");
    std::fs::remove_file(half.join("USRDIR").join("EBOOT.BIN")).expect("remove");
    std::fs::create_dir_all(games.join("TEST12345")).expect("mkdir");
    std::fs::create_dir_all(games.join("\u{FF04}locks")).expect("mkdir");
    put(games.join("a file"), "x");
    put(f.emu().join("roms").join("ps3").join("Disc.chd"), "x");

    let found = f.scan().await;
    assert_eq!(titles(&found), ["Disc", "Calling All Cars!\u{2122}"]);
    let game = &found[1];
    assert_eq!(game.external_id, "PS3 HDD/dev_hdd0/game/NPUA80088");
    assert_eq!(game.platform_id, "ps3");
    assert_eq!(game.rom_path.as_deref(), cars.to_str());
    let extra = game.extra.as_ref().expect("extra");
    for (key, value) in [
        ("directory", json!(true)),
        ("ps3Kind", json!("psn")),
        ("ps3Hdd", json!(true)),
        ("extension", json!("")),
    ] {
        assert_eq!(extra.get(key), Some(&value), "{key}");
    }
}

#[tokio::test]
async fn lists_them_from_the_old_place_of_the_hard_drive_too_under_the_same_id() {
    let f = Fixture::new();
    let old = f.emu().join("roms").join("PS3 HDD");
    install(&ps3_game_dir(&old), "NPUA80088", "HG", "Cars");
    let found = f.scan().await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].external_id, "PS3 HDD/dev_hdd0/game/NPUA80088");
}

#[tokio::test]
async fn a_game_without_a_title_goes_by_its_folder() {
    let f = Fixture::new();
    install(&f.games(), "NPUA80088", "HG", " ");
    assert_eq!(titles(&f.scan().await), ["NPUA80088"]);
}

#[tokio::test]
async fn a_game_the_rom_folder_starts_already_is_listed_once() {
    let f = Fixture::new();
    let games = f.games();
    let linked = install(&games, "NPUA80088", "HG", "Linked");
    install(&games, "NPUA80089", "HG", "By serial");
    install(&games, "NPUA80090", "HG", "Also a disc");
    let ps3 = f.emu().join("roms").join("ps3");
    symlink_junction(&linked, &ps3.join("Linked Game"))
        .await
        .expect("junction");
    put(ps3.join("Serial Game.ps3"), "NPUA80089");
    // A disc image of a game that is installed too is another copy.
    put(
        ps3.join("Disc.iso"),
        iso(Some(&sfo(&[("TITLE_ID", "NPUA80090")])), None),
    );
    // A PSN game kept as a folder there: what is installed under its serial is its update.
    install(&games, "NPUA80091", "HG", "Update that looks like the game");
    let psn = install(&ps3, "NPUA80091", "HG", "x");
    std::fs::rename(&psn, ps3.join("Folder Game")).expect("rename");
    let mut found: Vec<String> = f.scan().await.into_iter().map(|g| g.title).collect();
    found.sort();
    assert_eq!(
        found,
        [
            "Also a disc",
            "Disc",
            "Folder Game",
            "Linked Game",
            "Serial Game"
        ]
    );
}

#[tokio::test]
async fn only_an_installed_games_own_real_folder_in_the_hard_drive_in_use_may_be_deleted() {
    let f = Fixture::new();
    let hdd = ps3_hdd_dir(f.emu());
    let games = f.games();
    let game = install(&games, "NPUA80088", "HG", "Game");
    let update = install(&games, "BLUS30090", "GD", "Update");
    let elsewhere = install(&f.emu().join("other"), "NPUA80089", "HG", "Elsewhere");
    let link = games.join("NPUA80089");
    symlink_junction(&elsewhere, &link).await.expect("junction");
    assert!(is_own_installed_folder(&hdd, &game).await);
    for path in [
        &update,
        &elsewhere,
        &link,
        &games,
        &hdd,
        &game.join("USRDIR"),
    ] {
        assert!(!is_own_installed_folder(&hdd, path).await, "{path:?}");
    }
}

#[tokio::test]
async fn a_game_whose_folder_is_gone_is_gone_and_one_that_cannot_be_read_is_not() {
    let f = Fixture::new();
    // Reading a folder as a file fails for another reason than "not found", as a file in use does.
    let busy = f.games().join("NPUA80001");
    std::fs::create_dir_all(busy.join("PARAM.SFO")).expect("mkdir");
    let games = [
        card("busy", &busy, json!({ "ps3Hdd": true })),
        card(
            "gone",
            &f.games().join("NPUA80002"),
            json!({ "ps3Hdd": true }),
        ),
        card("rom", &busy, json!({})),
    ];
    assert_eq!(
        unreadable_installed_ps3_games(&games).await,
        HashSet::from(["busy".to_string()])
    );
}

#[tokio::test]
async fn a_hard_drive_that_cannot_be_listed_is_said_to_be_so() {
    let f = Fixture::new();
    put(f.emu().join("roms").join("ps3").join("Disc.iso"), "x");
    // A file where the folder should be: there, and not to be listed.
    put(f.games(), "x");
    let scanned = f.scan_result().await;
    assert!(scanned.ps3_games_unlisted);
    assert_eq!(titles(&scanned.games), ["Disc"]);
}

// --- PS3 discs kept as a CHD ---

#[tokio::test]
async fn a_chds_serial_is_read_from_its_image_once_else_from_its_name() {
    let f = Fixture::new();
    let chd = f.emu().join("Game [BLES-00001].chd");
    put(&chd, "chd");
    // Without a reader, and when the helper does not answer: the serial in the name.
    assert_eq!(chd_title_id(&chd, None).await, None);
    assert_eq!(ps3_title_ids(&chd, None).await, ["BLES00001"]);
    let silent: ChdReader = Arc::new(|_, _, _| async { Ok(None) }.boxed());
    assert_eq!(chd_title_id(&chd, Some(silent)).await, None);

    let image = Arc::new(iso(Some(&sfo(&[("TITLE_ID", "BLUS30443")])), None));
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let reader: ChdReader = Arc::new(move |_, offset, length| {
        counted.fetch_add(1, Ordering::SeqCst);
        let end = image.len().min((offset + length) as usize);
        let data = image[(offset as usize).min(end)..end].to_vec();
        let image_bytes = image.len() as u64;
        async move {
            Ok(Some(ChdSlice {
                classification: "dvd".to_string(),
                image_bytes,
                data,
            }))
        }
        .boxed()
    });
    let id = chd_title_id(&chd, Some(reader.clone())).await;
    assert_eq!(id.as_deref(), Some("BLUS30443"));
    let once = reads.load(Ordering::SeqCst);
    let again = chd_title_id(&chd, Some(reader)).await;
    assert_eq!(again.as_deref(), Some("BLUS30443"));
    assert_eq!(reads.load(Ordering::SeqCst), once);
}

/// `iso` with PS3_GAME\USRDIR\EBOOT.BIN starting with `program`.
pub(crate) fn iso_with_program(program: &[u8]) -> Vec<u8> {
    const S: usize = 2048;
    let mut image = iso(None, None);
    let entry = |image: &mut Vec<u8>, at: usize, name: &str, lba: u32, size: u32| {
        let len = 33 + name.len() + 1 - name.len() % 2;
        image[at] = len as u8;
        image[at + 2..at + 6].copy_from_slice(&lba.to_le_bytes());
        image[at + 10..at + 14].copy_from_slice(&size.to_le_bytes());
        image[at + 32] = name.len() as u8;
        image[at + 33..at + 33 + name.len()].copy_from_slice(name.as_bytes());
    };
    // After the "." and ".." of PS3_GAME (34 bytes each).
    entry(&mut image, 21 * S + 68, "USRDIR", 22, S as u32);
    entry(&mut image, 22 * S, "EBOOT.BIN;1", 23, program.len() as u32);
    image[23 * S..23 * S + program.len()].copy_from_slice(program);
    image
}

#[tokio::test]
async fn tells_a_ps3_disc_that_is_still_encrypted_by_its_program() {
    let f = Fixture::new();
    let check = |name: &str, image: Vec<u8>| {
        let path = f.emu().join(name);
        put(&path, image);
        async move { ps3_disc_encrypted(path.to_str().expect("utf-8")).await }
    };
    assert!(check("encrypted.iso", iso_with_program(b"\x91\x02\x7a\x5e\x10")).await);
    assert!(!check("signed.iso", iso_with_program(b"SCE\0\0")).await);
    assert!(!check("plain.iso", iso_with_program(b"\x7fELF\x02")).await);
    // No PS3 disc: none of its business.
    assert!(!check("no program.iso", iso(None, None)).await);
    assert!(!check("other.iso", vec![7; 4096]).await);
    assert!(!ps3_disc_encrypted("missing.iso").await);
    // Many parts, which a folder lists as 0, 1, 10, 11, 2, ...: the program is in one of the last.
    let many = iso_with_program(b"SCE\0\0");
    for (i, part) in many.chunks(2048 * 2).enumerate().skip(1) {
        put(f.emu().join(format!("many.iso.{i}")), part);
    }
    assert!(many.chunks(2048 * 2).len() >= 12);
    assert!(!check("many.iso.0", many[..2048 * 2].to_vec()).await);
    // A split image, its parts cut in the middle of the directories.
    let whole = iso_with_program(b"\x91\x02\x7a\x5e\x10");
    let (first, rest) = whole.split_at(21 * 2048 + 70);
    put(f.emu().join("split.iso.1"), rest);
    assert!(check("split.iso.0", first.to_vec()).await);
}

#[test]
fn an_installed_games_id_names_its_folder_and_no_other_id_does() {
    let id = installed_ps3_external_id("NPUA80088");
    assert_eq!(installed_ps3_folder(&id), Some("NPUA80088"));
    for other in [
        "ps3/Game.iso",
        "PS3 HDD/dev_hdd0/game/",
        "PS3 HDD/dev_hdd0/game/a/b",
        "\u{2122}",
    ] {
        assert_eq!(installed_ps3_folder(other), None, "{other}");
    }
}

#[tokio::test]
async fn finds_the_rom_folders_game_that_stands_for_an_installed_one() {
    let f = Fixture::new();
    install(&f.games(), "NPUA80088", "HG", "Cars");
    let serial = f.emu().join("roms").join("ps3").join("Cars.ps3");
    put(&serial, "NPUA80088");
    let other = f.emu().join("roms").join("ps3").join("Other.ps3");
    put(&other, "NPUA80089");
    let games = [
        card("other", &other, json!({})),
        card("cars", &serial, json!({})),
    ];
    let hdd = ps3_hdd_dir(f.emu());
    let find = |folder: &str| installed_ps3_external_id(folder);
    let found = game_standing_for(&find("NPUA80088"), &hdd, &games).await;
    assert_eq!(found.map(|g| g.id).as_deref(), Some("cars"));
    // One that is not installed has no stand-in.
    assert!(game_standing_for(&find("NPUA80089"), &hdd, &games)
        .await
        .is_none());
    assert!(game_standing_for("ps3/Cars.ps3", &hdd, &games)
        .await
        .is_none());
}
