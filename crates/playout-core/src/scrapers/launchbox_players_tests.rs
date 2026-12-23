// Port of src/main/scrapers/launchbox-players.test.ts.
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{Game, GameMetadata, PlayersProgress, PlayersProgressStage};
use serde_json::{json, Value};

use super::launchbox_players::{
    build_index_from_zip, create_local_players, create_lookup, create_metadata_xml_reader,
    find_zip_entry, launch_box_platforms, local_players_record, match_launch_box, parse_genres,
    LaunchBoxEntry, LaunchBoxGame, LaunchBoxLookup, LocalPlayersApplyOptions, LocalPlayersDeps,
    LocalPlayersDownload, LocalPlayersLibrary, LAUNCHBOX_INDEX_FILE, LAUNCHBOX_INDEX_TTL_MS,
    LOOKUP_IDLE_MS, WITH_GENRES, WITH_PLAYERS,
};
use crate::logger::{create_logger, Logger};

/// Date.parse('2026-11-06T00:00:00Z')
const NOW: i64 = 1_793_923_200_000;
const NOW_ISO: &str = "2026-11-06T00:00:00.000Z";

/// A Metadata.xml in LaunchBox's layout.
fn metadata_xml(games: &[String], alternates: &[&str]) -> String {
    format!(
        "<?xml version=\"1.0\" standalone=\"yes\"?>\n<LaunchBox>\n{}\n{}\n</LaunchBox>\n",
        games.join("\n"),
        alternates.join("\n")
    )
}

fn game_xml(fields: &[(&str, &str)]) -> String {
    let fields: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("    <{k}>{v}</{k}>"))
        .collect();
    format!("  <Game>\n{}\n    <Genres />\n  </Game>", fields.join("\n"))
}

fn portal_2() -> String {
    game_xml(&[
        ("Name", "Portal 2"),
        ("ReleaseYear", "2011"),
        ("MaxPlayers", "2"),
        ("Cooperative", "true"),
        ("DatabaseID", "914"),
        ("SteamAppId", "620"),
        ("Platform", "Windows"),
    ])
}

fn portal_2_x360() -> String {
    game_xml(&[
        ("Name", "Portal 2"),
        ("MaxPlayers", "2"),
        ("Cooperative", "false"),
        ("DatabaseID", "6270"),
        ("Platform", "Microsoft Xbox 360"),
    ])
}

fn kh3() -> String {
    game_xml(&[
        ("Name", "Kingdom Hearts III"),
        ("MaxPlayers", "1"),
        ("Cooperative", "false"),
        ("DatabaseID", "199529"),
        ("Platform", "Windows"),
    ])
}

fn no_count() -> String {
    game_xml(&[
        ("Name", "Mystery"),
        ("Cooperative", "false"),
        ("DatabaseID", "1"),
        ("Platform", "Windows"),
    ])
}

fn amp() -> String {
    game_xml(&[
        ("Name", "Ratchet &amp; Clank"),
        ("MaxPlayers", "1"),
        ("Cooperative", "false"),
        ("DatabaseID", "7"),
        ("Platform", "Sony Playstation 2"),
    ])
}

fn myst() -> String {
    game_xml(&[
        ("Name", "Myst"),
        ("ReleaseYear", "1993"),
        ("Genres", "Adventure; Puzzle"),
        ("DatabaseID", "50"),
        ("Platform", "Windows"),
    ])
}

fn put16(buf: &mut [u8], at: usize, value: usize) {
    buf[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
}

fn put32(buf: &mut [u8], at: usize, value: usize) {
    buf[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
}

/// A zip holding `files` (deflated), as Metadata.zip is.
fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, text) in files {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        let data = encoder.finish().unwrap();
        let offset = out.len();
        let mut local = [0u8; 30];
        put32(&mut local, 0, 0x0403_4b50);
        put16(&mut local, 4, 20);
        put16(&mut local, 8, 8);
        put32(&mut local, 18, data.len());
        put32(&mut local, 22, text.len());
        put16(&mut local, 26, name.len());
        let mut dir = [0u8; 46];
        put32(&mut dir, 0, 0x0201_4b50);
        put16(&mut dir, 10, 8);
        put32(&mut dir, 20, data.len());
        put32(&mut dir, 24, text.len());
        put16(&mut dir, 28, name.len());
        put32(&mut dir, 42, offset);
        out.extend_from_slice(&local);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&data);
        central.extend_from_slice(&dir);
        central.extend_from_slice(name.as_bytes());
    }
    let mut end = [0u8; 22];
    put32(&mut end, 0, 0x0605_4b50);
    put16(&mut end, 8, files.len());
    put16(&mut end, 10, files.len());
    put32(&mut end, 12, central.len());
    put32(&mut end, 16, out.len());
    out.extend_from_slice(&central);
    out.extend_from_slice(&end);
    out
}

