//! Port of `src/main/emulation/updates-dlc.test.ts`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tempfile::TempDir;

use super::ps3_hdd::{old_ps3_hdd_dir, ps3_dev0_dir, updates_dlc_dir};
use super::updates_dlc::{
    game_words, has_updates_dlc, switch_game_key, updates_dlc_entries_for, updates_dlc_files,
    updates_dlc_of, UpdatesDlcEntriesForOptions, UpdatesDlcEntry, UpdatesDlcGame, UpdatesDlcItem,
};

/// A PARAM.SFO with these string entries (format 0x0204, utf8 with a trailing null).
fn sfo(entries: &[(&str, &str)]) -> Vec<u8> {
    let key_table: Vec<u8> = entries
        .iter()
        .flat_map(|(k, _)| k.bytes().chain(std::iter::once(0)))
        .collect();
    let values: Vec<Vec<u8>> = entries
        .iter()
        .map(|(_, v)| v.bytes().chain(std::iter::once(0)).collect())
        .collect();
    let index_size = 16 * entries.len();
    let key_start = 20 + index_size;
    let data_start = key_start + key_table.len();
    let mut out = Vec::new();
    out.extend_from_slice(&0x0050_5346u32.to_be_bytes());
    out.extend_from_slice(&0x0101u32.to_le_bytes());
    out.extend_from_slice(&(key_start as u32).to_le_bytes());
    out.extend_from_slice(&(data_start as u32).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    let mut key_offset = 0usize;
    let mut data_offset = 0usize;
    for (i, (k, _)) in entries.iter().enumerate() {
        out.extend_from_slice(&(key_offset as u16).to_le_bytes());
        out.extend_from_slice(&0x0204u16.to_le_bytes());
        out.extend_from_slice(&(values[i].len() as u32).to_le_bytes());
        out.extend_from_slice(&(values[i].len() as u32).to_le_bytes());
        out.extend_from_slice(&(data_offset as u32).to_le_bytes());
        key_offset += k.len() + 1;
        data_offset += values[i].len();
    }
    out.extend_from_slice(&key_table);
    for v in &values {
        out.extend_from_slice(v);
    }
    out
}

/// The temp folder of one test (`dir`, `emu`, `roms` of the TS; removed when dropped).
struct Fixture {
    _dir: TempDir,
    emu: PathBuf,
    roms: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("playout-updates-dlc-")
            .tempdir()
            .expect("temp dir");
        let emu = dir.path().join("Emulation");
        let roms = dir.path().join("roms");
        Self {
            _dir: dir,
            emu,
            roms,
        }
    }

    fn switch_dir(&self) -> PathBuf {
        updates_dlc_dir(&self.emu).join("Switch")
    }

    fn xbox_dir(&self) -> PathBuf {
        updates_dlc_dir(&self.emu).join("Xbox360")
    }

    async fn rom(&self, system_id: &str, name: impl AsRef<Path>) -> UpdatesDlcGame {
        let name = name.as_ref();
        let rom_path = put(self.roms.join(system_id).join(name)).await;
        UpdatesDlcGame {
            id: format!("rom:{}", name.display()),
            system_id: system_id.to_string(),
            rom_path,
            ..Default::default()
        }
    }

    async fn ps3_folder(&self, name: &str, serial: &str) -> UpdatesDlcGame {
        let rom_path = self.roms.join("ps3").join(name);
        put_data(
            rom_path.join("PS3_GAME").join("PARAM.SFO"),
            &sfo(&[("TITLE_ID", serial), ("APP_VER", "01.00")]),
        )
        .await;
        UpdatesDlcGame {
            id: format!("rom:{name}"),
            system_id: "ps3".to_string(),
            rom_path,
            ..Default::default()
        }
    }

    async fn ps3_serial_file(&self, name: &str, serial: &str) -> UpdatesDlcGame {
        let rom_path = put_data(
            self.roms.join("ps3").join(name),
            format!("{serial}\n").as_bytes(),
        )
        .await;
        UpdatesDlcGame {
            id: format!("rom:{name}"),
            system_id: "ps3".to_string(),
            rom_path,
            ..Default::default()
        }
    }

    const TOTK_ROM: &'static str =
        "The Legend of Zelda Tears of the Kingdom [0100F2C0115B6000]+[v1.2.1][US](nsw2u.com).xci";
    const TOTK_TITLE: &'static str = "The Legend of Zelda: Tears of the Kingdom";

    async fn totk(&self) -> UpdatesDlcGame {
        self.totk_as(Self::TOTK_ROM, &[Self::TOTK_TITLE]).await
    }

    async fn totk_as(&self, name: &str, titles: &[&str]) -> UpdatesDlcGame {
        UpdatesDlcGame {
            titles: Some(titles.iter().map(|t| t.to_string()).collect()),
            ..self.rom("switch", name).await
        }
    }
}

async fn put_data(path: PathBuf, data: &[u8]) -> PathBuf {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.expect("mkdir");
    }
    tokio::fs::write(&path, data).await.expect("write");
    path
}

async fn put(path: PathBuf) -> PathBuf {
    put_data(path, b"x").await
}

fn last_names<'a>(paths: impl Iterator<Item = &'a Path>) -> Vec<String> {
    let mut names: Vec<String> = paths
        .map(|p| {
            let text = p.to_string_lossy();
            text.rsplit(['\\', '/']).next().unwrap_or("").to_string()
        })
        .collect();
    names.sort();
    names
}

