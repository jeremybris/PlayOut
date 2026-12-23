use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use indexmap::IndexMap;
use md5::Md5;
use parking_lot::Mutex;
use playout_shared::recomp::{
    GameFileAccepts, GameFileHash, GameFileHashAlgo, GameFileHow, GameFileNeed, GameFileNeedKind,
    GameFileSource, GameFileState, GameFileVerified, InstalledRecomp, RecompGameFileChoice,
};
use playout_shared::types::Game;
use regex::Regex;
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use super::gamefiles::{
    apply_copies, auto_pick, drop_missing_paths, game_file_states, library_files_for,
    merge_profile_needs, prepare_launch, read_developer_profile, verify_game_file,
    DeveloperProfileStart, DigestCache, LaunchCopy, VerifyResult,
};
use crate::logger::Logger;
use crate::util::fs::StatsExt;

fn need(over: impl FnOnce(&mut GameFileNeed)) -> GameFileNeed {
    let mut n = GameFileNeed {
        id: "game".to_string(),
        label: "Your ROM".to_string(),
        description: "The USA N64 ROM".to_string(),
        kind: GameFileNeedKind::Game,
        how: GameFileHow::Flag,
        accepts: GameFileAccepts::File,
        formats: vec![".z64".to_string()],
        folder: None,
        file_name: None,
        into_folder: None,
        flag: None,
        env: None,
        optional: false,
        hashes: vec![],
        region: None,
        serial: None,
    };
    over(&mut n);
    n
}

fn state(over: impl FnOnce(&mut GameFileState)) -> GameFileState {
    let mut s = GameFileState {
        need: need(|_| {}),
        path: None,
        source: None,
        verified: None,
        ready: false,
    };
    over(&mut s);
    s
}

fn with_id(id: &str) -> GameFileState {
    state(|s| s.need.id = id.to_string())
}

fn tmp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-gamefiles-")
        .tempdir()
        .unwrap()
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn library_choice(path: &str) -> RecompGameFileChoice {
    RecompGameFileChoice {
        path: path.to_string(),
        source: GameFileSource::Library,
    }
}

fn hash(algo: GameFileHashAlgo, value: &str) -> GameFileHash {
    GameFileHash {
        algo,
        value: value.to_string(),
    }
}

fn game(over: Value) -> Game {
    let mut game = json!({
        "id": "x:y",
        "source": "rom",
        "externalId": "y",
        "platformId": "n64",
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
        "launch": { "kind": "exec", "file": "x.exe", "args": [] },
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
            game.insert(key, value);
        }
    }
    serde_json::from_value(game).expect("a valid game")
}

