// Port of src/main/store/library-store.test.ts.
//
// The TS tests cast partial objects to Game; a Rust Game has every field, so `game_json` fills the ones a test does
// not name.

use std::fs;

use indexmap::IndexMap;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{Game, GameMetadataStatus, Platform, StoreSourceId};
use serde_json::{json, Value};

use super::library_store::{
    drop_stale_game_folder_sizes, migrate_ps4_eboot_titles, migrate_xbox_store_platform,
    migrate_xiso_titles, LibraryStore,
};

/// A whole game record as library.json holds it, with `overrides` laid over it (top-level keys).
pub(super) fn game_json(overrides: Value) -> Value {
    let mut game = json!({
        "id": "g",
        "source": "manual",
        "externalId": "g",
        "platformId": "pc",
        "title": "g",
        "sortTitle": "g",
        "installed": true,
        "launch": { "kind": "uri", "uri": "playout://test" },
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
    if let (Value::Object(game), Value::Object(overrides)) = (&mut game, overrides) {
        for (key, value) in overrides {
            game.insert(key, value);
        }
    }
    game
}

fn game_of(overrides: Value) -> Game {
    serde_json::from_value(game_json(overrides)).expect("a valid game")
}

/// Node's `path.join`: the platform's separator throughout.
fn join(parts: &[&str]) -> String {
    let joined = parts.join("/");
    if cfg!(windows) {
        joined.replace('/', "\\")
    } else {
        joined
    }
}

fn system_xbox() -> Platform {
    serde_json::from_value(json!({
        "id": "xbox", "name": "Microsoft Xbox", "kind": "system", "icon": "xbox", "sortOrder": 190
    }))
    .unwrap()
}

fn old_store_xbox_json() -> Value {
    json!({ "id": "xbox", "name": "Xbox", "kind": "store", "icon": "xbox", "sortOrder": 70 })
}

fn old_store_xbox() -> Platform {
    serde_json::from_value(old_store_xbox_json()).unwrap()
}

fn game(id: &str, source: &str, platform_id: &str) -> Game {
    game_of(json!({ "id": id, "source": source, "platformId": platform_id, "title": id }))
}

fn store_xbox() -> Platform {
    STORE_PLATFORMS[&StoreSourceId::Xbox].clone()
}

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(prefix).tempdir().unwrap()
}

// --- migrateXboxStorePlatform ---

#[test]
fn moves_the_xbox_apps_games_and_row_off_the_emulated_xboxs_id() {
    let mut games = IndexMap::from([
        ("a".to_string(), game("xbox:a", "xbox", "xbox")),
        ("r".to_string(), game("rom:xbox:1", "rom", "xbox")),
    ]);
    let mut platforms = IndexMap::from([("xbox".to_string(), old_store_xbox())]);
    migrate_xbox_store_platform(&mut games, &mut platforms);
    assert_ne!(store_xbox().id, "xbox");
    assert_eq!(games["a"].platform_id, store_xbox().id);
    assert_eq!(games["r"].platform_id, "xbox");
    assert!(!platforms.contains_key("xbox"));
    assert_eq!(platforms[&store_xbox().id], store_xbox());
}

#[test]
fn keeps_the_emulated_xboxs_row_and_adds_no_store_row_without_store_games() {
    let mut games = IndexMap::from([("r".to_string(), game("rom:xbox:1", "rom", "xbox"))]);
    let mut platforms = IndexMap::from([("xbox".to_string(), system_xbox())]);
    migrate_xbox_store_platform(&mut games, &mut platforms);
    assert_eq!(
        platforms,
        IndexMap::from([("xbox".to_string(), system_xbox())])
    );
    assert_eq!(games["r"].platform_id, "xbox");
}

// --- LibraryStore ---

#[tokio::test]
async fn migrates_a_saved_library_as_it_loads() {
    let dir = temp_dir("playout-library-store-");
    let file = dir.path().join("library.json");
    fs::write(
        &file,
        json!({
            "version": 1,
            "games": { "xbox:a": game_json(json!({
                "id": "xbox:a", "source": "xbox", "platformId": "xbox", "title": "xbox:a"
            })) },
            "platforms": { "xbox": old_store_xbox_json() },
            "sources": {}
        })
        .to_string(),
    )
    .unwrap();
    let store = LibraryStore::new(file);
    store.load().await.unwrap();
    assert_eq!(
        store.get_game("xbox:a").map(|g| g.platform_id),
        Some(store_xbox().id)
    );
    let ids: Vec<String> = store.platforms().into_iter().map(|p| p.id).collect();
    assert_eq!(ids, vec![store_xbox().id]);
}

// Port-only: the TypeScript store kept a record of any shape; a typed one must not lose a game over one field.
#[tokio::test]
async fn keeps_a_saved_game_whose_record_lacks_a_field_or_holds_one_it_cannot_read() {
    let dir = temp_dir("playout-library-store-");
    let file = dir.path().join("library.json");
    let load = |games: Value| {
        let text = json!({ "version": 1, "games": games, "platforms": {}, "sources": {} });
        fs::write(&file, text.to_string()).unwrap();
        LibraryStore::new(file.clone())
    };

    // Missing fields only: nothing is lost, so no backup.
    let store = load(
        json!({ "steam:620": { "id": "steam:620", "title": "The Portal", "playtimeMinutes": 12.5 } }),
    );
    store.load().await.unwrap();
    let game = store.get_game("steam:620").expect("the game loads");
    assert_eq!(game.source, playout_shared::types::SourceId::Steam);
    assert_eq!(game.external_id, "620");
    assert_eq!(game.sort_title, "portal");
    assert_eq!(game.playtime_minutes, 13);
    assert!(!dir.path().join("library.json.bak").exists());

    // A field that cannot be read goes alone, and the file is kept beside the store's.
    let store = load(json!({ "a": game_json(json!({
        "id": "a",
        "favorite": true,
        "playtimeMinutes": 90,
        "metadata": { "description": "Kept", "genres": 5 },
        "metadataStatus": "done",
        "installSize": "big"
    })) }));
    store.load().await.unwrap();
    let game = store.get_game("a").expect("the game loads");
    assert!(game.favorite);
    assert_eq!(game.playtime_minutes, 90);
    assert_eq!(
        serde_json::to_value(&game.metadata).unwrap(),
        json!({ "description": "Kept" })
    );
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert!(game.install_size.is_none());
    assert!(dir.path().join("library.json.bak").exists());
}

// --- migratePs4EbootTitles ---

fn ps4(overrides: Value) -> Game {
    let mut base = json!({
        "id": "rom:ps4:1",
        "source": "rom",
        "platformId": "ps4",
        "title": "eboot",
        "sortTitle": "eboot",
        "romPath": join(&["C:/ROMs", "ps4", "DRIVECLUB - [EU] [EN] [1.28]", "eboot.bin"]),
        "favorite": true,
        "playtimeMinutes": 90,
        "metadata": { "description": "Not this game" },
        "media": { "cover": "wrong.jpg" },
        "metadataStatus": "done",
        "user": {}
    });
    if let (Value::Object(base), Value::Object(overrides)) = (&mut base, overrides) {
        for (key, value) in overrides {
            base.insert(key, value);
        }
    }
    game_of(base)
}

#[test]
fn titles_an_old_eboot_record_from_its_folder_and_fetches_its_metadata_again() {
    let mut games = IndexMap::from([
        ("a".to_string(), ps4(json!({}))),
        (
            "b".to_string(),
            ps4(json!({ "id": "rom:ps4:2", "metadataStatus": "none", "metadata": {} })),
        ),
    ]);
    migrate_ps4_eboot_titles(&mut games);
    let a = &games["a"];
    assert_eq!(a.title, "DRIVECLUB");
    assert_eq!(a.sort_title, "driveclub");
    assert!(a.favorite);
    assert_eq!(a.playtime_minutes, 90);
    assert_eq!(serde_json::to_value(&a.metadata).unwrap(), json!({}));
    assert_eq!(serde_json::to_value(&a.media).unwrap(), json!({}));
    assert_eq!(a.metadata_status, GameMetadataStatus::Pending);
    let b = &games["b"];
    assert_eq!(b.title, "DRIVECLUB");
    assert_eq!(b.metadata_status, GameMetadataStatus::None);
}

#[test]
fn leaves_renamed_other_and_non_ps4_records_alone() {
    let renamed = ps4(json!({ "title": "My Driveclub" }));
    let other = ps4(json!({
        "romPath": join(&["C:/ROMs", "ps4", "Game", "sce_module", "libc.bin"]),
        "title": "libc"
    }));
    let psx = ps4(json!({ "platformId": "psx" }));
    let mut games = IndexMap::from([
        ("renamed".to_string(), renamed),
        ("other".to_string(), other),
        ("psx".to_string(), psx),
    ]);
    let before = games.clone();
    migrate_ps4_eboot_titles(&mut games);
    assert_eq!(games, before);
}

// --- migrateXisoTitles ---

fn xbox(overrides: Value) -> Game {
    let mut base = json!({
        "id": "rom:xbox:1",
        "source": "rom",
        "platformId": "xbox",
        "externalId": "xbox/007 - From Russia with Love (USA).xiso.iso",
        "romPath": join(&["C:/ROMs", "xbox", "007 - From Russia with Love (USA).xiso.iso"]),
        "title": "007 - From Russia with Love.xiso",
        "sortTitle": "007 from russia with love xiso",
        "favorite": true,
        "playtimeMinutes": 30,
        "metadata": { "description": "Bond." },
        "media": { "cover": "media://rom:xbox:1/cover.jpg" },
        "metadataStatus": "done",
        "user": {}
    });
    if let (Value::Object(base), Value::Object(overrides)) = (&mut base, overrides) {
        for (key, value) in overrides {
            base.insert(key, value);
        }
    }
    game_of(base)
}

#[test]
fn drops_xiso_from_rom_titles_keeping_found_metadata_and_art() {
    let mut games = IndexMap::from([("a".to_string(), xbox(json!({})))]);
    migrate_xiso_titles(&mut games);
    let a = &games["a"];
    assert_eq!(a.title, "007 - From Russia with Love");
    assert_eq!(a.sort_title, "007 from russia with love");
    assert!(a.favorite);
    assert_eq!(a.playtime_minutes, 30);
    assert_eq!(a.metadata.description.as_deref(), Some("Bond."));
    assert_eq!(
        a.media.cover.as_deref(),
        Some("media://rom:xbox:1/cover.jpg")
    );
    assert_eq!(a.metadata_status, GameMetadataStatus::Done);
}

#[test]
fn drops_xiso_from_an_xbox_360_game_too_any_rom_system() {
    let mut games = IndexMap::from([(
        "a".to_string(),
        xbox(json!({
            "id": "rom:xbox360:1",
            "platformId": "xbox360",
            "externalId": "xbox360/Halo 3 (USA).xiso.iso",
            "romPath": join(&["C:/ROMs", "xbox360", "Halo 3 (USA).xiso.iso"]),
            "title": "Halo 3.xiso",
            "sortTitle": "halo 3 xiso"
        })),
    )]);
    migrate_xiso_titles(&mut games);
    assert_eq!(games["a"].title, "Halo 3");
    assert_eq!(games["a"].sort_title, "halo 3");
}

#[test]
fn looks_a_game_up_again_when_nothing_was_found_under_the_xiso_title() {
    let mut games = IndexMap::from([
        (
            "failed".to_string(),
            xbox(json!({ "id": "f", "metadataStatus": "failed", "metadata": {}, "media": {} })),
        ),
        (
            "empty".to_string(),
            xbox(json!({ "id": "e", "title": "Halo.XISO", "metadata": {}, "media": {} })),
        ),
        (
            "none".to_string(),
            xbox(json!({ "id": "n", "metadataStatus": "none", "metadata": {}, "media": {} })),
        ),
    ]);
    migrate_xiso_titles(&mut games);
    assert_eq!(games["failed"].title, "007 - From Russia with Love");
    assert_eq!(games["failed"].metadata_status, GameMetadataStatus::Pending);
    assert_eq!(games["empty"].title, "Halo");
    assert_eq!(games["empty"].sort_title, "halo");
    assert_eq!(games["empty"].metadata_status, GameMetadataStatus::Pending);
    assert_eq!(games["none"].metadata_status, GameMetadataStatus::None);
}

#[test]
fn leaves_clean_titles_the_users_title_and_other_sources_alone() {
    let mut manual = xbox(json!({}));
    manual.source = playout_shared::types::SourceId::Manual;
    let mut games = IndexMap::from([
        (
            "clean".to_string(),
            xbox(json!({ "title": "007 - From Russia with Love", "sortTitle": "x" })),
        ),
        (
            "renamed".to_string(),
            xbox(json!({ "user": { "titleOverride": "Bond.xiso" }, "title": "Bond" })),
        ),
        ("manual".to_string(), manual),
    ]);
    let before = games.clone();
    migrate_xiso_titles(&mut games);
    assert_eq!(games, before);
}

#[tokio::test]
async fn runs_when_the_library_loads() {
    let dir = temp_dir("playout-xiso-");
    let file = dir.path().join("library.json");
    fs::write(
        &file,
        json!({ "version": 1, "games": { "a": xbox(json!({})) }, "platforms": {}, "sources": {} })
            .to_string(),
    )
    .unwrap();
    let store = LibraryStore::new(file);
    store.load().await.unwrap();
    assert_eq!(
        store.get_game("a").map(|g| g.title),
        Some("007 - From Russia with Love".to_string())
    );
}

// --- dropStaleGameFolderSizes ---

fn folder() -> String {
    join(&["C:/ROMs", "ps4", "GRAVITY RUSH 2 - [EU]"])
}

const AT: &str = "2026-11-01T00:00:00.000Z";

fn record(install_size: Value, overrides: Value) -> Game {
    let mut base = json!({
        "id": "rom:ps4:gr2",
        "source": "rom",
        "platformId": "ps4",
        "externalId": "ps4/GRAVITY RUSH 2 - [EU]/eboot.bin",
        "title": "Gravity Rush 2",
        "romPath": join(&[&folder(), "eboot.bin"]),
        "installed": true,
        "user": {},
        "extra": { "fileSize": 27_777_640, "gameFolder": folder() },
        "installSize": install_size
    });
    if let (Value::Object(base), Value::Object(overrides)) = (&mut base, overrides) {
        for (key, value) in overrides {
            base.insert(key, value);
        }
    }
    game_of(base)
}

fn stale_size() -> Value {
    json!({
        "bytes": 27_777_640,
        "how": "file",
        "path": join(&[&folder(), "eboot.bin"]),
        "measuredAt": AT
    })
}

#[test]
fn drops_a_ps4_games_size_measured_from_its_eboot_bin_keeping_one_of_its_folder() {
    let psx_rom = join(&["C:/ROMs", "psx", "Game", "eboot.bin"]);
    let mut games = IndexMap::from([
        ("stale".to_string(), record(stale_size(), json!({}))),
        (
            "whole".to_string(),
            record(
                json!({ "bytes": 12_000_000_000i64, "how": "folder", "path": folder(), "measuredAt": AT }),
                json!({}),
            ),
        ),
        (
            "psx".to_string(),
            record(
                json!({ "bytes": 500, "how": "file", "path": psx_rom, "measuredAt": AT }),
                json!({
                    "platformId": "psx",
                    "externalId": "psx/Game/eboot.bin",
                    "romPath": psx_rom,
                    "extra": {}
                }),
            ),
        ),
    ]);
    drop_stale_game_folder_sizes(&mut games);
    assert!(games["stale"].install_size.is_none());
    assert_eq!(
        games["whole"].install_size.as_ref().map(|size| size.bytes),
        Some(12_000_000_000)
    );
    assert_eq!(
        games["psx"].install_size.as_ref().map(|size| size.bytes),
        Some(500)
    );
}

#[tokio::test]
async fn happens_as_a_saved_library_loads() {
    let dir = temp_dir("playout-library-store-");
    let file = dir.path().join("library.json");
    let stale = record(stale_size(), json!({}));
    let mut games = serde_json::Map::new();
    games.insert(stale.id.clone(), serde_json::to_value(&stale).unwrap());
    fs::write(
        &file,
        json!({ "version": 1, "games": games, "platforms": {}, "sources": {} }).to_string(),
    )
    .unwrap();
    let store = LibraryStore::new(file);
    store.load().await.unwrap();
    assert!(store
        .get_game(&stale.id)
        .is_some_and(|game| game.install_size.is_none()));
}

// --- what a newer PlayOut wrote (port-only: the TypeScript store held the parsed JSON itself) ---

/// Write `library` to a file, load it, let `change` at the store and save it; what the file holds then.
async fn saved_again(
    dir: &tempfile::TempDir,
    library: &Value,
    change: impl FnOnce(&LibraryStore),
) -> Value {
    let file = dir.path().join("library.json");
    fs::write(&file, library.to_string()).unwrap();
    let store = LibraryStore::new(file.clone());
    store.load().await.unwrap();
    change(&store);
    // Something to save, whatever `change` did.
    store.transaction(|_| ());
    assert!(store.try_flush().await);
    serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap()
}

/// A library with fields this version does not know at every depth, and values it cannot read.
fn newer_library() -> Value {
    json!({
        "version": 1,
        "games": {
            "steam:620": game_json(json!({
                "id": "steam:620",
                "source": "steam",
                "externalId": "620",
                "rank": 7,
                "owned": null,
                "metadata": {
                    "description": "Long",
                    "difficulty": "nightmare",
                    "moods": ["Funny"],
                    "hltb": { "main": 8.5, "coop": 6 },
                    "reviewScore": { "source": "newsite", "score": 91 }
                },
                "media": { "cover": "c.jpg", "banner": "b.jpg" },
                "user": {
                    "notes": "Mine",
                    "launch": { "defaultId": "default", "monitor": 2 },
                    "metadataEdits": { "genres": ["Puzzle"], "mood": "Dark" },
                    "shelf": { "row": 1 }
                },
                "launchOptions": [
                    {
                        "id": "scan:1",
                        "name": "Editor",
                        "spec": { "kind": "exec", "file": "C:\\Games\\editor.exe", "args": [] },
                        "isPlay": false,
                        "source": "scan"
                    },
                    {
                        "id": "scan:2",
                        "name": "VR",
                        "spec": { "kind": "openxr", "app": "x" },
                        "isPlay": true,
                        "source": "scan"
                    }
                ],
                "installSize": { "bytes": 5, "how": "cloud", "measuredAt": AT }
            })),
            "itch:5": game_json(json!({
                "id": "itch:5",
                "source": "itch",
                "externalId": "5",
                "launch": { "kind": "itch", "game": 5 },
                "metadataStatus": "queued",
                "playtimeMinutes": 42
            })),
            "broken": "no record"
        },
        "platforms": {
            "steam": {
                "id": "steam", "name": "Steam", "kind": "store", "icon": "steam", "sortOrder": 10, "color": "#123"
            },
            "itch": { "id": "itch", "name": "itch.io", "kind": "market", "icon": "itch", "sortOrder": 99 }
        },
        "sources": {
            "steam": { "lastScanAt": AT, "cursor": "abc" },
            "itch": "later"
        }
    })
}

#[tokio::test]
async fn what_a_newer_version_wrote_is_still_there_after_a_load_and_a_save() {
    let dir = temp_dir("playout-newer-library-");
    let library = newer_library();
    let saved = saved_again(&dir, &library, |store| {
        // The games are usable here all the same.
        let portal = store.get_game("steam:620").expect("the game loads");
        assert_eq!(portal.metadata.difficulty, None);
        assert_eq!(
            portal.metadata.hltb.as_ref().and_then(|h| h.main),
            Some(8.5)
        );
        assert_eq!(portal.launch_options.as_ref().map(Vec::len), Some(1));
        let itch = store.get_game("itch:5").expect("the game loads");
        assert_eq!(itch.playtime_minutes, 42);
        assert_eq!(itch.source, playout_shared::types::SourceId::Manual);
        assert_eq!(store.games().len(), 2);
        assert_eq!(store.platforms().len(), 1);
    })
    .await;
    assert_eq!(saved, library);
    // And after another round; one backup of the file is enough, as nothing went.
    assert_eq!(saved_again(&dir, &saved, |_| ()).await, library);
    assert!(dir.path().join("library.json.bak").exists());
    assert!(!dir.path().join("library.json.bak.1").exists());
}

#[tokio::test]
async fn a_change_wins_over_what_was_kept_of_the_field_and_leaves_the_rest() {
    let dir = temp_dir("playout-newer-library-");
    let library = newer_library();
    let saved = saved_again(&dir, &library, |store| {
        store.patch("steam:620", |game| {
            game.favorite = true;
            game.install_size = None;
            game.metadata.hltb = Some(Default::default());
        });
        store.patch("itch:5", |game| {
            game.metadata_status = GameMetadataStatus::Done;
        });
        store.set_source_state(
            "steam",
            super::library_store::SourceStatePatch {
                last_scan_at: Some(None),
                error: Some(Some("offline".to_string())),
            },
        );
        store.set_platform(
            serde_json::from_value(json!({
                "id": "itch", "name": "itch.io", "kind": "store", "icon": "itch", "sortOrder": 80
            }))
            .unwrap(),
        );
    })
    .await;
    let mut expected = library;
    expected["games"]["steam:620"]["favorite"] = json!(true);
    expected["games"]["steam:620"]["metadata"]["hltb"] = json!({});
    expected["games"]["itch:5"]["metadataStatus"] = json!("done");
    expected["sources"]["steam"] = json!({ "error": "offline", "cursor": "abc" });
    expected["platforms"]["itch"] = json!({
        "id": "itch", "name": "itch.io", "kind": "store", "icon": "itch", "sortOrder": 80
    });
    // An install size of an unknown kind reads as none, so taking it away changes nothing.
    assert_eq!(saved, expected);
}

#[tokio::test]
async fn a_removed_game_takes_what_was_kept_of_it_along() {
    let dir = temp_dir("playout-newer-library-");
    let library = newer_library();
    let saved = saved_again(&dir, &library, |store| {
        let game = store.get_game("itch:5").expect("the game loads");
        assert!(store.remove("itch:5"));
        // The same id again is another record.
        store.upsert(game);
        store.transaction(|d| d.games.shift_remove("steam:620"));
    })
    .await;
    assert_eq!(saved["games"].get("steam:620"), None);
    assert_eq!(saved["games"]["itch:5"]["source"], "manual");
    assert_eq!(saved["games"]["broken"], "no record");
}

#[tokio::test]
async fn the_retired_fields_do_not_come_back_as_unknown_ones() {
    let dir = temp_dir("playout-newer-library-");
    let library = json!({
        "version": 1,
        "games": { "a": game_json(json!({
            "id": "a",
            "metadata": { "moby": { "score": 8 }, "igdbRating": { "score": 8 }, "coop": {}, "genres": ["RPG"] },
            "user": { "coop": { "players": 2 }, "notes": "Mine" }
        })) },
        "platforms": {},
        "sources": {}
    });
    let saved = saved_again(&dir, &library, |_| ()).await;
    assert_eq!(
        saved["games"]["a"]["metadata"],
        json!({ "genres": ["RPG"] })
    );
    assert_eq!(saved["games"]["a"]["user"], json!({ "notes": "Mine" }));
}

#[tokio::test]
async fn a_dropped_eboot_title_drops_what_was_kept_of_its_metadata() {
    let dir = temp_dir("playout-newer-library-");
    let mut game = serde_json::to_value(ps4(json!({}))).unwrap();
    game["rank"] = json!(7);
    game["metadata"]["reviewScore"] = json!({ "source": "newsite", "score": 91 });
    game["media"]["cover"] = json!(5);
    let library = json!({
        "version": 1, "games": { "rom:ps4:1": game }, "platforms": {}, "sources": {}
    });
    let saved = saved_again(&dir, &library, |_| ()).await;
    let game = &saved["games"]["rom:ps4:1"];
    assert_eq!(game["title"], "DRIVECLUB");
    assert_eq!(game["metadata"], json!({}));
    assert_eq!(game["media"], json!({}));
    assert_eq!(game["rank"], 7);
}

#[tokio::test]
async fn the_emulated_xboxs_row_takes_nothing_kept_of_the_store_row_it_replaces() {
    let dir = temp_dir("playout-newer-library-");
    let mut store_row = old_store_xbox_json();
    store_row["account"] = json!("me");
    let library = json!({
        "version": 1, "games": {}, "platforms": { "xbox": store_row }, "sources": {}
    });
    let saved = saved_again(&dir, &library, |store| {
        assert!(store.platforms().is_empty());
        // As a ROM scan does.
        store.transaction(|d| d.platforms.insert("xbox".to_string(), system_xbox()));
    })
    .await;
    assert_eq!(
        saved["platforms"]["xbox"],
        serde_json::to_value(system_xbox()).unwrap()
    );
}