fn sorted(items: &[UpdatesDlcItem]) -> Vec<String> {
    last_names(items.iter().map(|i| i.path.as_path()))
}

fn sorted_entries(entries: &[UpdatesDlcEntry]) -> Vec<String> {
    last_names(entries.iter().map(|e| e.path.as_path()))
}

fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

fn sorted_strings(names: &[&str]) -> Vec<String> {
    let mut out = strings(names);
    out.sort();
    out
}

async fn entries_for(
    game: &UpdatesDlcGame,
    emu: &Path,
    others: &[UpdatesDlcGame],
) -> Vec<UpdatesDlcEntry> {
    updates_dlc_entries_for(game, emu, others, UpdatesDlcEntriesForOptions::default()).await
}

// --- gameWords ---

#[test]
fn game_words_keeps_the_words_naming_the_game() {
    assert_eq!(
        game_words("Zelda BOTW [Update v1.6.0].nsp", true),
        ["zelda", "botw"]
    );
    assert_eq!(game_words("Zelda BOTW.xci", true), ["zelda", "botw"]);
    assert_eq!(game_words("Halo 3 (USA) {DLC}.iso", true), ["halo", "3"]);
    assert_eq!(game_words("Game v65536.nsp", true), ["game"]);
    assert_eq!(game_words("Game 1.0.2 Update.nsp", true), ["game"]);
    assert_eq!(
        game_words("Pokémon_Sword.Patch", false),
        ["pokemon", "sword"]
    );
    assert_eq!(game_words("The Witcher 3 - Base", false), ["witcher", "3"]);
    // A folder keeps what looks like an extension.
    assert_eq!(game_words("Some.Game", false), ["some", "game"]);
    assert_eq!(game_words("Some.Game", true), ["some"]);
}

// --- hasUpdatesDlc ---

#[test]
fn has_updates_dlc_is_true_for_switch_ps3_and_xbox_360_only() {
    assert!(["switch", "ps3", "xbox360"]
        .iter()
        .all(|s| has_updates_dlc(s)));
    assert!(!has_updates_dlc("psx"));
}

// --- switchGameKey ---

#[test]
fn switch_game_key_clears_the_low_13_bits_a_games_update_and_dlc_share_its_key_the_next_game_does_not(
) {
    assert_eq!(switch_game_key("0100A96014FD0000"), "0100A96014FD0000");
    assert_eq!(switch_game_key("0100A96014FD0800"), "0100A96014FD0000");
    assert_eq!(switch_game_key("0100A96014FD1001"), "0100A96014FD0000");
    assert_eq!(switch_game_key("0100A96014FD1FFF"), "0100A96014FD0000");
    // A base id with bit 13 set, and its DLC above it.
    assert_eq!(switch_game_key("01007EF00011E000"), "01007EF00011E000");
    assert_eq!(switch_game_key("01007EF00011E800"), "01007EF00011E000");
    assert_eq!(switch_game_key("01007EF00011F001"), "01007EF00011E000");
    // The game 0x2000 above is another game.
    assert_eq!(switch_game_key("0100ABCD12342800"), "0100ABCD12342000");
    assert_ne!(
        switch_game_key("0100ABCD12342800"),
        switch_game_key("0100ABCD12340000")
    );
}

// --- updatesDlcOf: PS3 ---

async fn hdd(dev0: &Path) {
    for f in [
        "BLUS30443",
        "BLUS30443DATA",
        "blus30443GAMEDATA",
        "BLUS30444",
        "BLUS304431",
        "BLUS30443.playout-old",
        "BLUS30443.playout-new",
    ] {
        put_data(dev0.join("game").join(f).join("PARAM.SFO"), b"12345").await;
    }
    put_data(
        dev0.join("game")
            .join("BLUS30443")
            .join("USRDIR")
            .join("EBOOT.BIN"),
        b"1234567890",
    )
    .await;
    // A file named after the serial is not a game folder.
    put(dev0.join("game").join("BLUS30443.txt")).await;
    put_data(
        dev0.join("exdata")
            .join("UP9000-BLUS30443_00-LICENSE00000000.rap"),
        b"license",
    )
    .await;
    put_data(
        dev0.join("home")
            .join("00000001")
            .join("exdata")
            .join("UP9000-BLUS30443_00-X.edat"),
        b"license",
    )
    .await;
}

const BLUS30443_FOLDERS: [&str; 3] = ["BLUS30443", "BLUS30443DATA", "blus30443GAMEDATA"];

#[tokio::test]
async fn ps3_lists_the_serials_folders_in_dev_hdd0_game_with_their_size() {
    let fx = Fixture::new();
    hdd(&ps3_dev0_dir(&fx.emu)).await;
    let game = fx.ps3_folder("Game", "BLUS30443").await;
    let items = updates_dlc_of(&game, &fx.emu, &[]).await;
    assert_eq!(sorted(&items), strings(&BLUS30443_FOLDERS));
    let main = items
        .iter()
        .find(|i| i.path.to_string_lossy().ends_with("BLUS30443"))
        .expect("the serial's own folder");
    assert_eq!(
        main.path,
        ps3_dev0_dir(&fx.emu).join("game").join("BLUS30443")
    );
    assert_eq!(main.bytes, Some(15));
    // Never the licenses in exdata.
    assert!(!items
        .iter()
        .any(|i| i.path.to_string_lossy().to_lowercase().contains("exdata")));
}