/// An installed recompilation with these game-file choices.
fn installed(game_files: Value) -> InstalledRecomp {
    serde_json::from_value(json!({
        "id": "github:a/b",
        "dir": "C:\\Recomps\\Zelda",
        "tag": "v1",
        "asset": "b.zip",
        "downloadBytes": 0,
        "diskBytes": null,
        "sha256": "",
        "verified": "unverified",
        "exe": null,
        "installedAt": "2026-01-01T00:00:00.000Z",
        "updatedAt": "2026-01-01T00:00:00.000Z",
        "releaseFiles": [],
        "autoUpdate": false,
        "gameFiles": game_files,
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

// --- library_files_for ---

#[test]
fn lists_the_rom_of_an_emulated_game_once() {
    let rom = "D:\\Roms\\n64\\Zelda (USA).z64";
    assert_eq!(
        library_files_for(&game(json!({
            "source": "rom",
            "romPath": rom,
            "installDir": "D:\\Roms\\n64",
            "launch": { "kind": "emulator", "systemId": "n64", "romPath": rom.to_uppercase() }
        }))),
        vec![rom.to_string()]
    );
}

#[test]
fn lists_the_install_folder_of_a_pc_game() {
    assert_eq!(
        library_files_for(&game(json!({
            "source": "gog",
            "installDir": "C:\\GOG Games\\Diablo",
            "launch": { "kind": "exec", "file": "x.exe", "args": [] }
        }))),
        vec!["C:\\GOG Games\\Diablo".to_string()]
    );
}

// --- auto_pick ---

const ROM: &str = "D:\\Roms\\mm.z64";

#[test]
fn picks_a_library_file_with_an_accepted_extension_for_game_needs_only() {
    let states = [
        with_id("game"),
        state(|s| {
            s.need.id = "bios".to_string();
            s.need.kind = GameFileNeedKind::Bios;
            s.need.formats = vec![];
        }),
        state(|s| {
            s.need.id = "iso".to_string();
            s.need.formats = vec![".iso".to_string()];
        }),
    ];
    assert_eq!(
        auto_pick(&states, &strings(&[ROM])),
        IndexMap::from([("game".to_string(), library_choice(ROM))])
    );
}

#[test]
fn accepts_any_file_when_no_formats_are_listed_folders_only_for_folder_needs() {
    let folder = "C:\\Games\\Diablo 1.09";
    assert_eq!(
        auto_pick(
            &[state(|s| s.need.formats = vec![])],
            &strings(&[folder, ROM])
        ),
        IndexMap::from([("game".to_string(), library_choice(ROM))])
    );
    assert_eq!(
        auto_pick(
            &[state(|s| {
                s.need.accepts = GameFileAccepts::Folder;
                s.need.formats = vec![];
            })],
            &strings(&[ROM, folder])
        ),
        IndexMap::from([("game".to_string(), library_choice(folder))])
    );
    assert_eq!(
        auto_pick(
            &[state(|s| {
                s.need.accepts = GameFileAccepts::Either;
                s.need.formats = vec![".iso".to_string()];
            })],
            &strings(&[ROM, folder])
        ),
        IndexMap::from([("game".to_string(), library_choice(folder))])
    );
}

#[test]
fn leaves_needs_that_already_have_a_path_and_never_gives_one_file_to_two_needs() {
    let states = [
        state(|s| {
            s.need.id = "a".to_string();
            s.path = Some("E:\\other.z64".to_string());
            s.source = Some(GameFileSource::Picked);
        }),
        with_id("b"),
        with_id("c"),
    ];
    assert_eq!(
        auto_pick(&states, &strings(&[ROM])),
        IndexMap::from([("b".to_string(), library_choice(ROM))])
    );
    assert_eq!(
        auto_pick(
            &[
                state(|s| {
                    s.need.id = "x".to_string();
                    s.path = Some(ROM.to_string());
                    s.source = Some(GameFileSource::Picked);
                }),
                with_id("y")
            ],
            &strings(&[ROM])
        ),
        IndexMap::new()
    );
}

// --- game_file_states ---

fn verified_of(pairs: &[(&str, VerifyResult)]) -> HashMap<String, VerifyResult> {
    pairs.iter().map(|(p, v)| (p.to_string(), *v)).collect()
}

#[test]
fn uses_the_stored_pick_else_the_library_and_works_out_readiness() {
    let entry = vec![
        need(|n| n.id = "game".to_string()),
        need(|n| {
            n.id = "dlc".to_string();
            n.kind = GameFileNeedKind::Dlc;
            n.optional = true;
        }),
        need(|n| {
            n.id = "self".to_string();
            n.how = GameFileHow::Self_;
        }),
        need(|n| {
            n.id = "none".to_string();
            n.how = GameFileHow::None;
        }),
    ];
    let s = game_file_states(
        &entry,
        None,
        &strings(&[ROM]),
        &verified_of(&[(ROM, GameFileVerified::Match)]),
    );
    assert_eq!(
        s.iter().map(|x| x.need.id.as_str()).collect::<Vec<_>>(),
        vec!["game", "dlc", "self"]
    );
    assert_eq!(s[0].path.as_deref(), Some(ROM));
    assert_eq!(s[0].source, Some(GameFileSource::Library));
    assert_eq!(s[0].verified, Some(GameFileVerified::Match));
    assert!(s[0].ready);
    assert_eq!(s[1].path, None);
    assert!(s[1].ready);
    assert_eq!(s[2].path, None);
    assert!(s[2].ready);

    let picked = game_file_states(
        &entry,
        Some(&installed(
            json!({ "game": { "path": "E:\\mine.z64", "source": "picked" } }),
        )),
        &strings(&[ROM]),
        &HashMap::new(),
    );
    assert_eq!(picked[0].path.as_deref(), Some("E:\\mine.z64"));
    assert_eq!(picked[0].source, Some(GameFileSource::Picked));
    assert_eq!(picked[0].verified, None);
    assert!(picked[0].ready);
}

#[test]
fn does_not_trust_a_library_file_known_to_be_the_wrong_dump_but_respects_an_explicit_pick() {
    let entry = vec![need(|_| {})];
    let mismatch = verified_of(&[(ROM, GameFileVerified::Mismatch)]);
    let first = &game_file_states(&entry, None, &strings(&[ROM]), &mismatch)[0];
    assert_eq!(first.path.as_deref(), Some(ROM));
    assert_eq!(first.verified, Some(GameFileVerified::Mismatch));
    assert!(!first.ready);
    let picked = installed(json!({ "game": { "path": ROM, "source": "picked" } }));
    assert!(game_file_states(&entry, Some(&picked), &[], &mismatch)[0].ready);
}

#[test]
fn is_not_ready_without_a_file() {
    let first = &game_file_states(&vec![need(|_| {})], None, &[], &HashMap::new())[0];
    assert_eq!(first.path, None);
    assert!(!first.ready);
}

// --- drop_missing_paths ---

#[tokio::test]
async fn clears_paths_that_are_gone_or_of_the_wrong_type() {
    let tmp = tmp_dir();
    let dir = tmp.path();
    let file = text(dir.join("a.z64"));
    std::fs::write(&file, "x").unwrap();
    let out = drop_missing_paths(&[
        state(|s| {
            s.need.id = "ok".to_string();
            s.path = Some(file.clone());
            s.source = Some(GameFileSource::Picked);
            s.ready = true;
        }),
        state(|s| {
            s.need.id = "gone".to_string();
            s.path = Some(text(dir.join("nope.z64")));
            s.source = Some(GameFileSource::Picked);
            s.ready = true;
        }),
        state(|s| {
            s.need.id = "dir".to_string();
            s.path = Some(text(dir));
            s.source = Some(GameFileSource::Library);
            s.ready = true;
        }),
        state(|s| {
            s.need.id = "opt".to_string();
            s.need.optional = true;
            s.path = Some(text(dir.join("nope")));
            s.ready = true;
        }),
    ])
    .await;
    assert_eq!(
        out.iter()
            .map(|s| (s.need.id.as_str(), s.path.clone(), s.ready))
            .collect::<Vec<_>>(),
        vec![
            ("ok", Some(file.clone()), true),
            ("gone", None, false),
            ("dir", None, false),
            ("opt", None, true)
        ]
    );
}

// --- verify_game_file ---

struct Sample {
    data: Vec<u8>,
    sha1: String,
    md5: String,
    sha256: String,
}

fn sample() -> Sample {
    let data = "The Legend of Zelda: Majora's Mask"
        .repeat(50000)
        .into_bytes();
    Sample {
        sha1: hex::encode(Sha1::digest(&data)),
        md5: hex::encode(Md5::digest(&data)),
        sha256: hex::encode(Sha256::digest(&data)),
        data,
    }
}

#[tokio::test]
async fn matches_any_known_hash_by_any_algorithm_including_crc32() {
    let tmp = tmp_dir();
    let d = sample();
    let file = text(tmp.path().join("mm.z64"));
    std::fs::write(&file, &d.data).unwrap();
    let crc_file = text(tmp.path().join("check.bin"));
    std::fs::write(&crc_file, "123456789").unwrap();

    assert_eq!(
        verify_game_file(
            &file,
            &vec![hash(GameFileHashAlgo::Sha1, &d.sha1.to_uppercase())],
            None
        )
        .await,
        GameFileVerified::Match
    );
    assert_eq!(
        verify_game_file(&file, &vec![hash(GameFileHashAlgo::Md5, &d.md5)], None).await,
        GameFileVerified::Match
    );
    assert_eq!(
        verify_game_file(
            &file,
            &vec![
                hash(GameFileHashAlgo::Sha256, &"0".repeat(64)),
                hash(GameFileHashAlgo::Sha256, &d.sha256)
            ],
            None
        )
        .await,
        GameFileVerified::Match
    );
    // The standard CRC-32 check value of "123456789".
    assert_eq!(
        verify_game_file(
            &crc_file,
            &vec![hash(GameFileHashAlgo::Crc32, "CBF43926")],
            None
        )
        .await,
        GameFileVerified::Match
    );
    assert_eq!(
        verify_game_file(
            &file,
            &vec![hash(GameFileHashAlgo::Sha1, &"f".repeat(40))],
            None
        )
        .await,
        GameFileVerified::Mismatch
    );
}

#[tokio::test]
async fn is_unverified_without_hashes_for_folders_and_for_missing_files() {
    let tmp = tmp_dir();
    let d = sample();
    let file = text(tmp.path().join("a.bin"));
    std::fs::write(&file, "x").unwrap();
    assert_eq!(
        verify_game_file(&file, &Vec::<GameFileHash>::new(), None).await,
        GameFileVerified::Unverified
    );
    assert_eq!(
        verify_game_file(
            &text(tmp.path()),
            &vec![hash(GameFileHashAlgo::Md5, &d.md5)],
            None
        )
        .await,
        GameFileVerified::Unverified
    );
    assert_eq!(
        verify_game_file(
            &text(tmp.path().join("nope")),
            &vec![hash(GameFileHashAlgo::Md5, &d.md5)],
            None
        )
        .await,
        GameFileVerified::Unverified
    );
}

#[tokio::test]
async fn reuses_cached_digests_until_the_file_changes() {
    let tmp = tmp_dir();
    let d = sample();
    let file = text(tmp.path().join("mm.z64"));
    std::fs::write(&file, &d.data).unwrap();
    let cache: Mutex<DigestCache> = Mutex::new(DigestCache::new());
    let sha1 = vec![hash(GameFileHashAlgo::Sha1, &d.sha1)];
    let md5 = vec![hash(GameFileHashAlgo::Md5, &d.md5)];
    assert_eq!(
        verify_game_file(&file, &sha1, Some(&cache)).await,
        GameFileVerified::Match
    );
    let key = cache.lock().keys().next().cloned().unwrap();
    // Poison the cache: a cached digest is trusted while size and mtime are the same.
    cache.lock().insert(
        key.clone(),
        IndexMap::from([(GameFileHashAlgo::Sha1, "f".repeat(40))]),
    );
    assert_eq!(
        verify_game_file(&file, &sha1, Some(&cache)).await,
        GameFileVerified::Mismatch
    );
    // A new algorithm is computed and added to the same record.
    assert_eq!(
        verify_game_file(&file, &md5, Some(&cache)).await,
        GameFileVerified::Match
    );
    assert_eq!(
        cache
            .lock()
            .get(&key)
            .and_then(|known| known.get(&GameFileHashAlgo::Md5).cloned()),
        Some(d.md5.clone())
    );

    let mut longer = d.data.clone();
    longer.push(b'!');
    std::fs::write(&file, &longer).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_millis(10000))
        .unwrap();
    assert_eq!(
        verify_game_file(&file, &sha1, Some(&cache)).await,
        GameFileVerified::Mismatch
    );
    assert_eq!(cache.lock().len(), 2);
}

// --- prepare_launch ---
// The install is a Windows path (a drive letter, backslashes): where a file goes in it is worked out as Windows
// does.

const INSTALL_DIR: &str = "C:\\Recomps\\Zelda";
const ENTRY_ID: &str = "github:zelda64recomp/zelda64recomp";

fn in_install(parts: &[&str]) -> String {
    let mut path = PathBuf::from(INSTALL_DIR);
    for part in parts {
        path.push(part);
    }
    text(path)
}

fn copy(from: &str, to: String) -> LaunchCopy {
    LaunchCopy {
        from: from.to_string(),
        to,
    }
}

/// A ready 'folder' need copied into `folder`.
fn folder_state(id: &str, folder: &str, path: &str) -> GameFileState {
    state(|s| {
        s.need.id = id.to_string();
        s.need.how = GameFileHow::Folder;
        s.need.folder = Some(folder.to_string());
        s.path = Some(path.to_string());
        s.ready = true;
    })
}

#[test]
fn passes_flags_bare_arguments_equals_flags_and_environment_variables() {
    let flag_state = |id: &str, flag: &str, path: &str| {
        state(|s| {
            s.need.id = id.to_string();
            s.need.how = GameFileHow::Flag;
            s.need.flag = Some(flag.to_string());
            s.path = Some(path.to_string());
            s.ready = true;
        })
    };
    let p = prepare_launch(
        ENTRY_ID,
        INSTALL_DIR,
        &[
            flag_state("a", "--rom", "D:\\a.z64"),
            flag_state("b", "", "D:\\b.iso"),
            flag_state("c", "--game=", "D:\\c"),
            state(|s| {
                s.need.id = "d".to_string();
                s.need.how = GameFileHow::Env;
                s.need.env = Some("GAME_ISO".to_string());
                s.path = Some("D:\\d.iso".to_string());
                s.ready = true;
            }),
        ],
    );
    assert_eq!(
        p.args,
        strings(&["--rom", "D:\\a.z64", "D:\\b.iso", "--game=D:\\c"])
    );
    assert_eq!(
        p.env,
        IndexMap::from([("GAME_ISO".to_string(), "D:\\d.iso".to_string())])
    );
    assert_eq!(p.copies, Vec::<LaunchCopy>::new());
    assert_eq!(p.missing, Vec::<GameFileState>::new());
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn copies_folder_needs_into_the_install_and_never_outside_it() {
    let own = in_install(&["assets", "baserom.z64"]);
    let p = prepare_launch(
        ENTRY_ID,
        INSTALL_DIR,
        &[
            state(|s| {
                *s = folder_state("a", "assets", "D:\\x.z64");
                s.need.file_name = Some("baserom.z64".to_string());
            }),
            folder_state("b", "roms", "D:\\y.z64"),
            folder_state("c", "..\\..\\Windows", "D:\\evil.z64"),
            state(|s| {
                *s = folder_state("d", "assets", &own);
                s.need.file_name = Some("baserom.z64".to_string());
            }),
        ],
    );
    assert_eq!(
        p.copies,
        vec![
            copy("D:\\x.z64", in_install(&["assets", "baserom.z64"])),
            copy("D:\\y.z64", in_install(&["roms", "y.z64"]))
        ]
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn never_copies_a_picked_folder_that_holds_the_target_the_install_or_a_folder_above_it() {
    let p = prepare_launch(
        ENTRY_ID,
        INSTALL_DIR,
        &[
            folder_state("a", "Game Files", INSTALL_DIR),
            folder_state("b", "Game Files", "C:\\Recomps"),
            folder_state("c", "update", "D:\\Update"),
        ],
    );
    assert_eq!(
        p.copies,
        vec![copy("D:\\Update", in_install(&["update", "Update"]))]
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn puts_a_picked_folders_files_straight_into_the_folder_when_the_catalog_says_so() {
    let into = |id: &str, folder: &str, path: &str| {
        state(|s| {
            *s = folder_state(id, folder, path);
            s.need.accepts = GameFileAccepts::Folder;
            s.need.into_folder = Some(true);
        })
    };
    let p = prepare_launch(
        ENTRY_ID,
        INSTALL_DIR,
        &[
            into("a", "game", "D:\\Skate3"),
            into("b", ".", "D:\\Disc"),
            into("c", "..", "D:\\Evil"),
        ],
    );
    assert_eq!(
        p.copies,
        vec![
            copy("D:\\Skate3", in_install(&["game"])),
            copy("D:\\Disc", text(crate::util::paths::resolve(INSTALL_DIR)))
        ]
    );
}

#[test]
fn lists_required_needs_that_are_not_ready_self_and_optional_needs_never_block() {
    let missing = state(|s| {
        s.need.id = "game".to_string();
        s.ready = false;
    });
    let p = prepare_launch(
        ENTRY_ID,
        INSTALL_DIR,
        &[
            missing.clone(),
            state(|s| {
                s.need.id = "self".to_string();
                s.need.how = GameFileHow::Self_;
                s.ready = true;
            }),
            state(|s| {
                s.need.id = "opt".to_string();
                s.need.optional = true;
                s.ready = true;
            }),
        ],
    );
    assert_eq!(p.missing, vec![missing]);
    assert_eq!(p.args, Vec::<String>::new());
}

// --- apply_copies ---

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn places_files_and_folders_and_skips_targets_that_are_already_the_same() {
    let tmp = tmp_dir();
    let dir = tmp.path();
    let log = Logger::silent();
    let src = dir.join("src.z64");
    std::fs::write(&src, "rom-data").unwrap();
    let folder = dir.join("update");
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    std::fs::write(folder.join("sub").join("patch.bin"), "patch").unwrap();
    let install = dir.join("install");
    let to = install.join("assets").join("baserom.z64");
    let one = vec![copy(&text(&src), text(&to))];

    apply_copies(
        &[
            copy(&text(&src), text(&to)),
            copy(&text(&folder), text(install.join("update").join("update"))),
        ],
        &log,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&to).unwrap(), "rom-data");
    assert_eq!(
        std::fs::read_to_string(
            install
                .join("update")
                .join("update")
                .join("sub")
                .join("patch.bin")
        )
        .unwrap(),
        "patch"
    );
    let (a, b) = (
        std::fs::metadata(&src).unwrap(),
        std::fs::metadata(&to).unwrap(),
    );
    assert!((a.mtime_ms() - b.mtime_ms()).abs() < 2000.0);

    // Same size and time: left alone (no rewrite).
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let before = std::fs::metadata(&to).unwrap().ino();
        apply_copies(&one, &log).await.unwrap();
        assert_eq!(std::fs::metadata(&to).unwrap().ino(), before);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Windows gives no file number here: the target is held open without leave to delete or replace it, so a
        // rewrite would fail.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1)
            .open(&to)
            .unwrap();
        apply_copies(&one, &log).await.unwrap();
        drop(held);
    }
    #[cfg(not(any(unix, windows)))]
    apply_copies(&one, &log).await.unwrap();

    // A different file at the target is replaced.
    std::fs::remove_file(&to).unwrap();
    std::fs::write(&to, "old").unwrap();
    apply_copies(&one, &log).await.unwrap();
    assert_eq!(std::fs::read_to_string(&to).unwrap(), "rom-data");
    assert_eq!(
        names_in(&install.join("assets")),
        vec!["baserom.z64".to_string()]
    );
}

#[tokio::test]
async fn refuses_to_copy_a_folder_into_itself_instead_of_recursing_without_end() {
    let tmp = tmp_dir();
    let install = tmp.path().join("install");
    std::fs::create_dir_all(&install).unwrap();
    std::fs::write(install.join("game.exe"), "exe").unwrap();
    let err = apply_copies(
        &[copy(
            &text(&install),
            text(install.join("Game Files").join("install")),
        )],
        &Logger::silent(),
    )
    .await
    .expect_err("a folder is never copied into itself");
    assert!(err.to_string().contains("holds"), "{err}");
    assert_eq!(names_in(&install), vec!["game.exe".to_string()]);
}

#[tokio::test]
async fn throws_when_the_source_is_missing() {
    let tmp = tmp_dir();
    assert!(apply_copies(
        &[copy(
            &text(tmp.path().join("nope")),
            text(tmp.path().join("x"))
        )],
        &Logger::silent()
    )
    .await
    .is_err());
}

// --- read_developer_profile ---

fn write_profile(profile: &Value, at: &Path) {
    std::fs::create_dir_all(at).unwrap();
    std::fs::write(
        at.join("recomplauncher.json"),
        serde_json::to_string(profile).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn returns_null_without_a_profile_for_broken_json_and_other_formats() {
    let tmp = tmp_dir();
    let dir = tmp.path();
    assert_eq!(read_developer_profile(dir).await, None);
    std::fs::write(dir.join("recomplauncher.json"), "{ nope").unwrap();
    assert_eq!(read_developer_profile(dir).await, None);
    write_profile(&json!({ "format": 2 }), dir);
    assert_eq!(read_developer_profile(dir).await, None);
}

#[tokio::test]
async fn reads_a_disc_image_game_passed_with_a_flag_streetball_style() {
    let tmp = tmp_dir();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("bin")).unwrap();
    std::fs::write(dir.join("bin").join("street-game.exe"), "").unwrap();
    write_profile(
        &json!({
            "format": 1,
            "repo": "someone/streetball",
            "game": {
                "kind": "iso",
                "label": "Your disc image (.iso) of the USA release, serial SLUS-20651.",
                "check": { "iso9660": "SLUS_206.51", "ids": ["SLUS-20651"] },
                "dumps": [{ "name": "Street (USA).iso", "crc32": "ABCDEF01" }]
            },
            "start": {
                "program": ["bin/street-game.exe", "street-game.exe", "bin/street-game"],
                "args": ["--iso", "{game}", "--from_launcher", "--data={documents}/Street"]
            },
            "folders": { "saves": [{ "path": "{documents}/Streetball Revival" }] },
            "settings": [{ "id": "x", "label": "X", "choices": [{ "label": "a" }, { "label": "b" }] }]
        }),
        dir,
    );
    let p = read_developer_profile(dir).await.expect("a profile");
    assert_eq!(
        p.needs,
        vec![GameFileNeed {
            id: "game".to_string(),
            label: "Your game".to_string(),
            description: "Your disc image (.iso) of the USA release, serial SLUS-20651."
                .to_string(),
            kind: GameFileNeedKind::Game,
            how: GameFileHow::Flag,
            flag: Some("--iso".to_string()),
            accepts: GameFileAccepts::File,
            formats: vec![".iso".to_string()],
            optional: false,
            hashes: vec![hash(GameFileHashAlgo::Crc32, "abcdef01")],
            serial: Some("SLUS-20651".to_string()),
            folder: None,
            file_name: None,
            into_folder: None,
            env: None,
            region: None,
        }]
    );
    let start = p.start.expect("a start");
    assert_eq!(start.program.as_deref(), Some("bin/street-game.exe"));
    let args = start.args.expect("arguments");
    assert_eq!(args[0], "--from_launcher");
    assert!(
        Regex::new(r"^--data=.*Documents[\\/]Street$")
            .unwrap()
            .is_match(&args[1]),
        "{}",
        args[1]
    );
    assert_eq!(p.saves, strings(&["{documents}/Streetball Revival"]));
}

#[tokio::test]
async fn reads_a_game_the_recomp_finds_itself_its_update_folder_and_conditional_save_places() {
    let tmp = tmp_dir();
    let dir = tmp.path();
    std::fs::write(dir.join("portable.txt"), "").unwrap();
    write_profile(
        &json!({
            "format": 1,
            "game": {
                "kind": "iso_or_folder",
                "label": "Your copy: the .iso or the folder with default.xex.",
                "check": { "file": "default.xex" },
                "update": {
                    "into": "update",
                    "label": "Your title update.",
                    "accepts": "folder",
                    "optional": true
                }
            },
            "start": { "program": ["fifawc14.exe"], "args": ["--from_launcher"] },
            "saves": ["{local}/Game/saves", "{install}/settings.toml"],
            "folders": {
                "saves": [
                    { "path": "{install}/saves", "if": "{install}/portable.txt" },
                    { "path": "{documents}/2014 FIFA" }
                ]
            }
        }),
        dir,
    );
    let p = read_developer_profile(dir).await.expect("a profile");
    assert_eq!(
        p.needs
            .iter()
            .map(|n| (
                n.id.as_str(),
                n.how,
                n.accepts,
                n.optional,
                n.folder.as_deref()
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                "game",
                GameFileHow::Self_,
                GameFileAccepts::Either,
                false,
                None
            ),
            (
                "update",
                GameFileHow::Folder,
                GameFileAccepts::Folder,
                true,
                Some("update")
            )
        ]
    );
    assert_eq!(
        p.start,
        Some(DeveloperProfileStart {
            program: Some("fifawc14.exe".to_string()),
            args: Some(strings(&["--from_launcher"])),
            env: Some(IndexMap::new()),
        })
    );
    assert_eq!(
        p.saves,
        strings(&[
            "{local}/Game/saves",
            "{install}/settings.toml",
            "{install}/saves"
        ])
    );
}

#[tokio::test]
async fn reads_named_inputs_discs_with_equals_flags_optional_dlc_env_destinations_skipping_dlss() {
    let tmp = tmp_dir();
    let dir = tmp.path();
    write_profile(
        &json!({
            "format": 1,
            "inputs": [
                {
                    "id": "disc1",
                    "label": "Disc 1",
                    "role": "disc",
                    "formats": [{ "type": "file", "extensions": ["ISO", "chd"] }]
                },
                {
                    "id": "disc2",
                    "label": "Disc 2",
                    "role": "disc",
                    "formats": [{ "type": "file", "extensions": ["iso"] }, { "type": "folder" }]
                },
                {
                    "id": "dlc1",
                    "label": "DLC pack 1",
                    "role": "dlc",
                    "optional": true,
                    "formats": [{ "type": "file" }]
                },
                { "id": "keys", "label": "prod.keys", "role": "key", "shared": "switch.prod-keys" },
                {
                    "id": "rom",
                    "label": "Base ROM",
                    "formats": [{ "type": "file", "extensions": ["z64"] }],
                    "destination": "assets/baserom.z64"
                },
                {
                    "id": "dlss",
                    "label": "DLSS",
                    "role": "runtime",
                    "shared": "nvidia.dlss",
                    "optional": true
                },
                { "id": "bad id!", "label": "skipped", "formats": [{ "type": "file" }] }
            ],
            "start": {
                "program": ["game.exe"],
                "args": [
                    "--disc1={input:disc1}",
                    "{input:disc2}",
                    "--dlss={input:dlss}",
                    "--rom",
                    "{input:rom}",
                    "-v"
                ],
                "env": { "GAME_KEYS": "{input:keys}", "PATH": "{input:dlc1}", "MODE": "x" }
            }
        }),
        &dir.join("bin"),
    );
    let p = read_developer_profile(dir).await.expect("a profile");
    assert_eq!(
        p.needs.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
        vec!["disc1", "disc2", "dlc1", "keys", "rom"]
    );
    let by_id = |id: &str| p.needs.iter().find(|n| n.id == id).unwrap();
    let disc1 = by_id("disc1");
    assert_eq!(disc1.kind, GameFileNeedKind::Game);
    assert_eq!(disc1.how, GameFileHow::Flag);
    assert_eq!(disc1.flag.as_deref(), Some("--disc1="));
    assert_eq!(disc1.accepts, GameFileAccepts::File);
    assert_eq!(disc1.formats, strings(&[".iso", ".chd"]));
    let disc2 = by_id("disc2");
    assert_eq!(disc2.how, GameFileHow::Flag);
    assert_eq!(disc2.flag.as_deref(), Some(""));
    assert_eq!(disc2.accepts, GameFileAccepts::Either);
    assert_eq!(disc2.formats, strings(&[".iso"]));
    // PATH is a reserved variable: the DLC is left to the recomp.
    let dlc1 = by_id("dlc1");
    assert_eq!(dlc1.kind, GameFileNeedKind::Dlc);
    assert_eq!(dlc1.how, GameFileHow::Self_);
    assert!(dlc1.optional);
    assert_eq!(dlc1.formats, Vec::<String>::new());
    let keys = by_id("keys");
    assert_eq!(keys.kind, GameFileNeedKind::Other);
    assert_eq!(keys.how, GameFileHow::Env);
    assert_eq!(keys.env.as_deref(), Some("GAME_KEYS"));
    assert!(!keys.optional);
    let rom = by_id("rom");
    assert_eq!(rom.how, GameFileHow::Folder);
    assert_eq!(rom.folder.as_deref(), Some("assets"));
    assert_eq!(rom.file_name.as_deref(), Some("baserom.z64"));
    let start = p.start.clone().expect("a start");
    assert_eq!(
        start.args,
        Some(vec![
            "--rom".to_string(),
            text(dir.join("assets").join("baserom.z64")),
            "-v".to_string()
        ])
    );
    assert_eq!(
        start.env,
        Some(IndexMap::from([("MODE".to_string(), "x".to_string())]))
    );
    assert_eq!(start.program.as_deref(), Some("game.exe"));
}

#[tokio::test]
async fn refuses_unsafe_destinations() {
    let tmp = tmp_dir();
    let dir = tmp.path();
    write_profile(
        &json!({
            "format": 1,
            "inputs": [{
                "id": "a",
                "label": "A",
                "formats": [{ "type": "file" }],
                "destination": "../outside.bin"
            }],
            "start": { "program": ["g.exe"], "args": ["--a", "{input:a}"] }
        }),
        dir,
    );
    let p = read_developer_profile(dir).await.expect("a profile");
    assert_eq!(p.needs[0].how, GameFileHow::Flag);
    assert_eq!(p.needs[0].flag.as_deref(), Some("--a"));
    assert_eq!(p.needs[0].folder, None);
}

// --- merge_profile_needs ---

#[test]
fn lets_the_profile_win_and_keeps_the_catalog_dumps_on_the_game_need() {
    let catalog = vec![need(|n| {
        n.hashes = vec![hash(GameFileHashAlgo::Sha1, "abc")];
        n.region = Some("USA".to_string());
        n.serial = Some("NZSE".to_string());
        n.formats = strings(&[".z64", ".n64"]);
    })];
    let profile = vec![
        need(|n| {
            n.how = GameFileHow::Self_;
            n.formats = vec![];
            n.hashes = vec![];
        }),
        need(|n| {
            n.id = "dlc".to_string();
            n.kind = GameFileNeedKind::Dlc;
        }),
    ];
    let merged = merge_profile_needs(&catalog, &profile);
    assert_eq!(merged[0].how, GameFileHow::Self_);
    assert_eq!(merged[0].hashes, vec![hash(GameFileHashAlgo::Sha1, "abc")]);
    assert_eq!(merged[0].region.as_deref(), Some("USA"));
    assert_eq!(merged[0].serial.as_deref(), Some("NZSE"));
    assert_eq!(merged[0].formats, strings(&[".z64", ".n64"]));
    assert_eq!(merged[1], profile[1]);
    assert_eq!(merge_profile_needs(&catalog, &[]), catalog);
}