fn make_game(id: &str, over: Value, metadata: Value) -> Game {
    let mut game = json!({
        "id": id,
        "title": id,
        "sortTitle": id,
        "source": "steam",
        "externalId": "1",
        "platformId": "steam",
        "launch": { "kind": "uri", "uri": "about:blank" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadataStatus": "done",
        "installed": false,
        "metadata": metadata,
        "media": {},
        "user": {}
    });
    for (key, value) in over.as_object().expect("an object") {
        game[key] = value.clone();
    }
    serde_json::from_value(game).expect("a game")
}

fn entry(value: Value) -> LaunchBoxGame {
    serde_json::from_value(value).expect("a LaunchBox game")
}

fn portal_entry() -> Value {
    json!({ "id": 914, "name": "Portal 2", "platform": "Windows", "max": 2, "steam": 620 })
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-lb-")
        .tempdir()
        .expect("temp dir")
}

// --- Metadata.xml reading ----------------------------------------------------------------------------------------------

#[test]
fn keeps_the_games_with_a_player_count_across_chunk_boundaries_with_their_alternate_names() {
    let xml = metadata_xml(
        &[portal_2(), no_count(), kh3(), amp()],
        &["  <GameAlternateName>\n    <AlternateName>KH3</AlternateName>\n    <DatabaseID>199529</DatabaseID>\n    <Region>North America</Region>\n  </GameAlternateName>"],
    );
    let mut reader = create_metadata_xml_reader();
    // Seven-character chunks: every block is split somewhere.
    for chunk in xml.as_bytes().chunks(7) {
        reader.push(std::str::from_utf8(chunk).unwrap());
    }
    let mut ids: Vec<i64> = reader.games.keys().copied().collect();
    ids.sort_unstable();
    assert_eq!(ids, [7, 914, 199529]);
    assert_eq!(
        serde_json::to_value(&reader.games[&914]).unwrap(),
        json!({
            "id": 914,
            "name": "Portal 2",
            "platform": "Windows",
            "max": 2,
            "coop": true,
            "steam": 620,
            "year": 2011
        })
    );
    assert_eq!(reader.games[&7].name, "Ratchet & Clank");
    assert_eq!(reader.alternates[&199529], ["KH3"]);
}

#[tokio::test]
async fn streams_metadata_xml_out_of_launchboxs_zip_into_an_index() {
    let dir = temp_dir();
    let zip = dir.path().join("Metadata.zip");
    let xml = metadata_xml(&[portal_2(), kh3()], &[]);
    std::fs::write(
        &zip,
        zip_of(&[("Metadata.xml", &xml), ("Mame.xml", "<Mame />")]),
    )
    .unwrap();
    assert_eq!(
        find_zip_entry(&zip, "Metadata.xml").await.unwrap().method,
        8
    );
    let err = find_zip_entry(&zip, "Nope.xml").await.unwrap_err();
    assert!(err.to_string().contains("not in the zip"));
    let index = build_index_from_zip(&zip, None).await.unwrap();
    let mut names: Vec<&str> = index.games.iter().map(|g| g.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["Kingdom Hearts III", "Portal 2"]);
}

/// Not in the TS suite: Node's `createReadStream` refuses the empty range, so the build fails.
#[tokio::test]
async fn an_empty_metadata_xml_entry_is_a_failed_build_not_an_index_without_games() {
    let dir = temp_dir();
    let zip = dir.path().join("Metadata.zip");
    let mut bytes = zip_of(&[("Metadata.xml", "")]);
    // Stored (method 0) with no bytes: the method and the compressed size of the directory entry.
    let central = 30 + "Metadata.xml".len() + {
        let size = &bytes[18..22];
        u32::from_le_bytes([size[0], size[1], size[2], size[3]]) as usize
    };
    put16(&mut bytes, central + 10, 0);
    put32(&mut bytes, central + 20, 0);
    std::fs::write(&zip, bytes).unwrap();
    let entry = find_zip_entry(&zip, "Metadata.xml").await.unwrap();
    assert_eq!((entry.method, entry.compressed), (0, 0));
    assert!(build_index_from_zip(&zip, None).await.is_err());
}

// --- matchLaunchBox ------------------------------------------------------------------------------------------------------

fn index_games() -> Vec<LaunchBoxGame> {
    [
        json!({ "id": 914, "name": "Portal 2", "platform": "Windows", "max": 2, "coop": true, "steam": 620, "year": 2011 }),
        json!({ "id": 6270, "name": "Portal 2", "platform": "Microsoft Xbox 360", "max": 2 }),
        json!({ "id": 199529, "name": "Kingdom Hearts III", "platform": "Windows", "max": 1 }),
        json!({ "id": 1, "name": "Hades", "platform": "Commodore 64", "max": 1, "year": 1985 }),
        json!({ "id": 2, "name": "Hades", "platform": "Windows", "max": 1, "steam": 1145360, "year": 2020 }),
        json!({ "id": 3, "name": "Doom", "platform": "MS-DOS", "max": 4, "year": 1993 }),
        json!({ "id": 4, "name": "Doom", "platform": "Windows", "max": 16, "year": 2016 }),
        json!({ "id": 5, "name": "Chrono Trigger", "platform": "Super Nintendo Entertainment System", "max": 1 }),
        json!({
            "id": 6,
            "name": "Bomberman",
            "platform": "Nintendo Entertainment System",
            "max": 2,
            "alt": ["Dynablaster"]
        }),
    ]
    .map(entry)
    .to_vec()
}

fn lookup() -> LaunchBoxLookup {
    create_lookup(&index_games(), None)
}

fn matched(game: &Game, lookup: &LaunchBoxLookup) -> Option<i64> {
    match_launch_box(game, lookup, None).map(|m| m.id)
}

/// A game of `source` on that store's platform.
fn store_game(source: &str, title: &str, metadata: Value) -> Game {
    make_game(
        "x",
        json!({ "source": source, "externalId": "x", "platformId": source, "title": title }),
        metadata,
    )
}

fn rom(platform: &str, title: &str) -> Game {
    make_game(
        "r",
        json!({ "source": "rom", "externalId": "r", "platformId": platform, "title": title }),
        json!({}),
    )
}

#[test]
fn matches_a_steam_game_by_its_steam_app() {
    let game = make_game(
        "x",
        json!({ "title": "Anything", "externalId": "620" }),
        json!({}),
    );
    assert_eq!(matched(&game, &lookup()), Some(914));
}

#[test]
fn matches_by_name_on_the_games_own_platform_the_closest_year_among_several() {
    let lookup = lookup();
    let epic = store_game("epic", "Hades", json!({}));
    assert_eq!(matched(&epic, &lookup), Some(2));
    let doom2016 = store_game("gog", "DOOM", json!({ "releaseDate": "2016-05-13" }));
    assert_eq!(matched(&doom2016, &lookup), Some(4));
    let doom1993 = store_game("gog", "DOOM", json!({ "releaseDate": "1993-12-10" }));
    assert_eq!(matched(&doom1993, &lookup), Some(3));
}

#[test]
fn matches_the_game_of_a_game_plus_add_on_title_a_rom_on_its_console_and_an_alternate_name() {
    let lookup = lookup();
    let kh3 = store_game("epic", "KINGDOM HEARTS III + Re Mind", json!({}));
    assert_eq!(matched(&kh3, &lookup), Some(199529));
    assert_eq!(matched(&rom("snes", "Chrono Trigger"), &lookup), Some(5));
    assert_eq!(matched(&rom("nes", "Dynablaster"), &lookup), Some(6));
}

#[test]
fn takes_no_name_match_more_than_two_years_from_the_game_prey_2006_is_not_prey_2017() {
    let prey = create_lookup(
        &[entry(
            json!({ "id": 9, "name": "Prey", "platform": "Windows", "max": 8, "year": 2017 }),
        )],
        None,
    );
    let old = store_game("gog", "Prey", json!({ "releaseDate": "2006-07-11" }));
    assert_eq!(matched(&old, &prey), None);
    let remake = store_game("gog", "Prey", json!({ "releaseDate": "2017-05-05" }));
    assert_eq!(matched(&remake, &prey), Some(9));
    // A store copy years after LaunchBox's entry is a re-release of that game.
    let classic = create_lookup(
        &[entry(
            json!({ "id": 10, "name": "Fallout 2", "platform": "Windows", "max": 1, "year": 1998 }),
        )],
        None,
    );
    let gog = store_game("gog", "Fallout 2", json!({ "releaseDate": "2012-03-01" }));
    assert_eq!(matched(&gog, &classic), Some(10));
}

#[test]
fn never_matches_a_game_on_another_platform_than_its_own() {
    assert_eq!(matched(&rom("snes", "Portal 2"), &lookup()), None);
}

#[test]
fn names_the_launchbox_platforms_of_playout_keys() {
    assert_eq!(
        launch_box_platforms("pc"),
        ["Windows", "MS-DOS", "Windows 3.X"]
    );
    assert_eq!(launch_box_platforms("psx"), ["Sony Playstation"]);
    assert_eq!(launch_box_platforms("megadrive"), ["Sega Genesis"]);
}

#[test]
fn keeps_slim_entries_no_names_only_steam_apps_off_the_platforms_one_array_per_genre_list() {
    let mut games = index_games();
    games.push(entry(
        json!({ "id": 7, "name": "Tetris", "platform": "Nintendo Game Boy", "genres": ["Puzzle"] }),
    ));
    games.push(entry(
        json!({ "id": 8, "name": "Lumines", "platform": "Windows", "genres": ["Puzzle"], "steam": 8 }),
    ));
    let slim = create_lookup(&games, Some(&HashSet::from(["Windows".to_string()])));
    assert_eq!(
        *slim.by_steam[&620][0],
        LaunchBoxEntry {
            id: 914,
            max: Some(2),
            coop: Some(true),
            genres: None,
            year: Some(2011)
        }
    );
    // Off the library's platforms and no Steam app: not kept anywhere.
    let kept: HashSet<i64> = slim
        .by_name
        .values()
        .chain(slim.by_steam.values())
        .flatten()
        .map(|e| e.id)
        .collect();
    assert!(!kept.contains(&7));
    assert!(!kept.contains(&5));
    assert!(!slim
        .by_name
        .contains_key("chrono trigger|Super Nintendo Entertainment System"));
    // The Windows entry of a Steam app still comes first, whatever the platforms.
    let shared = create_lookup(
        &[
            entry(
                json!({ "id": 20, "name": "X", "platform": "Microsoft Xbox 360", "max": 4, "steam": 30 }),
            ),
            entry(
                json!({ "id": 21, "name": "X", "platform": "Windows", "steam": 30, "genres": ["Action"] }),
            ),
        ],
        None,
    );
    let ids: Vec<i64> = shared.by_steam[&30].iter().map(|e| e.id).collect();
    assert_eq!(ids, [21, 20]);
    let twin = create_lookup(
        &[
            entry(
                json!({ "id": 30, "name": "A", "platform": "Windows", "genres": ["Action", "Puzzle"] }),
            ),
            entry(
                json!({ "id": 31, "name": "B", "platform": "Windows", "genres": ["Action", "Puzzle"] }),
            ),
        ],
        None,
    );
    let genres = |key: &str| twin.by_name[key][0].genres.clone().expect("genres");
    assert!(Arc::ptr_eq(&genres("a|Windows"), &genres("b|Windows")));
}

#[test]
fn records_the_count_or_a_miss() {
    let portal = LaunchBoxEntry::from(&index_games()[0]);
    assert_eq!(
        serde_json::to_value(local_players_record(Some(&portal), "T")).unwrap(),
        json!({ "max": 2, "coop": true, "launchboxId": 914, "updatedAt": "T" })
    );
    assert_eq!(
        serde_json::to_value(local_players_record(None, "T")).unwrap(),
        json!({ "missedAt": "T" })
    );
}

// --- createLocalPlayers --------------------------------------------------------------------------------------------------

/// A library in memory that records the ids and options of `apply_metadata`.
struct FakeLibrary {
    games: Mutex<IndexMap<String, Game>>,
    applied: Mutex<Vec<(String, LocalPlayersApplyOptions)>>,
}

impl FakeLibrary {
    fn new(games: Vec<Game>) -> Arc<Self> {
        Arc::new(FakeLibrary {
            games: Mutex::new(games.into_iter().map(|g| (g.id.clone(), g)).collect()),
            applied: Mutex::default(),
        })
    }

    fn metadata(&self, id: &str) -> GameMetadata {
        self.games.lock()[id].metadata.clone()
    }

    /// `metadata.localPlayers` as (max, coop, launchboxId).
    fn players(&self, id: &str) -> Option<(Option<i64>, Option<bool>, Option<i64>)> {
        self.metadata(id)
            .local_players
            .map(|p| (p.max, p.coop, p.launchbox_id))
    }
}

impl LocalPlayersLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.games.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.games.lock().get(id).cloned()
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: LocalPlayersApplyOptions) {
        self.applied.lock().push((id.to_string(), options));
        let mut games = self.games.lock();
        let game = games.get_mut(id).expect("a game of the library");
        // `{ ...g.metadata, ...update.metadata }`
        if metadata.local_players.is_some() {
            game.metadata.local_players = metadata.local_players;
        }
        if metadata.launchbox_genres.is_some() {
            game.metadata.launchbox_genres = metadata.launchbox_genres;
        }
    }
}