#[tokio::test]
async fn ps3_takes_the_serial_of_a_ps3_serial_file() {
    let fx = Fixture::new();
    hdd(&ps3_dev0_dir(&fx.emu)).await;
    let game = fx.ps3_serial_file("Serial.ps3", "BLUS30444").await;
    assert_eq!(
        sorted(&updates_dlc_of(&game, &fx.emu, &[]).await),
        strings(&["BLUS30444"])
    );
}

#[tokio::test]
async fn ps3_leaves_a_serial_another_ps3_game_of_the_library_has() {
    let fx = Fixture::new();
    hdd(&ps3_dev0_dir(&fx.emu)).await;
    let game = fx.ps3_folder("Game", "BLUS30443").await;
    let copy = fx.ps3_serial_file("Copy.ps3", "BLUS30443").await;
    assert_eq!(
        updates_dlc_of(&game, &fx.emu, &[game.clone(), copy.clone()]).await,
        []
    );
    // Another system's game with the same serial in its name does not count.
    let others = [
        UpdatesDlcGame {
            system_id: "psx".to_string(),
            ..copy.clone()
        },
        fx.ps3_serial_file("Other.ps3", "BLUS30444").await,
    ];
    assert_eq!(
        sorted(&updates_dlc_of(&game, &fx.emu, &others).await),
        strings(&BLUS30443_FOLDERS)
    );
}

#[tokio::test]
async fn ps3_reads_the_ps3_hdd_that_is_in_use_the_old_place_while_rpcs3_still_uses_it() {
    let fx = Fixture::new();
    hdd(&old_ps3_hdd_dir(&fx.emu).join("dev_hdd0")).await;
    let game = fx.ps3_folder("Game", "BLUS30443").await;
    let items = updates_dlc_of(&game, &fx.emu, &[]).await;
    assert_eq!(sorted(&items), strings(&BLUS30443_FOLDERS));
    let old = old_ps3_hdd_dir(&fx.emu);
    assert!(items.iter().all(|i| i
        .path
        .to_string_lossy()
        .starts_with(&*old.to_string_lossy())));
}

#[tokio::test]
async fn ps3_lists_nothing_without_a_serial_or_a_ps3_hdd() {
    let fx = Fixture::new();
    let game = fx.ps3_folder("Game", "BLUS30443").await;
    assert_eq!(updates_dlc_of(&game, &fx.emu, &[]).await, []);
    hdd(&ps3_dev0_dir(&fx.emu)).await;
    let none = UpdatesDlcGame {
        id: "rom:n".to_string(),
        system_id: "ps3".to_string(),
        rom_path: put(fx.roms.join("ps3").join("NoSerial.iso")).await,
        ..Default::default()
    };
    assert_eq!(updates_dlc_of(&none, &fx.emu, &[]).await, []);
}

// --- updatesDlcOf: Switch and Xbox 360 ---

#[tokio::test]
async fn matches_switch_updates_and_dlc_by_title_id() {
    let fx = Fixture::new();
    put_data(
        fx.switch_dir()
            .join("Update [0100A96014FD0800][v65536].nsp"),
        b"123",
    )
    .await;
    put(fx.switch_dir().join("Some DLC [0100A96014FD1001].nsp")).await;
    put(fx.switch_dir().join("Other Update [0100B12345670800].nsp")).await;
    // A similar name with another title id is another game's.
    put(fx.switch_dir().join("Game [0100C00000000800].nsp")).await;
    let game = fx.rom("switch", "Game [0100A96014FD0000].nsp").await;
    let other = fx.rom("switch", "Other [0100B12345670000].xci").await;
    let items = updates_dlc_of(&game, &fx.emu, &[other.clone()]).await;
    assert_eq!(
        sorted(&items),
        strings(&[
            "Some DLC [0100A96014FD1001].nsp",
            "Update [0100A96014FD0800][v65536].nsp"
        ])
    );
    assert_eq!(
        items
            .iter()
            .find(|i| i.path.to_string_lossy().ends_with("[v65536].nsp"))
            .expect("the update")
            .bytes,
        Some(3)
    );
    assert_eq!(
        sorted(&updates_dlc_of(&other, &fx.emu, &[game.clone()]).await),
        strings(&["Other Update [0100B12345670800].nsp"])
    );
}

#[tokio::test]
async fn matches_switch_entries_by_name() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("Metroid Dread [Update v2.1.0].nsp")).await;
    put(fx
        .switch_dir()
        .join("Metroid Prime Remastered [Update v1.0.1].nsp"))
    .await;
    // PlayOut's own copies in progress or set aside are never listed.
    put(fx
        .switch_dir()
        .join("Metroid Dread [Update v2.0.0].nsp.playout-old"))
    .await;
    let game = fx.rom("switch", "Metroid Dread.nsp").await;
    assert_eq!(
        sorted(&updates_dlc_of(&game, &fx.emu, &[]).await),
        strings(&["Metroid Dread [Update v2.1.0].nsp"])
    );
}

