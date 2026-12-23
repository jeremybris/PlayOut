use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, TimeZone, Utc};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::Game;
use serde_json::{json, Value};

use super::favorites_file::{
    build_own_entries, create_favorites_backup, favorites_dir, is_favorites_file_path,
    merge_entries, parse_favorites_file, pc_file_name, plan_restore, without_future_entries,
    FavoriteFileEntry, FavoritesBackupDeps, FavoritesLibrary, RestoreChange, FAVORITES_DIR,
    TOMBSTONE_KEEP_MS,
};
use crate::logger::Logger;
use crate::streaming::emulation_sync::rules::{is_excluded, SyncScope};

/// `Date.UTC(2026, 5, 1)`.
fn t() -> i64 {
    Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0)
        .single()
        .expect("a date")
        .timestamp_millis()
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .expect("a time")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn game(id: &str, extra: Value) -> Game {
    let mut parts = id.split(':');
    let source = parts.next().unwrap_or_default().to_string();
    let rest: Vec<&str> = parts.collect();
    let mut base = json!({
        "id": id,
        "source": source,
        "externalId": rest.join(":"),
        "platformId": "pc",
        "title": id,
        "sortTitle": "",
        "installed": false,
        "launch": { "kind": "uri", "uri": "x://y" },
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
    if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

fn g(id: &str) -> Game {
    game(id, json!({}))
}

fn entry(id: &str, favorite: bool, at: i64) -> FavoriteFileEntry {
    let mut parts = id.split(':');
    let source = parts.next().unwrap_or_default().to_string();
    let rest: Vec<&str> = parts.collect();
    FavoriteFileEntry {
        id: id.to_string(),
        favorite,
        at,
        source,
        platform_id: "pc".to_string(),
        title: id.to_string(),
        external_id: rest.join(":"),
    }
}

fn titled(mut e: FavoriteFileEntry, title: &str) -> FavoriteFileEntry {
    e.title = title.to_string();
    e
}

fn change(id: &str, favorite: bool, at: i64) -> RestoreChange {
    RestoreChange {
        id: id.to_string(),
        favorite,
        at,
    }
}

fn ids(list: &[FavoriteFileEntry]) -> Vec<&str> {
    list.iter().map(|e| e.id.as_str()).collect()
}

// ---- favourites file: merge ----

#[test]
fn keeps_the_newest_change_per_game_a_removal_included() {
    let t = t();
    let merged = merge_entries(&[
        vec![entry("steam:1", true, t), entry("steam:2", true, t)],
        vec![
            entry("steam:1", false, t + 1000),
            entry("steam:2", true, t - 5000),
        ],
    ]);
    let one = merged.get("steam:1").expect("steam:1");
    assert!(!one.favorite);
    assert_eq!(one.at, t + 1000);
    let two = merged.get("steam:2").expect("steam:2");
    assert!(two.favorite);
    assert_eq!(two.at, t);
}

#[test]
fn between_equal_times_the_favourite_wins() {
    let merged = merge_entries(&[
        vec![entry("steam:1", false, 0)],
        vec![entry("steam:1", true, 0)],
    ]);
    assert_eq!(merged.get("steam:1").map(|e| e.favorite), Some(true));
}

#[test]
fn keeps_removals_tombstones_for_a_year_then_drops_them() {
    let t = t();
    let now = t + TOMBSTONE_KEEP_MS + 10;
    let list = build_own_entries(
        &[],
        &[
            entry("steam:old", false, t),
            entry("steam:recent", false, now - 1000),
            entry("steam:fav", true, t),
        ],
        now,
    );
    assert_eq!(ids(&list), vec!["steam:fav", "steam:recent"]);
}

#[test]
fn keeps_entries_of_games_the_library_does_not_have_now_the_librarys_state_wins_for_the_others() {
    let t = t();
    let list = build_own_entries(
        &[game(
            "steam:1",
            json!({ "favorite": false, "favoriteAt": iso(t + 5) }),
        )],
        &[entry("steam:1", true, t), entry("rom:snes:abc", true, t)],
        t + 10,
    );
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "rom:snes:abc");
    assert!(list[0].favorite);
    assert_eq!(list[1].id, "steam:1");
    assert!(!list[1].favorite);
    assert_eq!(list[1].at, t + 5);
}

// ---- favourites file: restore ----

#[test]
fn restores_by_game_id_when_the_change_is_newer_than_the_library() {
    let t = t();
    let games = [
        g("steam:1"),
        game(
            "steam:2",
            json!({ "favorite": true, "favoriteAt": iso(t + 50) }),
        ),
    ];
    let changes = plan_restore(
        &games,
        &merge_entries(&[vec![entry("steam:1", true, t), entry("steam:2", false, t)]]),
    );
    assert_eq!(changes, vec![change("steam:1", true, t)]);
}

#[test]
fn restores_a_favourite_from_before_the_times_were_kept_at_0_onto_a_game_never_changed() {
    let changes = plan_restore(
        &[g("steam:1")],
        &merge_entries(&[vec![entry("steam:1", true, 0)]]),
    );
    assert_eq!(changes, vec![change("steam:1", true, 0)]);
}

#[test]
fn matches_by_store_platform_and_title_when_the_id_changed_a_manual_game_whose_exe_moved() {
    let t = t();
    let games = [game(
        "manual:d:/new/game.exe",
        json!({ "title": "Hollow Knight" }),
    )];
    let changes = plan_restore(
        &games,
        &merge_entries(&[vec![titled(
            entry("manual:c:/old/game.exe", true, t),
            "Hollow Knight",
        )]]),
    );
    assert_eq!(changes, vec![change("manual:d:/new/game.exe", true, t)]);
}

#[test]
fn matches_a_rom_by_its_file_name_when_its_folder_changed() {
    let t = t();
    let games = [game(
        "rom:snes:new",
        json!({ "platformId": "snes", "externalId": "snes\\RPG\\Chrono.sfc" }),
    )];
    let mut old = entry("rom:snes:old", true, t);
    old.platform_id = "snes".to_string();
    old.external_id = "snes\\Chrono.sfc".to_string();
    let changes = plan_restore(&games, &merge_entries(&[vec![old]]));
    let changed: Vec<&str> = changes.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(changed, vec!["rom:snes:new"]);
}

#[test]
fn never_guesses_between_two_games_with_the_same_title() {
    let games = [
        game("manual:a", json!({ "title": "Doom" })),
        game("manual:b", json!({ "title": "Doom" })),
    ];
    assert_eq!(
        plan_restore(
            &games,
            &merge_entries(&[vec![titled(entry("manual:c", true, t()), "Doom")]])
        ),
        vec![]
    );
}

// ---- favourites file on disk ----

/// The library the tests give the backup: games by id, in the order they were added.
struct TestLibrary {
    by_id: Mutex<IndexMap<String, Game>>,
}

impl TestLibrary {
    fn new(games: Vec<Game>) -> Arc<Self> {
        Arc::new(TestLibrary {
            by_id: Mutex::new(games.into_iter().map(|g| (g.id.clone(), g)).collect()),
        })
    }

    fn add(&self, g: Game) {
        self.by_id.lock().insert(g.id.clone(), g);
    }

    fn favorite_of(&self, id: &str) -> Option<bool> {
        self.by_id.lock().get(id).map(|g| g.favorite)
    }
}

impl FavoritesLibrary for TestLibrary {
    fn games(&self) -> Vec<Game> {
        self.by_id.lock().values().cloned().collect()
    }

    fn set_synced_favorite(&self, id: &str, favorite: bool, at_ms: i64) -> bool {
        let mut by_id = self.by_id.lock();
        let Some(g) = by_id.get_mut(id) else {
            return false;
        };
        g.favorite = favorite;
        g.favorite_at = if at_ms > 0 { Some(iso(at_ms)) } else { None };
        true
    }
}

/// A library that never changes (`{ games: () => games, setSyncedFavorite: () => true }`).
struct FixedLibrary {
    games: Vec<Game>,
}

impl FavoritesLibrary for FixedLibrary {
    fn games(&self) -> Vec<Game> {
        self.games.clone()
    }

    fn set_synced_favorite(&self, _id: &str, _favorite: bool, _at_ms: i64) -> bool {
        true
    }
}

fn deps(
    library: Arc<dyn FavoritesLibrary>,
    dir: &Path,
    pc: &str,
    read_others: bool,
    now: Option<i64>,
) -> FavoritesBackupDeps {
    let dir: PathBuf = dir.to_path_buf();
    FavoritesBackupDeps {
        library,
        emulation_dir: Arc::new(move || dir.clone()),
        pc: pc.to_string(),
        read_others: Arc::new(move || read_others),
        log: Logger::silent(),
        now: now.map(|ms| Arc::new(move || ms) as Arc<dyn Fn() -> i64 + Send + Sync>),
        debounce_ms: None,
        paused: None,
    }
}

async fn file_names(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut items = tokio::fs::read_dir(dir).await.expect("the folder");
    while let Some(item) = items.next_entry().await.expect("an item") {
        names.push(item.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    names
}

#[tokio::test]
async fn is_written_in_the_emulation_folder_survives_a_reinstall_empty_library_and_comes_back_on_a_scan(
) {
    let t = t();
    let tmp = tempfile::Builder::new()
        .prefix("playout-fav-")
        .tempdir()
        .expect("a temp dir");
    let dir = tmp.path();
    let before = TestLibrary::new(vec![
        game("steam:1", json!({ "favorite": true, "favoriteAt": iso(t) })),
        game(
            "rom:snes:abc",
            json!({ "favorite": true, "platformId": "snes", "externalId": "snes\\a.sfc" }),
        ),
        game(
            "steam:2",
            json!({ "favorite": false, "favoriteAt": iso(t + 1) }),
        ),
    ]);
    let a = create_favorites_backup(deps(before, dir, "GAMING-PC", true, Some(t + 100)));
    a.start().await;
    let file = dir.join(FAVORITES_DIR).join("GAMING-PC.json");
    let written = parse_favorites_file(&tokio::fs::read_to_string(&file).await.expect("the file"));
    let pairs: Vec<(&str, bool)> = written
        .iter()
        .map(|e| (e.id.as_str(), e.favorite))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("rom:snes:abc", true),
            ("steam:1", true),
            ("steam:2", false)
        ]
    );
    // One fixed temporary name, renamed away: nothing left beside the file.
    assert_eq!(
        file_names(&dir.join(FAVORITES_DIR)).await,
        vec!["GAMING-PC.json"]
    );

    // Reinstalled: library.json is gone. Starting with no games must not empty the file.
    let after = TestLibrary::new(vec![]);
    let b = create_favorites_backup(deps(after.clone(), dir, "GAMING-PC", true, Some(t + 200)));
    b.start().await;
    assert_eq!(
        parse_favorites_file(&tokio::fs::read_to_string(&file).await.expect("the file")).len(),
        3
    );
    // The scan brings the games back: their favourites are restored.
    after.add(g("steam:1"));
    after.add(g("steam:2"));
    after.add(game(
        "rom:snes:abc",
        json!({ "platformId": "snes", "externalId": "snes\\a.sfc" }),
    ));
    assert_eq!(b.restore_now().await.expect("restored"), 2);
    assert_eq!(after.favorite_of("steam:1"), Some(true));
    assert_eq!(after.favorite_of("rom:snes:abc"), Some(true));
    assert_eq!(after.favorite_of("steam:2"), Some(false));
}

#[tokio::test]
async fn takes_another_pcs_file_only_while_sync_favourites_is_on_and_never_writes_it() {
    let t = t();
    let tmp = tempfile::Builder::new()
        .prefix("playout-fav-")
        .tempdir()
        .expect("a temp dir");
    let dir = tmp.path();
    tokio::fs::create_dir_all(favorites_dir(dir))
        .await
        .expect("the folder");
    let other = favorites_dir(dir).join(pc_file_name("HOST"));
    let text = serde_json::to_string(
        &json!({ "version": 1, "pc": "HOST", "entries": [entry("steam:9", true, t)] }),
    )
    .expect("json");
    tokio::fs::write(&other, &text).await.expect("written");
    let lib = TestLibrary::new(vec![g("steam:9")]);
    let on = Arc::new(AtomicBool::new(false));
    let mut backup_deps = deps(lib.clone(), dir, "CLIENT", false, None);
    let read_others = on.clone();
    backup_deps.read_others = Arc::new(move || read_others.load(Ordering::SeqCst));
    let backup = create_favorites_backup(backup_deps);
    assert_eq!(backup.restore_now().await.expect("restored"), 0);
    on.store(true, Ordering::SeqCst);
    assert_eq!(backup.restore_now().await.expect("restored"), 1);
    assert_eq!(lib.games().first().map(|g| g.favorite), Some(true));
    assert_eq!(
        tokio::fs::read_to_string(&other).await.expect("the file"),
        text
    );
}

#[tokio::test]
async fn a_removal_on_one_pc_is_not_undone_by_the_other_pcs_older_favourite() {
    let t = t();
    let tmp = tempfile::Builder::new()
        .prefix("playout-fav-")
        .tempdir()
        .expect("a temp dir");
    let dir = tmp.path();
    tokio::fs::create_dir_all(favorites_dir(dir))
        .await
        .expect("the folder");
    tokio::fs::write(
        favorites_dir(dir).join("HOST.json"),
        serde_json::to_string(
            &json!({ "version": 1, "pc": "HOST", "entries": [entry("steam:9", true, t)] }),
        )
        .expect("json"),
    )
    .await
    .expect("written");
    let lib = TestLibrary::new(vec![game(
        "steam:9",
        json!({ "favorite": false, "favoriteAt": iso(t + 60_000) }),
    )]);
    let backup = create_favorites_backup(deps(lib.clone(), dir, "CLIENT", true, Some(t + 70_000)));
    backup.start().await;
    assert_eq!(lib.games().first().map(|g| g.favorite), Some(false));
    let mine = parse_favorites_file(
        &tokio::fs::read_to_string(favorites_dir(dir).join("CLIENT.json"))
            .await
            .expect("the file"),
    );
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].id, "steam:9");
    assert!(!mine[0].favorite);
    assert_eq!(mine[0].at, t + 60_000);
}