/// A download that writes `bytes` (or fails: 'offline'), with the count of its calls.
fn download_of(bytes: Option<Vec<u8>>) -> (LocalPlayersDownload, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let download: LocalPlayersDownload = Arc::new(move |_url, target: PathBuf, on_bytes| {
        count.fetch_add(1, Ordering::SeqCst);
        let bytes = bytes.clone();
        async move {
            let Some(bytes) = bytes else {
                anyhow::bail!("offline");
            };
            on_bytes(bytes.len() as u64, bytes.len() as u64);
            tokio::fs::write(target, bytes).await?;
            Ok(())
        }
        .boxed()
    });
    (download, calls)
}

fn deps(
    library: &Arc<FakeLibrary>,
    dir: &Path,
    download: &LocalPlayersDownload,
    now: i64,
) -> LocalPlayersDeps {
    LocalPlayersDeps {
        library: library.clone(),
        data_dir: dir.to_path_buf(),
        log: Logger::silent(),
        on_changed: None,
        on_progress: None,
        download: Some(download.clone()),
        now: Some(Arc::new(move || now)),
    }
}

/// One start: a service of its own, kicked once.
async fn run_once(deps: LocalPlayersDeps) {
    let service = create_local_players(deps);
    service.kick();
    service.idle().await;
}