#[tokio::test]
async fn gives_an_entry_to_the_closest_name_only() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("Mario Kart 8 Deluxe Update.nsp")).await;
    let mk8 = fx.rom("switch", "Mario Kart 8.xci").await;
    let deluxe = fx.rom("switch", "Mario Kart 8 Deluxe.xci").await;
    assert_eq!(updates_dlc_of(&mk8, &fx.emu, &[deluxe.clone()]).await, []);
    assert_eq!(
        sorted(&updates_dlc_of(&deluxe, &fx.emu, &[mk8.clone()]).await),
        strings(&["Mario Kart 8 Deluxe Update.nsp"])
    );
    // Without Deluxe in the library it is still not Mario Kart 8's: names must match, not just begin alike.
    assert_eq!(updates_dlc_of(&mk8, &fx.emu, &[]).await, []);
}

#[tokio::test]
async fn never_claims_a_sequel_or_spin_off_that_is_not_in_the_library() {
    let fx = Fixture::new();
    put(fx
        .switch_dir()
        .join("DOOM Eternal [01001E400D9F8800][v2.0].nsp"))
    .await;
    put(fx.switch_dir().join("Halo 3 ODST [TU2].zip")).await;
    let doom = fx.rom("switch", "Doom.nsp").await;
    assert_eq!(updates_dlc_of(&doom, &fx.emu, &[]).await, []);
    let halo = fx.rom("switch", "Halo 3.xci").await;
    assert_eq!(updates_dlc_of(&halo, &fx.emu, &[]).await, []);
}

#[tokio::test]
async fn keeps_switch_games_whose_ids_share_their_first_12_digits_apart() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("Other [0100ABCD12342800].nsp")).await;
    put(fx.switch_dir().join("Mine [0100ABCD12341001].nsp")).await;
    let game = fx.rom("switch", "Mine [0100ABCD12340000].xci").await;
    assert_eq!(
        sorted(&updates_dlc_of(&game, &fx.emu, &[]).await),
        strings(&["Mine [0100ABCD12341001].nsp"])
    );
}

#[tokio::test]
async fn keeps_numbered_games_apart() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("Halo 3 [Update v2].nsp")).await;
    put(fx.switch_dir().join("Halo 4 DLC.nsp")).await;
    let halo3 = fx.rom("switch", "Halo 3.xci").await;
    let halo4 = fx.rom("switch", "Halo 4.xci").await;
    assert_eq!(
        sorted(&updates_dlc_of(&halo3, &fx.emu, &[halo4.clone()]).await),
        strings(&["Halo 3 [Update v2].nsp"])
    );
    assert_eq!(
        sorted(&updates_dlc_of(&halo4, &fx.emu, &[halo3.clone()]).await),
        strings(&["Halo 4 DLC.nsp"])
    );
}

#[tokio::test]
async fn gives_a_tied_entry_to_nobody() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("Zelda [Update v1.6.0].nsp")).await;
    let a = fx.rom("switch", "Zelda.xci").await;
    let b = UpdatesDlcGame {
        id: "rom:zelda-2".to_string(),
        ..fx.rom("switch", "Zelda.nsp").await
    };
    assert_eq!(updates_dlc_of(&a, &fx.emu, &[b.clone()]).await, []);
    assert_eq!(updates_dlc_of(&b, &fx.emu, &[a.clone()]).await, []);
    // Another system's game is no rival.
    let other_system = UpdatesDlcGame {
        system_id: "xbox360".to_string(),
        ..b.clone()
    };
    assert_eq!(
        sorted(&updates_dlc_of(&a, &fx.emu, &[other_system]).await),
        strings(&["Zelda [Update v1.6.0].nsp"])
    );
}

#[tokio::test]
async fn matches_xbox_360_content_by_title_id_and_by_name() {
    let fx = Fixture::new();
    put_data(
        fx.xbox_dir()
            .join("4D5307E6")
            .join("000B0000")
            .join("TU.bin"),
        b"1234",
    )
    .await;
    put(fx
        .xbox_dir()
        .join("4D530877")
        .join("00000002")
        .join("DLC.bin"))
    .await;
    put(fx.xbox_dir().join("Gears of War DLC").join("map.bin")).await;
    // A bare number is not a title id: it is compared by name, and does not match.
    put(fx.xbox_dir().join("20240101").join("x.bin")).await;
    let halo = fx.rom("xbox360", "Halo 3 [4D5307E6].iso").await;
    let gears = fx.rom("xbox360", "Gears of War.iso").await;
    let items = updates_dlc_of(&halo, &fx.emu, &[gears.clone()]).await;
    assert_eq!(sorted(&items), strings(&["4D5307E6"]));
    assert_eq!(items[0].bytes, Some(4));
    assert_eq!(
        sorted(&updates_dlc_of(&gears, &fx.emu, &[halo.clone()]).await),
        strings(&["Gears of War DLC"])
    );
}

#[tokio::test]
async fn matches_nothing_for_a_name_too_short_to_tell_games_apart() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("AB Update.nsp")).await;
    put(fx.switch_dir().join("DLC.nsp")).await;
    let ab = fx.rom("switch", "AB.nsp").await;
    assert_eq!(updates_dlc_of(&ab, &fx.emu, &[]).await, []);
    let dlc = fx.rom("switch", "DLC.nsp").await;
    assert_eq!(updates_dlc_of(&dlc, &fx.emu, &[]).await, []);
}

// --- similar names (a host download sends these with the game) ---