#[test]
fn is_carried_by_the_emulation_folder_sync_its_temporary_file_is_not() {
    let scope = SyncScope {
        extra_excluded: vec![],
    };
    assert!(!is_excluded("PlayOut/Favorites/GAMING-PC.json", &scope));
    assert!(is_excluded(
        "PlayOut/Favorites/GAMING-PC.json.playout-new",
        &scope
    ));
}

/// Not in the original: JSON.parse takes half a surrogate pair, serde_json does not (the PORT-NOTE in
/// parse_favorites_file).
#[test]
fn reads_a_file_whose_title_was_cut_inside_an_emoji() {
    let text = r#"{ "version": 1, "pc": "HOST", "entries": [
        { "id": "steam:1", "favorite": true, "at": 5, "title": "Cut \ud83d" },
        { "id": "steam:2", "favorite": true, "at": 6, "title": "\ud83d\ude00 \\ud83d \ude00" }
    ] }"#;
    let list = parse_favorites_file(text);
    assert_eq!(ids(&list), vec!["steam:1", "steam:2"]);
    assert_eq!(list[0].title, "Cut \u{FFFD}");
    assert_eq!(list[1].title, "\u{1F600} \\ud83d \u{FFFD}");
}

#[test]
fn names_files_after_the_pc_safely() {
    assert_eq!(pc_file_name("GAMING-PC"), "GAMING-PC.json");
    assert_eq!(pc_file_name("..\\evil/name"), "_evil_name.json");
    assert_eq!(pc_file_name(""), "PC.json");
}