fn write_index(dir: &Path, version: i64) {
    let index = json!({ "version": version, "builtAt": NOW_ISO, "games": [portal_entry()] });
    std::fs::write(dir.join(LAUNCHBOX_INDEX_FILE), index.to_string()).unwrap();
}

fn portal() -> Game {
    make_game(
        "portal",
        json!({ "title": "Portal 2", "externalId": "620" }),
        json!({}),
    )
}

#[tokio::test]
async fn downloads_the_database_once_keeps_a_small_index_matches_every_game_and_deletes_the_zip() {
    let dir = temp_dir();
    let unknown = make_game(
        "u",
        json!({ "title": "Nothing Like It", "externalId": "999" }),
        json!({}),
    );
    let lib = FakeLibrary::new(vec![portal(), unknown]);
    let xml = metadata_xml(&[portal_2(), portal_2_x360(), kh3()], &[]);
    let (download, downloads) = download_of(Some(zip_of(&[("Metadata.xml", &xml)])));
    let progress: Arc<Mutex<Vec<PlayersProgress>>> = Arc::default();
    let seen = progress.clone();
    run_once(LocalPlayersDeps {
        on_progress: Some(Arc::new(move |p| seen.lock().push(p))),
        ..deps(&lib, dir.path(), &download, NOW)
    })
    .await;
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    assert_eq!(
        lib.players("portal"),
        Some((Some(2), Some(true), Some(914)))
    );
    assert_eq!(lib.players("u"), None);
    let index: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join(LAUNCHBOX_INDEX_FILE)).unwrap())
            .unwrap();
    assert_eq!(index["games"].as_array().unwrap().len(), 3);
    assert_eq!(index["builtAt"], NOW_ISO);
    assert!(!dir.path().join("launchbox-metadata.zip.part").exists());
    // The bar shows while the index is read (download updates are throttled to two a second), then clears.
    let progress = progress.lock().clone();
    assert!(progress
        .iter()
        .any(|p| p.stage == PlayersProgressStage::Reading && p.total > 0));
    assert_eq!(progress.last().map(|p| p.total), Some(0));

    // A new start reads the index from disk: no download within the month, nothing rewritten.
    lib.applied.lock().clear();
    run_once(deps(&lib, dir.path(), &download, NOW + 1000)).await;
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    assert!(lib.applied.lock().is_empty());

    // A month later, a fresh download.
    run_once(deps(
        &lib,
        dir.path(),
        &download,
        NOW + LAUNCHBOX_INDEX_TTL_MS,
    ))
    .await;
    assert_eq!(downloads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn writes_quietly_and_tells_the_library_once_for_the_whole_pass() {
    let dir = temp_dir();
    let games = (0..3)
        .map(|i| {
            make_game(
                &format!("g{i}"),
                json!({ "title": "Portal 2", "externalId": "620" }),
                json!({}),
            )
        })
        .collect();
    let lib = FakeLibrary::new(games);
    write_index(dir.path(), 1);
    // PORT-NOTE: the TS download mock wrote no file, so the due rebuild failed; here it fails outright.
    let (download, _) = download_of(None);
    let changed: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let seen = changed.clone();
    run_once(LocalPlayersDeps {
        on_changed: Some(Arc::new(move |ids| seen.lock().push(ids))),
        ..deps(&lib, dir.path(), &download, NOW)
    })
    .await;
    let applied = lib.applied.lock().clone();
    assert_eq!(applied.len(), 3);
    assert!(applied
        .iter()
        .all(|(_, options)| options.quiet == Some(true)));
    assert_eq!(*changed.lock(), [["g0", "g1", "g2"]]);
}

#[tokio::test]
async fn remembers_a_failed_download_across_starts_so_a_restart_does_not_download_again() {
    let dir = temp_dir();
    let lib = FakeLibrary::new(vec![portal()]);
    let (download, downloads) = download_of(None);
    run_once(deps(&lib, dir.path(), &download, NOW)).await;
    run_once(deps(&lib, dir.path(), &download, NOW + 60_000)).await;
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    run_once(deps(&lib, dir.path(), &download, NOW + 7 * 3_600_000)).await;
    assert_eq!(downloads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn keeps_going_without_counts_when_the_download_fails_and_does_not_retry_at_once() {
    let dir = temp_dir();
    let lib = FakeLibrary::new(vec![portal()]);
    let (download, downloads) = download_of(None);
    let service = create_local_players(deps(&lib, dir.path(), &download, NOW));
    service.kick();
    service.idle().await;
    service.kick();
    service.idle().await;
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    assert_eq!(lib.players("portal"), None);
    assert!(!dir.path().join("launchbox-metadata.zip.part").exists());
}

/// Counts the "in the index from" lines of the test's thread.
struct LoadCounter(Arc<AtomicUsize>);

struct LoadVisitor<'a>(&'a AtomicUsize);

impl tracing::field::Visit for LoadVisitor<'_> {
    fn record_debug(&mut self, _field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if format!("{value:?}").contains("in the index from") {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl tracing::Subscriber for LoadCounter {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut LoadVisitor(&self.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// `vi.advanceTimersByTime(ms)`: the timers due by then have run when it returns.
async fn advance(ms: u64) {
    tokio::time::advance(Duration::from_millis(ms)).await;
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn keeps_the_lookup_while_kicks_come_and_lets_it_go_after_a_quiet_spell() {
    let dir = temp_dir();
    let lib = FakeLibrary::new(vec![portal()]);
    write_index(dir.path(), 2);
    let (download, _) = download_of(None);
    let log = create_logger("launchbox-players-test");
    let count = Arc::new(AtomicUsize::new(0));
    let _capture = tracing::subscriber::set_default(LoadCounter(count.clone()));
    let loads = || count.load(Ordering::SeqCst);
    let service = create_local_players(LocalPlayersDeps {
        log,
        ..deps(&lib, dir.path(), &download, NOW)
    });
    let kick = || async {
        service.kick();
        service.idle().await;
    };
    kick().await;
    kick().await;
    // A burst of library changes reuses the lookup: the index file is read once.
    assert_eq!(loads(), 1);
    assert_eq!(lib.players("portal").and_then(|p| p.0), Some(2));
    // A kick resets the wait.
    advance(LOOKUP_IDLE_MS - 1000).await;
    kick().await;
    advance(LOOKUP_IDLE_MS - 1000).await;
    kick().await;
    assert_eq!(loads(), 1);
    // Quiet for the whole wait: let go, read again by the next kick.
    advance(LOOKUP_IDLE_MS).await;
    kick().await;
    assert_eq!(loads(), 2);
    assert_eq!(lib.players("portal"), Some((Some(2), None, Some(914))));
    assert!(service.idle_timer_armed());
    service.dispose();
    assert!(!service.idle_timer_armed());
}

/// A library whose first write panics.
struct PanicOnce {
    library: Arc<FakeLibrary>,
    writes: AtomicUsize,
}

impl LocalPlayersLibrary for PanicOnce {
    fn games(&self) -> Vec<Game> {
        self.library.games()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.library.get_game(id)
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: LocalPlayersApplyOptions) {
        if self.writes.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("the first write fails");
        }
        self.library.apply_metadata(id, metadata, options);
    }
}

/// Not in the TS suite: the catch-all around a pass ("LaunchBox player counts failed").
#[tokio::test]
async fn a_pass_that_fails_ends_and_the_next_kick_runs_again() {
    let dir = temp_dir();
    write_index(dir.path(), 2);
    let lib = FakeLibrary::new(vec![portal()]);
    let (download, _) = download_of(None);
    let service = create_local_players(LocalPlayersDeps {
        library: Arc::new(PanicOnce {
            library: lib.clone(),
            writes: AtomicUsize::new(0),
        }),
        ..deps(&lib, dir.path(), &download, NOW)
    });
    service.kick();
    service.idle().await;
    assert_eq!(lib.players("portal"), None);
    service.kick();
    service.idle().await;
    assert_eq!(lib.players("portal").and_then(|p| p.0), Some(2));
}

#[tokio::test]
async fn clears_a_count_a_game_no_longer_matches() {
    let dir = temp_dir();
    let renamed = make_game(
        "g",
        json!({ "source": "gog", "externalId": "g", "platformId": "gog", "title": "Not Portal" }),
        json!({ "localPlayers": { "max": 2, "launchboxId": 914, "updatedAt": "T" } }),
    );
    let lib = FakeLibrary::new(vec![renamed]);
    write_index(dir.path(), 1);
    let (download, _) = download_of(None);
    run_once(deps(&lib, dir.path(), &download, NOW)).await;
    assert_eq!(
        serde_json::to_value(lib.metadata("g").local_players).unwrap(),
        json!({ "missedAt": NOW_ISO })
    );
}

// --- LaunchBox genres ------------------------------------------------------------------------------------------------------

#[test]
fn splits_the_genres_field_of_launchbox() {
    assert_eq!(
        parse_genres(Some("Action; Adventure; Horror")),
        ["Action", "Adventure", "Horror"]
    );
    assert_eq!(parse_genres(Some(" Puzzle ;; puzzle; ")), ["Puzzle"]);
    assert!(parse_genres(None).is_empty());
    assert!(parse_genres(Some("")).is_empty());
}

#[test]
fn keeps_games_with_genres_but_no_player_count_and_matches_each_want_on_its_own() {
    let mut reader = create_metadata_xml_reader();
    reader.push(&metadata_xml(&[myst(), no_count()], &[]));
    let games: Vec<LaunchBoxGame> = reader.games.values().cloned().collect();
    assert_eq!(
        serde_json::to_value(&games).unwrap(),
        json!([{ "id": 50, "name": "Myst", "platform": "Windows", "genres": ["Adventure", "Puzzle"], "year": 1993 }])
    );
    let lookup = create_lookup(&games, None);
    let myst = make_game(
        "Myst",
        json!({ "source": "gog", "platformId": "pc" }),
        json!({}),
    );
    assert_eq!(
        match_launch_box(&myst, &lookup, Some(WITH_GENRES)).map(|m| m.id),
        Some(50)
    );
    // No player count: not a player-count match.
    assert!(match_launch_box(&myst, &lookup, Some(WITH_PLAYERS)).is_none());
    assert!(match_launch_box(&myst, &lookup, None).is_none());
}

#[tokio::test]
async fn records_launchbox_genres_for_rom_games_only_and_a_miss_only_over_earlier_genres() {
    let dir = temp_dir();
    let chrono_xml = game_xml(&[
        ("Name", "Chrono Trigger"),
        ("ReleaseYear", "1995"),
        ("Genres", "Role-Playing"),
        ("DatabaseID", "60"),
        ("Platform", "Super Nintendo Entertainment System"),
    ]);
    let portal_xml = game_xml(&[
        ("Name", "Portal 2"),
        ("ReleaseYear", "2011"),
        ("MaxPlayers", "2"),
        ("Genres", "Puzzle; Platform"),
        ("DatabaseID", "914"),
        ("SteamAppId", "620"),
        ("Platform", "Windows"),
    ]);
    let xml = metadata_xml(&[myst(), chrono_xml, portal_xml], &[]);
    let on_snes = json!({ "source": "rom", "platformId": "snes" });
    let lib = FakeLibrary::new(vec![
        make_game(
            "Myst",
            json!({ "source": "gog", "platformId": "pc" }),
            json!({ "genres": ["Puzzle"] }),
        ),
        make_game(
            "Portal 2",
            json!({ "externalId": "620" }),
            json!({ "genres": ["Action"] }),
        ),
        make_game(
            "Chrono Trigger",
            on_snes.clone(),
            json!({ "genres": ["RPG"] }),
        ),
        make_game(
            "Unknown Game",
            on_snes.clone(),
            json!({ "genres": ["RPG"], "launchboxGenres": { "genres": ["Old"], "launchboxId": 3 } }),
        ),
        make_game("Never Heard Of", on_snes, json!({})),
    ]);
    let (download, _) = download_of(Some(zip_of(&[("Metadata.xml", &xml)])));
    let service = create_local_players(deps(&lib, dir.path(), &download, NOW));
    service.kick();
    service.idle().await;
    let chrono = lib.metadata("Chrono Trigger");
    let genres = chrono.launchbox_genres.expect("LaunchBox genres");
    assert_eq!(genres.genres, Some(vec!["Role-Playing".to_string()]));
    assert_eq!(genres.launchbox_id, Some(60));
    // The scraped genres stay, as the fallback.
    assert_eq!(chrono.genres, Some(vec!["RPG".to_string()]));
    // Store games (GOG here, though LaunchBox has it; Steam) keep their scraped genres.
    assert_eq!(lib.metadata("Myst").launchbox_genres, None);
    assert_eq!(lib.metadata("Portal 2").launchbox_genres, None);
    assert_eq!(lib.players("Portal 2").and_then(|p| p.0), Some(2));
    // Genres it no longer matches: a miss, so the scraped ones show again.
    assert_eq!(
        serde_json::to_value(lib.metadata("Unknown Game").launchbox_genres).unwrap(),
        json!({ "missedAt": NOW_ISO })
    );
    // Never matched: nothing written.
    assert_eq!(lib.metadata("Never Heard Of").launchbox_genres, None);
    let mut applied: Vec<String> = lib
        .applied
        .lock()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    applied.sort();
    assert_eq!(applied, ["Chrono Trigger", "Portal 2", "Unknown Game"]);
    // A second pass changes nothing.
    lib.applied.lock().clear();
    service.kick();
    service.idle().await;
    assert!(lib.applied.lock().is_empty());
}

#[tokio::test]
async fn keeps_serving_player_counts_from_an_older_index_no_genres_while_launchbox_cannot_be_reached(
) {
    let dir = temp_dir();
    write_index(dir.path(), 1);
    let lib = FakeLibrary::new(vec![
        make_game("Portal 2", json!({ "externalId": "620" }), json!({})),
        make_game(
            "Myst",
            json!({ "source": "gog", "platformId": "pc" }),
            json!({ "genres": ["Puzzle"] }),
        ),
    ]);
    let (download, downloads) = download_of(None);
    run_once(deps(&lib, dir.path(), &download, NOW)).await;
    // The new index was due at once; LaunchBox could not be reached.
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    assert_eq!(lib.players("Portal 2").and_then(|p| p.0), Some(2));
    // Nothing about genres: the scraped ones stay in use.
    let myst = lib.metadata("Myst");
    assert_eq!(myst.launchbox_genres, None);
    assert_eq!(myst.genres, Some(vec!["Puzzle".to_string()]));
}