#[tokio::test]
async fn matches_tears_of_the_kingdoms_update_by_id_or_by_its_title_whichever_of_the_games_names() {
    let fx = Fixture::new();
    put(fx
        .switch_dir()
        .join("The Legend of Zelda Tears of the Kingdom [Update] v1.2.1.nsp"))
    .await;
    put(fx.switch_dir().join("[0100F2C0115B6800][v1.2.1].nsp")).await;
    put(fx
        .switch_dir()
        .join("Tears of the Kingdom Update v1.2.1.nsp"))
    .await;
    put(fx
        .switch_dir()
        .join("Zelda - Tears of the Kingdom (US) NSP DLC.nsp"))
    .await;
    put(fx
        .switch_dir()
        .join("The Legend of Zelda Tears of the Kingdom US NSP Update.nsp"))
    .await;
    // An abbreviation is not the game's name.
    put(fx.switch_dir().join("Zelda TotK Update.nsp")).await;
    let want = sorted_strings(&[
        "The Legend of Zelda Tears of the Kingdom US NSP Update.nsp",
        "The Legend of Zelda Tears of the Kingdom [Update] v1.2.1.nsp",
        "Zelda - Tears of the Kingdom (US) NSP DLC.nsp",
        "[0100F2C0115B6800][v1.2.1].nsp",
        "Tears of the Kingdom Update v1.2.1.nsp",
    ]);
    let exact_only: Vec<String> = want
        .iter()
        .filter(|n| !n.starts_with("Tears") && !n.starts_with("Zelda -"))
        .cloned()
        .collect();
    assert_eq!(
        sorted_entries(&entries_for(&fx.totk().await, &fx.emu, &[]).await),
        want
    );
    // Without the card's subtitle, the shortened names are not the game's (a series name in front is not known).
    assert_eq!(
        sorted_entries(&entries_for(&fx.totk_as(Fixture::TOTK_ROM, &[]).await, &fx.emu, &[]).await),
        exact_only
    );
    // "Delete from this PC" takes the exact matches only.
    assert_eq!(
        sorted(&updates_dlc_of(&fx.totk().await, &fx.emu, &[]).await),
        exact_only
    );
    // A ROM named only by its id gets them through its card title.
    let by_title = fx
        .totk_as(
            "0100F2C0115B6000.xci",
            &[
                "The Legend of Zelda Tears of the Kingdom+",
                "The Legend of Zelda: Tears of the Kingdom",
            ],
        )
        .await;
    assert_eq!(
        sorted_entries(&entries_for(&by_title, &fx.emu, &[]).await),
        want
    );
    let short = fx
        .totk_as("TotK.xci", &["The Legend of Zelda: Tears of the Kingdom"])
        .await;
    let without_id: Vec<String> = want
        .iter()
        .filter(|n| n.as_str() != "[0100F2C0115B6800][v1.2.1].nsp")
        .cloned()
        .collect();
    assert_eq!(
        sorted_entries(&entries_for(&short, &fx.emu, &[]).await),
        without_id
    );
}

#[tokio::test]
async fn lets_the_title_id_decide_over_the_name() {
    let fx = Fixture::new();
    // The same name with another game's id (another region's) is not this game's.
    put(fx
        .switch_dir()
        .join("The Legend of Zelda Tears of the Kingdom [0100AAAA00000800].nsp"))
    .await;
    // An id of the game under any name is.
    put(fx
        .switch_dir()
        .join("Something else [0100F2C0115B6800].nsp"))
    .await;
    assert_eq!(
        sorted_entries(&entries_for(&fx.totk().await, &fx.emu, &[]).await),
        strings(&["Something else [0100F2C0115B6800].nsp"])
    );
}

#[tokio::test]
async fn never_mixes_breath_of_the_wild_and_tears_of_the_kingdom() {
    let fx = Fixture::new();
    put(fx
        .switch_dir()
        .join("Zelda Breath of the Wild [Update v1.6.0].nsp"))
    .await;
    put(fx.switch_dir().join("Breath of the Wild DLC.nsp")).await;
    put(fx.switch_dir().join("Tears of the Kingdom Update.nsp")).await;
    let t = fx
        .totk_as(
            "The Legend of Zelda Tears of the Kingdom.xci",
            &["The Legend of Zelda: Tears of the Kingdom"],
        )
        .await;
    let b = fx
        .totk_as(
            "The Legend of Zelda Breath of the Wild.xci",
            &["The Legend of Zelda: Breath of the Wild"],
        )
        .await;
    assert_eq!(
        sorted_entries(&entries_for(&t, &fx.emu, &[b.clone()]).await),
        strings(&["Tears of the Kingdom Update.nsp"])
    );
    assert_eq!(
        sorted_entries(&entries_for(&t, &fx.emu, &[]).await),
        strings(&["Tears of the Kingdom Update.nsp"])
    );
    assert_eq!(
        sorted_entries(&entries_for(&b, &fx.emu, &[t.clone()]).await),
        strings(&[
            "Breath of the Wild DLC.nsp",
            "Zelda Breath of the Wild [Update v1.6.0].nsp"
        ])
    );
}

