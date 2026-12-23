// Port of src/main/providers/gog-galaxy-hidden.test.ts.
//
// The TS test mocked `../logger`; here every read is given a silent logger. The reader's cache, its in-flight read and
// its sweep of the temp folder are the module's own state, so the tests that read take one lock in turn (vitest ran
// the tests of a file one after another).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use playout_shared::types::Game;
use rusqlite::Connection;
use serde_json::{json, Value};

use super::gog_galaxy_hidden::{
    gog_hidden_ids, hidden_product_ids, read_galaxy_hidden_gog_ids, remove_live_copies_sync,
    reset_galaxy_hidden_cache, CopyFileFn, GalaxyHiddenOptions,
};
use crate::host::testing::TempDir;
use crate::logger::Logger;

/// The real signed-in user id from a Galaxy install: above 2^53, so it only survives as text.
const USER: &str = "46987917103636323";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `beforeEach`: a folder for Galaxy's database, and the reader's cache forgotten.
async fn setup() -> (tokio::sync::MutexGuard<'static, ()>, TempDir) {
    let guard = SERIAL.lock().await;
    let dir = TempDir::new("ggh-test");
    reset_galaxy_hidden_cache();
    (guard, dir)
}

fn set(ids: &[&str]) -> HashSet<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

fn options(dir: &Path) -> GalaxyHiddenOptions {
    GalaxyHiddenOptions {
        storage_dir: Some(dir.to_path_buf()),
        log: Some(Logger::silent()),
        copy_file: None,
    }
}

async fn read(dir: &Path) -> Option<HashSet<String>> {
    read_galaxy_hidden_gog_ids(options(dir))
        .await
        .expect("the read ran")
}