// ---- favourites file: review fixes ----

#[test]
fn never_moves_a_store_game_favourite_onto_another_game_of_the_same_name_ids_are_stable() {
    // DOOM (2016) was a favourite and is gone; Doom (1993) is installed now.
    let games = [game("steam:2280", json!({ "title": "Doom" }))];
    let changes = plan_restore(
        &games,
        &merge_entries(&[vec![titled(entry("steam:379720", true, t()), "DOOM")]]),
    );
    assert_eq!(changes, vec![]);
}

#[test]
fn takes_the_newest_of_two_entries_that_fall_back_to_one_game_whatever_their_order() {
    let t = t();
    let games = [game(
        "manual:c:/now/game.exe",
        json!({ "title": "Celeste" }),
    )];
    let older_favourite = titled(entry("manual:a", true, t), "Celeste");
    let newer_removal = titled(entry("manual:b", false, t + 60_000), "Celeste");
    for order in [
        vec![newer_removal.clone(), older_favourite.clone()],
        vec![older_favourite.clone(), newer_removal.clone()],
    ] {
        assert_eq!(plan_restore(&games, &merge_entries(&[order])), vec![]);
    }
    // The library had it as a favourite: the newer removal is applied.
    let fav = [game(
        "manual:c:/now/game.exe",
        json!({ "title": "Celeste", "favorite": true }),
    )];
    assert_eq!(
        plan_restore(
            &fav,
            &merge_entries(&[vec![newer_removal, older_favourite]])
        ),
        vec![change("manual:c:/now/game.exe", false, t + 60_000)]
    );
}