#[tokio::test]
async fn keeps_sequels_spin_offs_and_editions_apart() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("Halo 3 ODST Update.nsp")).await;
    put(fx.switch_dir().join("DOOM Eternal Update.nsp")).await;
    put(fx.switch_dir().join("Mario Kart 8 Deluxe US Update.nsp")).await;
    put(fx.switch_dir().join("Super Mario Party Update.nsp")).await;
    for name in [
        "Halo 3.xci",
        "Doom.xci",
        "Mario Kart 8.xci",
        "Mario Party.xci",
    ] {
        let game = fx.rom("switch", name).await;
        assert_eq!(entries_for(&game, &fx.emu, &[]).await, [], "{name}");
    }
    // ...and the shorter name never claims the longer game's own update the other way round either.
    tokio::fs::remove_dir_all(fx.switch_dir())
        .await
        .expect("remove the Switch folder");
    put(fx.switch_dir().join("Halo 3 Update.nsp")).await;
    put(fx.switch_dir().join("Mario Party Update.nsp")).await;
    let odst = fx.rom("switch", "Halo 3 ODST.xci").await;
    assert_eq!(entries_for(&odst, &fx.emu, &[]).await, []);
    let party = fx.rom("switch", "Super Mario Party.xci").await;
    assert_eq!(entries_for(&party, &fx.emu, &[]).await, []);
}

#[tokio::test]
async fn gives_a_shortened_name_to_the_closest_game_of_the_library() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("Tears of the Kingdom Update.nsp")).await;
    let full = fx
        .rom("switch", "The Legend of Zelda Tears of the Kingdom.xci")
        .await;
    let exact = fx.rom("switch", "Tears of the Kingdom.nsp").await;
    assert_eq!(entries_for(&full, &fx.emu, &[exact.clone()]).await, []);
    assert_eq!(
        sorted_entries(&entries_for(&exact, &fx.emu, &[full.clone()]).await),
        strings(&["Tears of the Kingdom Update.nsp"])
    );
}

#[tokio::test]
async fn never_matches_a_bare_dlc_or_update_name() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("DLC.nsp")).await;
    put(fx.switch_dir().join("Update v1.2.1.nsp")).await;
    put(fx.switch_dir().join("US NSP.nsp")).await;
    assert_eq!(entries_for(&fx.totk().await, &fx.emu, &[]).await, []);
}

#[tokio::test]
async fn matches_xbox_360_folders_by_title_id_and_by_name_and_lists_nothing_for_ps3() {
    let fx = Fixture::new();
    put(fx
        .xbox_dir()
        .join("4D5307E6")
        .join("000B0000")
        .join("TU.bin"))
    .await;
    put(fx.xbox_dir().join("Halo 3 ODST").join("TU.bin")).await;
    let halo = fx.rom("xbox360", "Halo 3 [4D5307E6].iso").await;
    let entries = entries_for(&halo, &fx.emu, &[]).await;
    assert_eq!(
        entries,
        [UpdatesDlcEntry {
            path: fx.xbox_dir().join("4D5307E6"),
            name: "4D5307E6".to_string(),
            is_file: false
        }]
    );
    let ps3 = UpdatesDlcGame {
        id: "p".to_string(),
        system_id: "ps3".to_string(),
        rom_path: fx.roms.join("x"),
        ..Default::default()
    };
    assert_eq!(entries_for(&ps3, &fx.emu, &[]).await, []);
}

#[tokio::test]
async fn never_claims_a_game_whose_name_has_other_words_in_front() {
    let fx = Fixture::new();
    put(fx.xbox_dir().join("Super Street Fighter IV [TU1].bin")).await;
    put(fx.xbox_dir().join("Ultra Street Fighter IV TU")).await;
    put(fx
        .xbox_dir()
        .join("Lightning Returns Final Fantasy XIII [TU1]"))
    .await;
    put(fx.xbox_dir().join("Ultimate Marvel vs. Capcom 3 [TU2]")).await;
    for name in [
        "Street Fighter IV (USA).iso",
        "Final Fantasy XIII (USA).iso",
        "Marvel vs. Capcom 3 (USA).iso",
    ] {
        let game = fx.rom("xbox360", name).await;
        assert_eq!(entries_for(&game, &fx.emu, &[]).await, [], "{name}");
    }
}

#[tokio::test]
async fn sends_a_subtitle_match_but_never_deletes_it() {
    let fx = Fixture::new();
    put(fx.xbox_dir().join("Final Fantasy XIII [TU1]")).await;
    let lr = fx
        .rom(
            "xbox360",
            "Lightning Returns - Final Fantasy XIII (USA).iso",
        )
        .await;
    assert_eq!(
        sorted_entries(&entries_for(&lr, &fx.emu, &[]).await),
        strings(&["Final Fantasy XIII [TU1]"])
    );
    assert_eq!(updates_dlc_of(&lr, &fx.emu, &[]).await, []);
    // With Final Fantasy XIII in the library, it is that game's.
    let ff = fx.rom("xbox360", "Final Fantasy XIII (USA).iso").await;
    assert_eq!(entries_for(&lr, &fx.emu, &[ff.clone()]).await, []);
    assert_eq!(
        sorted(&updates_dlc_of(&ff, &fx.emu, &[lr.clone()]).await),
        strings(&["Final Fantasy XIII [TU1]"])
    );
}

