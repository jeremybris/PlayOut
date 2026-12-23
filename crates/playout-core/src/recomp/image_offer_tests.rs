use playout_shared::recomp::{
    GameFileAccepts, GameFileHow, GameFileNeed, GameFileNeedKind, GameFileState, InstalledRecomp,
    RecompExeIdentified, RecompExeIdentifiedBy, STARTS_BEFORE_IMAGE_ASK,
};
use playout_shared::types::Game;
use regex::Regex;
use serde_json::{json, Value};

use super::image_offer::{
    count_start, folder_offer_key, has_disc_image, image_offer_key, image_stays, is_disc_image,
    note_player_exe, reads_image_at_start, unpacked_folder_use, ImageStays, RecompDiskUse,
};

fn rec() -> InstalledRecomp {
    serde_json::from_value(json!({
        "id": "github:a/b",
        "dir": "C:\\R\\b",
        "tag": "v1",
        "asset": "b.zip",
        "downloadBytes": 0,
        "diskBytes": null,
        "sha256": "",
        "verified": "unverified",
        "exe": "Game.exe",
        "installedAt": "2026-01-01T00:00:00.000Z",
        "updatedAt": "2026-01-01T00:00:00.000Z",
        "releaseFiles": [],
        "autoUpdate": false,
        "gameFiles": {},
        "savePaths": [],
        "saveSource": null,
        "cloud": {
            "enabled": true,
            "syncedHash": null,
            "localHash": null,
            "syncedAt": null,
            "pending": false,
            "error": null,
            "conflict": null
        },
        "prevTag": null
    }))
    .expect("a valid installed recompilation")
}

fn state(over: impl FnOnce(&mut GameFileState)) -> GameFileState {
    let mut s = GameFileState {
        need: GameFileNeed {
            id: "game".to_string(),
            label: "Game".to_string(),
            description: String::new(),
            kind: GameFileNeedKind::Game,
            how: GameFileHow::Flag,
            accepts: GameFileAccepts::File,
            formats: vec![],
            folder: None,
            file_name: None,
            into_folder: None,
            flag: None,
            env: None,
            optional: false,
            hashes: vec![],
            region: None,
            serial: None,
        },
        path: None,
        source: None,
        verified: None,
        ready: true,
    };
    over(&mut s);
    s
}

/// A state with `how` and `path`.
fn with(how: GameFileHow, path: Option<&str>) -> GameFileState {
    state(|s| {
        s.need.how = how;
        s.path = path.map(str::to_string);
    })
}