/// A Galaxy-shaped database: the two tables the reader queries, with Galaxy's column types.
fn create_db(dir: &Path, rows: &[(&str, &str, u8)], users: &[&str]) -> Connection {
    let db = Connection::open(dir.join("galaxy-2.0.db")).expect("a database");
    db.execute_batch("PRAGMA journal_mode = WAL").expect("wal");
    db.execute_batch("CREATE TABLE Users (id INTEGER PRIMARY KEY NOT NULL)")
        .expect("users");
    db.execute_batch(
        "CREATE TABLE UserReleaseProperties (userId INT64 NOT NULL, releaseKey TEXT NOT NULL, isHidden BOOLEAN NOT NULL, hasTagsFetched BOOLEAN)",
    )
    .expect("properties");
    for id in users {
        db.execute_batch(&format!("INSERT INTO Users VALUES ({id})"))
            .expect("a user");
    }
    for (user_id, key, hidden) in rows {
        db.execute_batch(&format!(
            "INSERT INTO UserReleaseProperties VALUES ({user_id}, '{key}', {hidden}, 0)"
        ))
        .expect("a row");
    }
    db
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("a folder")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// describe('readGalaxyHiddenGogIds')

#[tokio::test]
async fn returns_the_gog_games_the_signed_in_user_hid_nothing_else() {
    let (_serial, dir) = setup().await;
    let db = create_db(
        dir.path(),
        &[
            (USER, "gog_1207658924", 1),
            (USER, "gog_1207659061", 1),
            (USER, "gog_1207658695", 0),
            (USER, "steam_620", 1),
            (USER, "gogx_5", 1),
            ("12345", "gog_999", 1),
        ],
        &[USER],
    );
    drop(db);
    assert_eq!(
        read(dir.path()).await,
        Some(set(&["1207658924", "1207659061"]))
    );
}

#[tokio::test]
async fn reads_changes_still_in_the_write_ahead_log_while_galaxy_holds_the_database_open() {
    let (_serial, dir) = setup().await;
    let db = create_db(dir.path(), &[(USER, "gog_1", 1)], &[USER]);
    db.execute_batch("PRAGMA wal_autocheckpoint = 0")
        .expect("no checkpoint");
    db.execute_batch(&format!(
        "INSERT INTO UserReleaseProperties VALUES ({USER}, 'gog_2', 1, 0)"
    ))
    .expect("a row");
    assert!(std::fs::metadata(dir.path().join("galaxy-2.0.db-wal")).is_ok());
    assert_eq!(read(dir.path()).await, Some(set(&["1", "2"])));
    drop(db);
}

#[tokio::test]
async fn never_writes_the_live_files() {
    let (_serial, dir) = setup().await;
    drop(create_db(dir.path(), &[(USER, "gog_1", 1)], &[USER]));
    let before = names_in(dir.path());
    let modified = std::fs::metadata(dir.path().join("galaxy-2.0.db"))
        .and_then(|stat| stat.modified())
        .expect("a time");
    read(dir.path()).await;
    assert_eq!(names_in(dir.path()), before);
    assert_eq!(
        std::fs::metadata(dir.path().join("galaxy-2.0.db"))
            .and_then(|stat| stat.modified())
            .expect("a time"),
        modified
    );
}

#[tokio::test]
async fn answers_again_when_the_database_changes() {
    let (_serial, dir) = setup().await;
    drop(create_db(dir.path(), &[(USER, "gog_1", 1)], &[USER]));
    assert_eq!(read(dir.path()).await, Some(set(&["1"])));
    let db = Connection::open(dir.path().join("galaxy-2.0.db")).expect("a database");
    db.execute_batch("UPDATE UserReleaseProperties SET isHidden = 0")
        .expect("an update");
    drop(db);
    assert_eq!(read(dir.path()).await, Some(set(&[])));
}

#[tokio::test]
async fn is_an_empty_answer_when_galaxy_is_not_installed() {
    let (_serial, dir) = setup().await;
    assert_eq!(read(&dir.path().join("missing")).await, Some(set(&[])));
}

#[tokio::test]
async fn is_no_answer_when_nobody_is_signed_in_to_galaxy() {
    let (_serial, dir) = setup().await;
    drop(create_db(dir.path(), &[(USER, "gog_1", 1)], &[]));
    assert_eq!(read(dir.path()).await, None);
}

#[tokio::test]
async fn is_no_answer_when_the_database_cannot_be_read() {
    let (_serial, dir) = setup().await;
    std::fs::write(dir.path().join("galaxy-2.0.db"), "not a database").expect("a file");
    assert_eq!(read(dir.path()).await, None);
}

#[tokio::test]
async fn leaves_no_copy_behind_and_sweeps_copies_an_interrupted_run_left() {
    let (_serial, dir) = setup().await;
    drop(create_db(dir.path(), &[(USER, "gog_1", 1)], &[USER]));
    let stale = std::env::temp_dir().join(format!(
        "playout-galaxy-hidden-copy-{:06x}",
        rand::random::<u32>() & 0x00ff_ffff
    ));
    std::fs::create_dir_all(&stale).expect("a stale copy");
    std::fs::write(stale.join("galaxy-2.0.db"), "left by a killed run").expect("a file");
    read(dir.path()).await;
    let leftovers: Vec<String> = names_in(&std::env::temp_dir())
        .into_iter()
        .filter(|name| name.starts_with("playout-galaxy-hidden-copy-"))
        .collect();
    assert_eq!(leftovers, Vec::<String>::new());
}

/// `vi.spyOn(fs, 'copyFile')`: the real copy, with `after` run once it is done.
fn spied_copy(after: impl Fn(&Path) + Send + Sync + 'static) -> CopyFileFn {
    let after = Arc::new(after);
    Arc::new(move |from: PathBuf, to: PathBuf| {
        let after = after.clone();
        async move {
            tokio::fs::copy(&from, &to).await?;
            after(&from);
            Ok(())
        }
        .boxed()
    })
}

fn is_db(path: &Path) -> bool {
    path.to_string_lossy().ends_with(".db")
}

#[tokio::test]
async fn shares_one_read_between_overlapping_calls() {
    let (_serial, dir) = setup().await;
    drop(create_db(dir.path(), &[(USER, "gog_1", 1)], &[USER]));
    let db_copies = Arc::new(AtomicUsize::new(0));
    let copy = spied_copy({
        let db_copies = db_copies.clone();
        move |from: &Path| {
            if is_db(from) {
                db_copies.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let with_spy = || GalaxyHiddenOptions {
        copy_file: Some(copy.clone()),
        ..options(dir.path())
    };
    let (a, b) = tokio::join!(
        read_galaxy_hidden_gog_ids(with_spy()),
        read_galaxy_hidden_gog_ids(with_spy())
    );
    assert_eq!(a.expect("the read ran"), Some(set(&["1"])));
    assert_eq!(b.expect("the read ran"), Some(set(&["1"])));
    // One copy of the .db (plus its side files), not two.
    assert_eq!(db_copies.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn takes_the_copy_again_when_galaxy_writes_during_it() {
    let (_serial, dir) = setup().await;
    let db = create_db(dir.path(), &[(USER, "gog_1", 1)], &[USER]);
    db.execute_batch("PRAGMA wal_autocheckpoint = 0")
        .expect("no checkpoint");
    let db = Arc::new(parking_lot::Mutex::new(db));
    let writes = Arc::new(AtomicUsize::new(0));
    let copy = spied_copy({
        let (db, writes) = (db.clone(), writes.clone());
        move |from: &Path| {
            // Galaxy writes right after the first copy of the .db.
            if is_db(from) && writes.fetch_add(1, Ordering::SeqCst) == 0 {
                db.lock()
                    .execute_batch(&format!(
                        "INSERT INTO UserReleaseProperties VALUES ({USER}, 'gog_2', 1, 0)"
                    ))
                    .expect("a row");
            }
        }
    });
    let answer = read_galaxy_hidden_gog_ids(GalaxyHiddenOptions {
        copy_file: Some(copy),
        ..options(dir.path())
    })
    .await
    .expect("the read ran");
    assert_eq!(answer, Some(set(&["1", "2"])));
    assert_eq!(writes.load(Ordering::SeqCst), 2);
    drop(db);
}

/// Not in TS: the promise's `.finally` also ran when the read failed outright, so the next call reads again.
#[tokio::test]
async fn reads_again_after_a_read_that_died() {
    let (_serial, dir) = setup().await;
    drop(create_db(dir.path(), &[(USER, "gog_1", 1)], &[USER]));
    let copy = spied_copy(|_| panic!("the copy died"));
    let died = read_galaxy_hidden_gog_ids(GalaxyHiddenOptions {
        copy_file: Some(copy),
        ..options(dir.path())
    })
    .await;
    assert!(died.is_err());
    assert_eq!(read(dir.path()).await, Some(set(&["1"])));
    // The dead read's own copy is still there: what the end of the program removes.
    remove_live_copies_sync();
}

// describe('hiddenProductIds')

#[test]
fn keeps_gog_digits_keys_only() {
    assert_eq!(
        hidden_product_ids(&[
            json!({ "releaseKey": "gog_1" }),
            json!({ "releaseKey": "gog_x" }),
            json!({ "releaseKey": "steam_2" }),
            json!({}),
            Value::Null,
        ]),
        set(&["1"])
    );
}

// describe('gogHiddenIds')

/// A library game with the fields `gogHiddenIds` reads set from `patch` (TS passed bare objects of those fields).
fn game(patch: Value) -> Game {
    let mut base = json!({
        "id": "gog:x",
        "source": "gog",
        "externalId": "x",
        "platformId": "gog",
        "title": "",
        "sortTitle": "",
        "installed": false,
        "launch": { "kind": "uri", "uri": "goggalaxy://openGameView/x" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

fn games() -> Vec<Game> {
    vec![
        game(
            json!({ "source": "gog", "externalId": "10", "owned": true, "extra": { "gogHidden": true } }),
        ),
        game(
            json!({ "source": "gog", "externalId": "11", "owned": true, "extra": { "gogHidden": false } }),
        ),
        game(json!({ "source": "gog", "externalId": "12", "owned": true })),
        // Left the account's listing (signed out): its gog.com flag no longer counts.
        game(
            json!({ "source": "gog", "externalId": "14", "owned": false, "extra": { "gogHidden": true } }),
        ),
        // Hidden by a store at the last sync; Galaxy may be the one that hid it.
        game(json!({ "source": "gog", "externalId": "15", "owned": false, "hiddenByStore": true })),
        game(
            json!({ "source": "steam", "externalId": "13", "owned": true, "extra": { "gogHidden": true } }),
        ),
    ]
}

#[test]
fn joins_galaxy_with_the_games_hidden_on_gog_com() {
    assert_eq!(
        gog_hidden_ids(Some(&set(&["1"])), &games()),
        set(&["1", "10"])
    );
}

#[test]
fn keeps_store_hidden_games_hidden_when_galaxys_answer_is_unknown() {
    assert_eq!(gog_hidden_ids(None, &games()), set(&["10", "15"]));
}