#[tokio::test]
async fn reads_the_xbox_360_title_update_spellings() {
    let fx = Fixture::new();
    for n in [
        "Street Fighter IV TU2",
        "Street Fighter IV TU 2",
        "Street Fighter IV - Title Update 2",
        "Street Fighter IV [TU2]",
    ] {
        put(fx.xbox_dir().join(n).join("tu.bin")).await;
    }
    let sf = fx.rom("xbox360", "Street Fighter IV (USA).iso").await;
    assert_eq!(
        sorted_entries(&entries_for(&sf, &fx.emu, &[]).await),
        sorted_strings(&[
            "Street Fighter IV - Title Update 2",
            "Street Fighter IV TU 2",
            "Street Fighter IV TU2",
            "Street Fighter IV [TU2]"
        ])
    );
    assert_eq!(
        game_words("Dead Rising 2 TU3", false),
        ["dead", "rising", "2"]
    );
    assert_eq!(game_words("Halo 3 Update 2.nsp", true), ["halo", "3"]);
}

#[tokio::test]
async fn lets_the_names_decide_when_an_xbox_360_roms_8_digit_tag_is_not_the_updates_id() {
    let fx = Fixture::new();
    put(fx
        .xbox_dir()
        .join("Dead Rising 2 [TU3] [434307DE]")
        .join("tu.bin"))
    .await;
    put(fx
        .xbox_dir()
        .join("Dead Rising [TU1] [434307DE]")
        .join("tu.bin"))
    .await;
    // A CRC tag on the ROM looks like a title id.
    let dr2 = fx
        .rom("xbox360", "Dead Rising 2 (USA) [AB12CD34].iso")
        .await;
    assert_eq!(
        sorted_entries(&entries_for(&dr2, &fx.emu, &[]).await),
        strings(&["Dead Rising 2 [TU3] [434307DE]"])
    );
    // A bare title id folder goes with a game whose id is known (read from its image, or its folder's name).
    put(fx
        .xbox_dir()
        .join("4D5307E6")
        .join("000B0000")
        .join("TU.bin"))
    .await;
    let halo = UpdatesDlcGame {
        ids: Some(vec!["4d5307e6".to_string()]),
        ..fx.rom("xbox360", "Halo 3 (USA).iso").await
    };
    assert_eq!(
        sorted_entries(&entries_for(&halo, &fx.emu, &[]).await),
        strings(&["4D5307E6"])
    );
    let in_folder = fx
        .rom("xbox360", Path::new("4D5307E6").join("default.xex"))
        .await;
    assert_eq!(
        sorted_entries(&entries_for(&in_folder, &fx.emu, &[]).await),
        strings(&["4D5307E6"])
    );
}

#[tokio::test]
async fn takes_a_switch_title_id_from_the_roms_folder_name() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("0100F2C0115B6800.nsp")).await;
    let g = fx
        .rom(
            "switch",
            Path::new("TotK [0100F2C0115B6000]").join("game.xci"),
        )
        .await;
    assert_eq!(
        sorted_entries(&entries_for(&g, &fx.emu, &[]).await),
        strings(&["0100F2C0115B6800.nsp"])
    );
    let known = UpdatesDlcGame {
        ids: Some(vec!["0100F2C0115B6000".to_string()]),
        ..fx.rom("switch", "TotK.xci").await
    };
    assert_eq!(
        sorted_entries(&entries_for(&known, &fx.emu, &[]).await),
        strings(&["0100F2C0115B6800.nsp"])
    );
}

#[tokio::test]
async fn sends_a_dlc_named_after_the_game_with_its_own_name_after_it() {
    let fx = Fixture::new();
    put(fx
        .switch_dir()
        .join("Xenoblade Chronicles 3 Future Redeemed DLC.nsp"))
    .await;
    put(fx
        .switch_dir()
        .join("Mario Kart 8 Deluxe Booster Course Pass.nsp"))
    .await;
    let xc3 = fx.rom("switch", "Xenoblade Chronicles 3.xci").await;
    assert_eq!(
        sorted_entries(&entries_for(&xc3, &fx.emu, &[]).await),
        strings(&["Xenoblade Chronicles 3 Future Redeemed DLC.nsp"])
    );
    assert_eq!(updates_dlc_of(&xc3, &fx.emu, &[]).await, []);
    // The standalone game in the library keeps it.
    let fr = fx
        .rom("switch", "Xenoblade Chronicles 3 Future Redeemed.xci")
        .await;
    assert_eq!(entries_for(&xc3, &fx.emu, &[fr.clone()]).await, []);
    // Without "DLC" the words after the name are another game's.
    let deluxe = fx.rom("switch", "Mario Kart 8 Deluxe.xci").await;
    assert_eq!(entries_for(&deluxe, &fx.emu, &[]).await, []);
}

#[tokio::test]
async fn gives_an_update_to_every_copy_of_one_game_same_title_id_to_send_and_to_none_to_delete() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("TotK [0100F2C0115B6800][v1.2.1].nsp")).await;
    let a = fx.rom("switch", "Zelda [0100F2C0115B6000].xci").await;
    let b = fx
        .rom(
            "switch",
            Path::new("Super XCI").join("Zelda [0100F2C0115B6000][v1.2.1].xci"),
        )
        .await;
    assert_eq!(
        sorted_entries(&entries_for(&a, &fx.emu, &[b.clone()]).await),
        strings(&["TotK [0100F2C0115B6800][v1.2.1].nsp"])
    );
    assert_eq!(
        sorted_entries(&entries_for(&b, &fx.emu, &[a.clone()]).await),
        strings(&["TotK [0100F2C0115B6800][v1.2.1].nsp"])
    );
    assert_eq!(updates_dlc_of(&a, &fx.emu, &[b.clone()]).await, []);
    assert_eq!(
        sorted(&updates_dlc_of(&a, &fx.emu, &[]).await),
        strings(&["TotK [0100F2C0115B6800][v1.2.1].nsp"])
    );
}