#[test]
fn ignores_entries_dated_more_than_a_day_ahead_a_pc_whose_clock_ran_ahead() {
    let t = t();
    let list = [
        entry("steam:1", true, t + 2 * 86_400_000),
        entry("steam:2", true, t + 1000),
    ];
    assert_eq!(ids(&without_future_entries(&list, t)), vec!["steam:2"]);
}

#[test]
fn knows_the_favourites_files_among_the_synced_paths() {
    assert!(is_favorites_file_path("PlayOut/Favorites/GAMING-PC.json"));
    assert!(is_favorites_file_path(r"playout\favorites\Other.json"));
    assert!(!is_favorites_file_path(
        "PlayOut/Favorites/x.json.playout-new"
    ));
    assert!(!is_favorites_file_path("PlayOut/Favorites/sub/x.json"));
    assert!(!is_favorites_file_path("saves/x.json"));
}

#[tokio::test]
async fn writes_nothing_while_the_emulation_folder_is_moving_and_catches_up_after() {
    let t = t();
    let tmp = tempfile::Builder::new()
        .prefix("playout-fav-pause-")
        .tempdir()
        .expect("a temp dir");
    let dir = tmp.path();
    let moving = Arc::new(AtomicBool::new(true));
    let games = vec![game(
        "steam:1",
        json!({ "favorite": true, "favoriteAt": iso(t) }),
    )];
    let mut backup_deps = deps(Arc::new(FixedLibrary { games }), dir, "PC", false, Some(t));
    backup_deps.debounce_ms = Some(5);
    let paused = moving.clone();
    backup_deps.paused = Some(Arc::new(move || paused.load(Ordering::SeqCst)));
    let backup = create_favorites_backup(backup_deps);
    backup.start().await;
    let file = favorites_dir(dir).join("PC.json");
    assert!(tokio::fs::metadata(&file).await.is_err());
    moving.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(50)).await;
    backup.flush().await.expect("flushed");
    let written = parse_favorites_file(&tokio::fs::read_to_string(&file).await.expect("the file"));
    assert_eq!(ids(&written), vec!["steam:1"]);
    backup.dispose();
}