/// A library game; a `null` in `over` takes the field away.
fn game(over: Value) -> Game {
    let mut game = json!({
        "id": "rom:xbox360:x",
        "source": "rom",
        "externalId": "xbox360/Burnout Revenge (USA).iso",
        "platformId": "xbox360",
        "title": "Burnout Revenge",
        "sortTitle": "burnout revenge",
        "installed": true,
        "romPath": "D:\\ROMs\\xbox360\\Burnout Revenge (USA).iso",
        "launch": {
            "kind": "emulator",
            "systemId": "xbox360",
            "romPath": "D:\\ROMs\\xbox360\\Burnout Revenge (USA).iso"
        },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let (Value::Object(game), Value::Object(over)) = (&mut game, over) {
        for (key, value) in over {
            if value.is_null() {
                game.remove(&key);
            } else {
                game.insert(key, value);
            }
        }
    }
    serde_json::from_value(game).expect("a valid game")
}

fn remote() -> Value {
    json!({
        "hostId": "h",
        "hostName": "Host",
        "hostGameId": "rom:xbox360:x",
        "streamable": true,
        "downloadable": true
    })
}

fn identified(exe: &str, by: RecompExeIdentifiedBy, starts: u32) -> Option<RecompExeIdentified> {
    Some(RecompExeIdentified {
        exe: exe.to_string(),
        by,
        starts,
    })
}

fn matches(text: Option<String>, pattern: &str) -> bool {
    text.is_some_and(|t| Regex::new(pattern).unwrap().is_match(&t))
}

// --- image offer: what is a disc image ---

#[test]
fn knows_disc_images_and_sheets_not_cartridges() {
    for p in [
        "a.iso", "b.CHD", "c.cue", "d.rvz", "e.m3u", "f.xiso", "g.cso",
    ] {
        assert!(is_disc_image(p), "{p}");
    }
    for p in ["a.z64", "b.sfc", "c.md", "eboot.bin", "d.nsp"] {
        assert!(!is_disc_image(p), "{p}");
    }
}

#[test]
fn asks_only_about_a_local_installed_rom_card_with_its_image_still_there() {
    assert!(has_disc_image(&game(json!({}))));
    assert!(!has_disc_image(&game(json!({ "remote": remote() }))));
    assert!(!has_disc_image(&game(json!({ "id": "remote:h:rom:x" }))));
    assert!(!has_disc_image(&game(json!({ "installed": false }))));
    assert!(!has_disc_image(&game(json!({ "source": "steam" }))));
    assert!(!has_disc_image(&game(
        json!({ "romPath": "D:\\ROMs\\n64\\mm.z64" })
    )));
    assert!(!has_disc_image(&game(json!({
        "romPath": null,
        "romRemoved": { "at": "", "recompId": "x", "romPath": "a.iso" }
    }))));
}

#[test]
fn keys_one_question_per_recompilation_and_image_whatever_the_case_and_slashes() {
    assert_eq!(
        image_offer_key("github:a/b", "D:/ROMs/Game.ISO"),
        image_offer_key("github:a/b", "d:\\roms\\game.iso")
    );
    assert_ne!(
        image_offer_key("github:a/b", "x.iso"),
        image_offer_key("github:a/c", "x.iso")
    );
}

// --- image offer: needs that read the image at every start ---

const ISO: &str = "D:\\ROMs\\game.iso";

#[test]
fn a_flag_an_environment_variable_or_a_copy_into_the_folder_reads_it_the_recomp_asking_itself_does_not(
) {
    assert!(reads_image_at_start(
        &[with(GameFileHow::Flag, Some(ISO))],
        &[ISO]
    ));
    assert!(reads_image_at_start(
        &[state(|s| {
            s.need.how = GameFileHow::Env;
            s.need.env = Some("GAME".to_string());
            s.path = Some(ISO.to_string());
        })],
        &[ISO]
    ));
    assert!(reads_image_at_start(
        &[state(|s| {
            s.need.how = GameFileHow::Folder;
            s.need.folder = Some("game".to_string());
            s.path = Some(ISO.to_string());
        })],
        &[ISO]
    ));
    assert!(!reads_image_at_start(
        &[with(GameFileHow::Self_, Some(ISO))],
        &[ISO]
    ));
    assert!(!reads_image_at_start(
        &[with(GameFileHow::Flag, None)],
        &[ISO]
    ));
    assert!(!reads_image_at_start(
        &[with(GameFileHow::Flag, Some("D:\\other.iso"))],
        &[ISO]
    ));
}

#[test]
fn any_file_of_the_set_counts_a_cue_track() {
    let cue = "D:\\ROMs\\game.cue";
    let bin = "D:\\ROMs\\game (Track 1).bin";
    assert!(reads_image_at_start(
        &[with(GameFileHow::Flag, Some(bin.to_uppercase().as_str()))],
        &[cue, bin]
    ));
}

#[test]
fn a_folder_holding_the_image_counts_a_need_that_takes_a_folder_a_folder_beside_it_does_not() {
    let iso = "D:\\ROMs\\xbox360\\Game\\Game.iso";
    assert!(reads_image_at_start(
        &[state(|s| {
            s.need.how = GameFileHow::Flag;
            s.need.accepts = GameFileAccepts::Either;
            s.path = Some("D:\\ROMs\\xbox360\\Game\\".to_string());
        })],
        &[iso]
    ));
    assert!(reads_image_at_start(
        &[state(|s| {
            s.need.how = GameFileHow::Folder;
            s.need.accepts = GameFileAccepts::Folder;
            s.path = Some("d:/roms/xbox360".to_string());
        })],
        &[iso]
    ));
    assert!(!reads_image_at_start(
        &[state(|s| {
            s.need.how = GameFileHow::Flag;
            s.need.accepts = GameFileAccepts::Folder;
            s.path = Some("D:\\ROMs\\xbox360\\Gam".to_string());
        })],
        &[iso]
    ));
}

#[test]
fn the_image_stays_while_a_game_file_the_recompilation_needs_is_not_chosen() {
    assert_eq!(
        image_stays(&[with(GameFileHow::Flag, Some(ISO))], &[ISO]),
        Some(ImageStays::Reads)
    );
    assert_eq!(
        image_stays(
            &[state(|s| {
                s.need.how = GameFileHow::Flag;
                s.path = None;
                s.ready = false;
            })],
            &[ISO]
        ),
        Some(ImageStays::NotReady)
    );
    assert_eq!(ImageStays::Reads.as_str(), "reads");
    assert_eq!(ImageStays::NotReady.as_str(), "not-ready");
    assert_eq!(
        image_stays(
            &[state(|s| {
                s.need.how = GameFileHow::Flag;
                s.path = None;
                s.need.optional = true;
                s.ready = true;
            })],
            &[ISO]
        ),
        None
    );
    assert_eq!(
        image_stays(&[with(GameFileHow::Flag, Some("D:\\own.z64"))], &[ISO]),
        None
    );
}

// --- image offer: when to ask ---

#[test]
fn asks_at_the_third_successful_start_of_playouts_own_pick_not_at_the_first_or_second() {
    let mut r = rec();
    assert!(!count_start(&mut r, "C:\\R\\b\\Game.exe", false));
    assert_eq!(
        r.exe_identified,
        identified("c:\\r\\b\\game.exe", RecompExeIdentifiedBy::Auto, 1)
    );
    assert!(!count_start(&mut r, "C:\\R\\b\\Game.exe", false));
    assert_eq!(r.exe_identified.as_ref().map(|e| e.starts), Some(2));
    assert!(count_start(&mut r, "C:\\R\\b\\Game.exe", false));
    assert_eq!(r.exe_identified.as_ref().map(|e| e.starts), Some(3));
    assert_eq!(STARTS_BEFORE_IMAGE_ASK, 3);
}

#[test]
fn starts_counting_again_when_the_program_changes() {
    let mut r = rec();
    count_start(&mut r, "C:\\R\\b\\Game.exe", false);
    count_start(&mut r, "C:\\R\\b\\Game.exe", false);
    assert!(!count_start(&mut r, "C:\\R\\b\\Other.exe", false));
    let cur = r.exe_identified.clone().unwrap();
    assert_eq!(cur.exe, "c:\\r\\b\\other.exe");
    assert_eq!(cur.starts, 1);
    assert!(!count_start(&mut r, "C:\\R\\b\\Other.exe", false));
    assert!(count_start(&mut r, "C:\\R\\b\\Other.exe", false));
}

#[test]
fn a_program_the_player_picked_or_confirmed_asks_at_its_third_start_not_at_the_pick_or_the_first_two(
) {
    let mut r = rec();
    note_player_exe(&mut r, "C:\\R\\b\\Game.exe");
    assert_eq!(
        r.exe_identified,
        identified("c:\\r\\b\\game.exe", RecompExeIdentifiedBy::Player, 0)
    );
    // Confirmed by the player (Automatic): its starts count like any other (the question itself is asked once, by key).
    assert!(!count_start(&mut r, "C:\\R\\b\\Game.exe", false));
    assert!(!count_start(&mut r, "C:\\R\\b\\Game.exe", false));
    assert!(count_start(&mut r, "C:\\R\\b\\Game.exe", false));
    let cur = r.exe_identified.clone().unwrap();
    assert_eq!(cur.by, RecompExeIdentifiedBy::Player);
    assert_eq!(cur.starts, 3);
    // Chosen at start (Program, UP's prompt) without an earlier record.
    let mut old = rec();
    assert!(!count_start(
        &mut old,
        "D:\\Games\\Burnout\\Burnout.exe",
        true
    ));
    let cur = old.exe_identified.clone().unwrap();
    assert_eq!(cur.by, RecompExeIdentifiedBy::Player);
    assert_eq!(cur.starts, 1);
    assert!(!count_start(
        &mut old,
        "D:\\Games\\Burnout\\Burnout.exe",
        true
    ));
    assert!(count_start(
        &mut old,
        "D:\\Games\\Burnout\\Burnout.exe",
        true
    ));
}

#[test]
fn picking_the_program_playout_was_already_counting_keeps_its_starts() {
    let mut r = rec();
    count_start(&mut r, "C:\\R\\b\\Game.exe", false);
    count_start(&mut r, "C:\\R\\b\\Game.exe", false);
    note_player_exe(&mut r, "c:/r/b/game.exe");
    assert_eq!(
        r.exe_identified,
        identified("c:\\r\\b\\game.exe", RecompExeIdentifiedBy::Player, 2)
    );
    assert!(count_start(&mut r, "C:\\R\\b\\Game.exe", false));
}

#[test]
fn picking_a_different_program_starts_the_count_again() {
    let mut r = rec();
    count_start(&mut r, "C:\\R\\b\\Game.exe", false);
    count_start(&mut r, "C:\\R\\b\\Game.exe", false);
    note_player_exe(&mut r, "C:\\R\\b\\Other.exe");
    assert_eq!(
        r.exe_identified,
        identified("c:\\r\\b\\other.exe", RecompExeIdentifiedBy::Player, 0)
    );
    assert!(!count_start(&mut r, "C:\\R\\b\\Other.exe", true));
}

#[test]
fn a_player_confirmed_program_that_is_replaced_by_another_automatically_counts_from_one() {
    let mut r = rec();
    note_player_exe(&mut r, "C:\\R\\b\\Game.exe");
    assert!(!count_start(&mut r, "C:\\R\\b\\New.exe", false));
    let cur = r.exe_identified.clone().unwrap();
    assert_eq!(cur.by, RecompExeIdentifiedBy::Auto);
    assert_eq!(cur.starts, 1);
}

// --- unpacked_folder_use ---
// The paths are Windows paths (drive letters, backslashes): the folder above one is found as Windows finds it.

const FOLDER: &str = "C:\\Users\\me\\Games\\Burnout Revenge\\game";

fn disk_use(over: impl FnOnce(&mut RecompDiskUse)) -> RecompDiskUse {
    let mut u = RecompDiskUse {
        program: Some("D:\\BR\\bin\\burnout.exe".to_string()),
        cwd: Some("D:\\BR\\bin".to_string()),
        install_dirs: vec![
            "C:\\PlayOut\\Recompilations\\Xerenge".to_string(),
            "C:\\PlayOut\\Recompilations".to_string(),
        ],
        game_files: vec![],
    };
    over(&mut u);
    u
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn lets_the_folder_go_when_the_game_is_installed_elsewhere_and_uses_nothing_in_or_around_it() {
    assert_eq!(unpacked_folder_use(FOLDER, &disk_use(|_| {})), None);
}

#[test]
fn keeps_it_while_the_program_is_not_identified() {
    assert!(matches(
        unpacked_folder_use(FOLDER, &disk_use(|u| u.program = None)),
        "not identified"
    ));
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn keeps_it_when_the_game_is_installed_around_it_xerenges_install_bin_reads_install_game() {
    let install = "C:\\Users\\me\\Games\\Burnout Revenge";
    assert!(matches(
        unpacked_folder_use(
            FOLDER,
            &disk_use(|u| {
                u.program = Some(format!("{install}\\bin\\burnout.exe"));
                u.cwd = Some(format!("{install}\\bin"));
            })
        ),
        "installed around it"
    ));
    assert!(matches(
        unpacked_folder_use(
            FOLDER,
            &disk_use(|u| {
                u.program = Some(format!("{install}\\burnout.exe"));
                u.cwd = Some(install.to_string());
            })
        ),
        "installed around it"
    ));
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn keeps_it_when_the_program_is_inside_it_or_right_above_it() {
    assert!(matches(
        unpacked_folder_use(
            FOLDER,
            &disk_use(|u| u.program = Some(format!("{FOLDER}\\x\\game.exe")))
        ),
        "in it"
    ));
    assert!(matches(
        unpacked_folder_use(
            FOLDER,
            &disk_use(|u| {
                u.program = Some("C:\\Users\\me\\game.exe".to_string());
                u.cwd = Some("D:\\other".to_string());
            })
        ),
        "holds it"
    ));
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn keeps_it_when_the_start_folder_an_install_folder_or_a_game_file_is_in_or_around_it() {
    assert!(matches(
        unpacked_folder_use(
            FOLDER,
            &disk_use(|u| u.cwd = Some("C:\\Users\\me".to_string()))
        ),
        "started in"
    ));
    assert!(matches(
        unpacked_folder_use(
            FOLDER,
            &disk_use(|u| u.cwd = Some(format!("{FOLDER}\\sub")))
        ),
        "started in"
    ));
    assert!(matches(
        unpacked_folder_use(
            FOLDER,
            &disk_use(|u| u.install_dirs = vec![format!("{FOLDER}\\Xerenge")])
        ),
        "installed in or around"
    ));
    assert!(matches(
        unpacked_folder_use(
            FOLDER,
            &disk_use(|u| u.install_dirs = vec!["C:\\Users".to_string()])
        ),
        "installed in or around"
    ));
    assert!(matches(
        unpacked_folder_use(
            FOLDER,
            &disk_use(|u| u.game_files = vec![format!("{FOLDER}\\default.xex")])
        ),
        "game file"
    ));
}

#[test]
fn keys_a_folder_only_question_apart_from_an_image_question() {
    assert_eq!(
        folder_offer_key("github:shipa-2/xerenge", "C:\\Games\\BR\\game\\"),
        "github:shipa-2/xerenge|folder|c:\\games\\br\\game"
    );
}