#[tokio::test]
async fn looks_into_organizing_subfolders_never_into_another_games_folder() {
    let fx = Fixture::new();
    put(fx
        .switch_dir()
        .join("Updates")
        .join("Zelda [0100F2C0115B6800].nsp"))
    .await;
    put(fx
        .switch_dir()
        .join("Non Super XCI Switch")
        .join("Part 1")
        .join("TotK [0100F2C0115B6800].nsp"))
    .await;
    put(fx
        .switch_dir()
        .join("DLC")
        .join("Metroid Dread")
        .join("Zelda [0100F2C0115B6800].nsp"))
    .await;
    put(fx
        .switch_dir()
        .join("a")
        .join("b")
        .join("c")
        .join("d")
        .join("Zelda [0100F2C0115B6800].nsp"))
    .await;
    let z = fx.rom("switch", "Zelda [0100F2C0115B6000].xci").await;
    let metroid = fx.rom("switch", "Metroid Dread.xci").await;
    let entries = entries_for(&z, &fx.emu, &[metroid.clone()]).await;
    let mut names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
    names.sort();
    assert_eq!(
        names,
        strings(&[
            "Non Super XCI Switch/Part 1/TotK [0100F2C0115B6800].nsp",
            "Updates/Zelda [0100F2C0115B6800].nsp"
        ])
    );
    let mut expected_path = fx.switch_dir();
    for segment in entries[0].name.split('/') {
        expected_path.push(segment);
    }
    assert_eq!(entries[0].path, expected_path);
    let files = updates_dlc_files(&z, &fx.emu, &[metroid.clone()], None, None).await;
    let mut paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
    paths.sort();
    assert_eq!(
        paths,
        strings(&[
            "Switch/Non Super XCI Switch/Part 1/TotK [0100F2C0115B6800].nsp",
            "Switch/Updates/Zelda [0100F2C0115B6800].nsp"
        ])
    );
}

#[tokio::test]
async fn leaves_out_a_whole_entry_that_has_too_many_files_and_says_so() {
    let fx = Fixture::new();
    put(fx.switch_dir().join("Zelda [0100F2C0115B6800].nsp")).await;
    for n in ["1", "2", "3"] {
        put(fx.switch_dir().join("Zelda DLC").join(format!("{n}.bin"))).await;
    }
    let z = fx.rom("switch", "Zelda.xci").await;
    let warnings: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let warn = |m: &str| warnings.lock().expect("warnings").push(m.to_string());
    let files = updates_dlc_files(&z, &fx.emu, &[], Some(&warn), Some(2)).await;
    assert_eq!(
        files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
        strings(&["Switch/Zelda [0100F2C0115B6800].nsp"])
    );
    let warnings = warnings.lock().expect("warnings");
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("Switch/Zelda DLC"));
}

#[tokio::test]
async fn lists_nothing_for_other_systems_or_a_missing_folder() {
    let fx = Fixture::new();
    let metroid = fx.rom("switch", "Metroid Dread.nsp").await;
    assert_eq!(updates_dlc_of(&metroid, &fx.emu, &[]).await, []);
    let psx = fx.rom("psx", "Metroid Dread.cue").await;
    assert_eq!(updates_dlc_of(&psx, &fx.emu, &[]).await, []);
}

/// Not in the TS tests: the modification time sent is Node's `Math.floor(mtimeMs)`, to the last 100 ns tick.
#[tokio::test]
async fn sends_the_modification_time_node_gives() {
    let fx = Fixture::new();
    let path = put(fx.switch_dir().join("Zelda Update.nsp")).await;
    let z = fx.rom("switch", "Zelda.xci").await;
    // (seconds, nanoseconds, Math.floor(seconds * 1000 + nanoseconds / 1e6))
    for (secs, nanos, want) in [
        (1_700_000_000, 123_000_000, 1_700_000_000_123_i64),
        (1_653_980_419, 566_999_800, 1_653_980_419_566),
        (1_640_015_506, 278_999_900, 1_640_015_506_279),
    ] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open")
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::new(secs, nanos))
            .expect("set the time");
        let files = updates_dlc_files(&z, &fx.emu, &[], None, None).await;
        assert_eq!(files.iter().map(|f| f.mtime_ms).collect::<Vec<_>>(), [want]);
    }
}

#[tokio::test]
async fn ps3_a_game_installed_there_is_not_an_update_of_itself_nor_of_another() {
    let fx = Fixture::new();
    let dev0 = ps3_dev0_dir(&fx.emu);
    hdd(&dev0).await;
    let folder = dev0.join("game").join("BLUS30443");
    let installed = UpdatesDlcGame {
        id: "rom:installed".to_string(),
        system_id: "ps3".to_string(),
        rom_path: folder,
        titles: None,
        ids: None,
    };
    put_data(installed.rom_path.join("PARAM.SFO"), b"no serial in it").await;
    let items = updates_dlc_of(&installed, &fx.emu, &[]).await;
    assert_eq!(
        sorted(&items),
        strings(&["BLUS30443DATA", "blus30443GAMEDATA"])
    );
}
