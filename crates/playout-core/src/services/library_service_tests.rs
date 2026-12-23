//! Port of `src/main/services/library-service.test.ts`.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::metadata_edit::{MetadataEdit, MetadataEditField};
use playout_shared::types::{
    Game, GameInstallSize, GameInstallSizeHow, GameLaunchUserData, GameMedia, GameMetadata,
    GameMetadataStatus, GameRecompInfo, GameUserData, GameUserDataPatch, GameUserPatch,
    LaunchOption, LaunchSpec, LibraryChangedPayload, LibraryChangedReason, MediaKind, OwnedGame,
    PlayOutEvent, ScannedGame, SourceId, StoreSourceId,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use super::library_service::*;
use crate::events::EventBus;
use crate::metadata_edits::cloud_overlay::MetadataCloudOverlay;
use crate::metadata_edits::remote_edits::{
    empty_remote_edits, RemoteEditsFile, RemoteEditsStore, RemoteMetadataEdits,
};
use crate::store::library_store::LibraryStore;
use crate::store::sessions_store::SessionsStore;

const PORTAL: &str = "steam:620";
const STEAM: SourceId = SourceId::Steam;
const ROM: SourceId = SourceId::Rom;
const DAY: i64 = 24 * 60 * 60 * 1000;

struct Fixture {
    _dir: tempfile::TempDir,
    service: LibraryService,
    lib_store: Arc<LibraryStore>,
    emitted: Arc<Mutex<Vec<PlayOutEvent>>>,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("playout-lib-")
            .tempdir()
            .expect("a temp dir");
        Self::open(dir).await
    }

    /// A fixture over the store files of `dir`, as a start of the app reads them.
    async fn open(dir: tempfile::TempDir) -> Self {
        let emitted: Arc<Mutex<Vec<PlayOutEvent>>> = Arc::default();
        let events = {
            let emitted = emitted.clone();
            Arc::new(EventBus::with_broadcast(move |_, event| {
                emitted.lock().push(event.clone())
            }))
        };
        let lib_store = Arc::new(LibraryStore::new(dir.path().join("library.json")));
        let sessions = Arc::new(SessionsStore::new(dir.path().join("sessions.json")));
        lib_store.load().await.expect("library");
        sessions.load().await.expect("sessions");
        Fixture {
            service: LibraryService::new(lib_store.clone(), sessions, events),
            _dir: dir,
            lib_store,
            emitted,
        }
    }

    /// A fixture with Portal 2 scanned.
    async fn with_portal() -> Self {
        let fx = Self::new().await;
        fx.scan(vec![scanned(json!({}))]);
        fx
    }

    /// `service.mergeScan('steam', scanned)`.
    fn scan(&self, scanned: Vec<ScannedGame>) -> MergeResult {
        self.service.merge_scan(STEAM, scanned, None)
    }

    fn scan_roms(&self, scanned: Vec<ScannedGame>) -> MergeResult {
        self.service.merge_scan(ROM, scanned, None)
    }

    /// `service.mergeOwned(source, owned)`.
    fn owned(&self, source: StoreSourceId, owned: Value) -> MergeOwnedResult {
        let owned: Vec<OwnedGame> = from(owned);
        self.service.merge_owned(source, &owned, None)
    }

    fn owned_steam(&self, owned: Value) -> MergeOwnedResult {
        self.owned(StoreSourceId::Steam, owned)
    }

    fn game(&self, id: &str) -> Game {
        self.service.get_game(id).expect("the game")
    }

    fn portal(&self) -> Game {
        self.game(PORTAL)
    }

    fn missing(&self, id: &str) -> bool {
        self.service.get_game(id).is_none()
    }

    /// `service.updateGame(id, patch)`.
    fn update(&self, id: &str, patch: Value) -> Game {
        self.service
            .update_game(id, from::<GameUserPatch>(patch), None)
            .expect("updated")
    }

    /// `service.updateGame(id, patch, { byUser: true })`.
    fn update_by_user(&self, id: &str, patch: Value) -> Game {
        self.service
            .update_game(
                id,
                from::<GameUserPatch>(patch),
                UpdateGameOptions {
                    by_user: Some(true),
                },
            )
            .expect("updated")
    }

    /// `service.applyMetadata(id, { metadata }, { overwrite })`.
    fn metadata(&self, id: &str, metadata: Value, overwrite: bool) -> Game {
        self.service
            .apply_metadata(
                id,
                ApplyMetadataUpdate {
                    metadata: Some(from(metadata)),
                    ..Default::default()
                },
                ApplyMetadataOptions {
                    overwrite: Some(overwrite),
                    ..Default::default()
                },
            )
            .expect("applied")
    }

    /// The payloads of 'library:changed' so far.
    fn changes(&self) -> Vec<LibraryChangedPayload> {
        self.emitted
            .lock()
            .iter()
            .filter_map(|event| match event {
                PlayOutEvent::LibraryChanged(payload) => Some(payload.clone()),
                _ => None,
            })
            .collect()
    }

    /// The names of the events so far, which are then forgotten.
    fn take_emitted(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.emitted.lock())
            .iter()
            .map(|event| event.name().as_str())
            .collect()
    }

    fn play(&self, id: &str, minutes: Option<i64>) {
        let session = self.service.begin_session(id);
        self.service.end_session(&session, minutes);
    }
}

fn from<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("a value of the type")
}

fn to(value: &impl Serialize) -> Value {
    serde_json::to_value(value).expect("serializable")
}

/// `expect(actual).toMatchObject(expected)`; a `null` in `expected` also stands for a field that is absent.
#[track_caller]
fn assert_match(actual: &impl Serialize, expected: Value) {
    fn matches(actual: &Value, expected: &Value) -> bool {
        match (actual, expected) {
            (Value::Object(actual), Value::Object(expected)) => expected
                .iter()
                .all(|(key, value)| matches(actual.get(key).unwrap_or(&Value::Null), value)),
            (Value::Array(actual), Value::Array(expected)) => {
                actual.len() == expected.len()
                    && actual.iter().zip(expected).all(|(a, e)| matches(a, e))
            }
            _ => actual == expected,
        }
    }
    let actual = to(actual);
    assert!(
        matches(&actual, &expected),
        "{actual:#}\n\ndoes not match\n\n{expected:#}"
    );
}

#[track_caller]
fn assert_counts(result: &MergeResult, added: usize, updated: usize, removed: usize) {
    assert_eq!(
        (result.added, result.updated, result.removed),
        (added, updated, removed)
    );
}

#[track_caller]
fn assert_owned_counts(result: &MergeOwnedResult, added: usize, updated: usize, removed: usize) {
    assert_eq!(
        (result.added, result.updated, result.removed),
        (added, updated, removed)
    );
}

fn scanned(overrides: Value) -> ScannedGame {
    let mut game = json!({
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "installDir": "C:\\Steam\\steamapps\\common\\Portal 2",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "installDir", "installDir": "C:\\Steam\\steamapps\\common\\Portal 2" }
    });
    for (key, value) in overrides.as_object().expect("an object") {
        game[key] = value.clone();
    }
    from(game)
}

fn tf2() -> ScannedGame {
    scanned(json!({ "externalId": "440", "title": "TF2" }))
}

/// A PS2 image in the ROM folder.
fn iso(name: &str) -> ScannedGame {
    let path = format!("D:\\ROMs\\ps2\\{name}.iso");
    scanned(json!({
        "source": "rom",
        "externalId": format!("ps2/{name}.iso"),
        "platformId": "ps2",
        "title": name,
        "romPath": path,
        "launch": { "kind": "emulator", "systemId": "ps2", "romPath": path },
        "tracking": { "mode": "spawned" }
    }))
}

fn iso_at(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .expect("a date")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn ms_of(iso: &str) -> i64 {
    DateTime::parse_from_rfc3339(iso)
        .expect("a date")
        .timestamp_millis()
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn ids(list: &[&str]) -> HashSet<String> {
    list.iter().map(|id| id.to_string()).collect()
}

fn update_event(id: &str) -> LibraryChangedPayload {
    LibraryChangedPayload {
        reason: LibraryChangedReason::Update,
        game_ids: Some(vec![id.to_string()]),
        moved_to: None,
    }
}

mod merge_scan {
    use super::*;

    #[tokio::test]
    async fn adds_new_games_with_stable_ids_and_marks_missing_ones_uninstalled() {
        let fx = Fixture::new().await;
        let first = fx.scan(vec![
            scanned(json!({})),
            scanned(json!({ "externalId": "440", "title": "Team Fortress 2" })),
        ]);
        assert_counts(&first, 2, 0, 0);
        assert_eq!(fx.portal().title, "Portal 2");
        assert_eq!(fx.portal().sort_title, "portal 2");

        let renamed = || vec![scanned(json!({ "title": "Portal 2 (renamed)" }))];
        assert_counts(&fx.scan(renamed()), 0, 1, 1);
        assert!(!fx.game("steam:440").installed);
        assert_eq!(fx.portal().title, "Portal 2 (renamed)");
        assert_eq!(fx.changes().len(), 2);
        // A scan that finds exactly what the library has (the tracker's confirming scan): nothing counted, no event.
        assert_counts(&fx.scan(renamed()), 0, 0, 0);
        assert_eq!(fx.changes().len(), 2);
    }

    #[tokio::test]
    async fn preserves_user_data_play_time_and_metadata_across_rescans() {
        let fx = Fixture::with_portal().await;
        fx.update(
            PORTAL,
            json!({ "favorite": true, "user": { "titleOverride": "My Portal" } }),
        );
        fx.service
            .apply_metadata(
                PORTAL,
                ApplyMetadataUpdate {
                    metadata: Some(from(json!({ "description": "d", "genres": ["Puzzle"] }))),
                    media: Some(from(json!({ "cover": "media://cache/x/cover.jpg" }))),
                    status: Some(GameMetadataStatus::Done),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        fx.play(PORTAL, None);
        fx.scan(vec![scanned(json!({ "storePlaytimeMinutes": 600 }))]);
        let g = fx.portal();
        assert!(g.favorite);
        assert_eq!(g.user.title_override.as_deref(), Some("My Portal"));
        assert_eq!(g.metadata.description.as_deref(), Some("d"));
        assert_eq!(g.media.cover.as_deref(), Some("media://cache/x/cover.jpg"));
        assert_eq!(g.metadata_status, GameMetadataStatus::Done);
        assert_eq!(g.play_count, 1);
        assert_eq!(g.store_playtime_minutes, Some(600));
        assert!(g.last_played.is_some_and(|at| !at.is_empty()));
    }

    #[tokio::test]
    async fn sets_and_clears_the_completed_mark_and_the_preferred_copy() {
        let fx = Fixture::with_portal().await;
        fx.update(
            PORTAL,
            json!({ "completed": true, "user": { "preferredCopy": true } }),
        );
        let g = fx.portal();
        assert_eq!(g.completed, Some(true));
        assert_eq!(g.user.preferred_copy, Some(true));
        // `false` removes the flags rather than storing them; `null` clears the user field too.
        fx.update(
            PORTAL,
            json!({ "completed": false, "user": { "preferredCopy": false } }),
        );
        let g = fx.portal();
        assert_eq!(g.completed, None);
        assert_eq!(g.user.preferred_copy, None);
        fx.update(PORTAL, json!({ "user": { "preferredCopy": true } }));
        fx.update(PORTAL, json!({ "user": { "preferredCopy": null } }));
        assert_eq!(fx.portal().user.preferred_copy, None);
    }

    #[tokio::test]
    async fn hashes_rom_ids_from_the_relative_path_and_does_not_touch_other_sources() {
        let fx = Fixture::with_portal().await;
        let rom = scanned(json!({
            "source": "rom",
            "externalId": "snes/Super Mario World (USA).sfc",
            "platformId": "snes",
            "title": "Super Mario World",
            "launch": {
                "kind": "emulator",
                "systemId": "snes",
                "romPath": "D:\\ROMs\\snes\\Super Mario World (USA).sfc"
            },
            "tracking": { "mode": "spawned" }
        }));
        let r = fx.scan_roms(vec![rom.clone()]);
        assert_eq!(r.added, 1);
        let hash = r.new_game_ids[0]
            .strip_prefix("rom:snes:")
            .expect("a ROM id");
        assert_eq!(hash.len(), 16);
        assert!(hash
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        assert!(fx.portal().installed);
        assert!(fx.scan_roms(vec![rom]).new_game_ids.is_empty());
    }

    #[tokio::test]
    async fn removes_a_deleted_rom_nothing_is_kept_for_and_greys_out_one_with_history_or_user_state(
    ) {
        let fx = Fixture::new().await;
        let rom = |name: &str| {
            scanned(json!({
                "source": "rom",
                "externalId": format!("snes/{name}.sfc"),
                "platformId": "snes",
                "title": name,
                "launch": {
                    "kind": "emulator",
                    "systemId": "snes",
                    "romPath": format!("D:\\ROMs\\snes\\{name}.sfc")
                },
                "tracking": { "mode": "spawned" }
            }))
        };
        let first = fx.scan_roms(vec![rom("Fresh"), rom("Played"), rom("Faved"), rom("Kept")]);
        let [fresh, played, faved, kept] = &first.new_game_ids[..] else {
            panic!("four new games");
        };
        fx.play(played, None);
        fx.update(faved, json!({ "favorite": true }));
        fx.service
            .apply_metadata(
                kept,
                ApplyMetadataUpdate {
                    metadata: Some(from(json!({ "description": "d" }))),
                    status: Some(GameMetadataStatus::Done),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        let second = fx.scan_roms(vec![rom("Kept"), rom("New")]);
        assert_eq!((second.added, second.removed), (1, 3));
        assert!(fx.missing(fresh));
        assert!(!fx.game(played).installed);
        assert!(!fx.game(faved).installed);
        // The ROM still on disk keeps its scraped metadata and is not queued again.
        assert_match(
            &fx.game(kept),
            json!({ "installed": true, "metadataStatus": "done" }),
        );
        assert_eq!(second.new_game_ids.len(), 1);
    }

    #[tokio::test]
    async fn keeps_a_never_played_rom_card_not_installed_when_its_file_is_gone_but_a_recompilation_of_it_is_installed(
    ) {
        let fx = Fixture::new().await;
        let rom = scanned(json!({
            "source": "rom",
            "externalId": "ps4/Gravity Rush 2/eboot.bin",
            "platformId": "ps4",
            "title": "Gravity Rush 2",
            "launch": {
                "kind": "emulator",
                "systemId": "ps4",
                "romPath": "D:\\ROMs\\ps4\\Gravity Rush 2\\eboot.bin"
            },
            "tracking": { "mode": "spawned" }
        }));
        let id = fx.scan_roms(vec![rom]).new_game_ids.remove(0);
        fx.metadata(
            &id,
            json!({
                "recomp": {
                    "titleKey": "ps4:gravityrush2",
                    "count": 1,
                    "installed": ["github:a/gr2port"],
                    "preferred": "github:a/gr2port",
                    "updatedAt": ""
                }
            }),
            false,
        );
        // Its files were moved into the recompilation's folder: the card stays (Play starts the recompilation).
        fx.scan_roms(vec![]);
        assert!(!fx.game(&id).installed);
    }

    #[tokio::test]
    async fn keeps_a_card_whose_disc_image_went_to_the_recycle_bin_for_its_recompilation_until_its_file_is_back(
    ) {
        let fx = Fixture::new().await;
        let id = fx.scan_roms(vec![iso("Okami")]).new_game_ids.remove(0);
        fx.update(&id, json!({ "favorite": true }));
        assert!(fx
            .service
            .mark_rom_removed("steam:nothing", "github:a/b", None)
            .is_none());
        let kept = fx
            .service
            .mark_rom_removed(&id, "github:okami/recomp", Some("2026-11-18T00:00:00.000Z"))
            .expect("kept");
        assert_match(
            &kept,
            json!({
                "installed": true,
                "favorite": true,
                "romRemoved": {
                    "at": "2026-11-18T00:00:00.000Z",
                    "recompId": "github:okami/recomp",
                    "romPath": "D:\\ROMs\\ps2\\Okami.iso"
                }
            }),
        );
        assert_eq!(kept.rom_path, None);
        // Its launch names no file either (the PCSX2 list and the ROM launcher read it).
        assert_eq!(
            to(&kept.launch),
            json!({ "kind": "emulator", "systemId": "ps2", "romPath": "" })
        );
        // Rescans without the file neither remove nor grey it out.
        assert_eq!(fx.scan_roms(vec![]).removed, 0);
        assert!(fx.game(&id).installed);
        assert!(fx.game(&id).rom_removed.is_some());
        // The file restored from the Recycle Bin: an ordinary ROM card again.
        fx.scan_roms(vec![iso("Okami")]);
        let back = fx.game(&id);
        assert_eq!(back.rom_removed, None);
        assert_match(
            &back,
            json!({
                "launch": { "romPath": "D:\\ROMs\\ps2\\Okami.iso" },
                "romPath": "D:\\ROMs\\ps2\\Okami.iso"
            }),
        );
        // A kept card the user removes stays removed (nothing brings it back without its file).
        fx.service
            .mark_rom_removed(&id, "github:okami/recomp", None);
        fx.service.remove_game(&id);
        fx.scan_roms(vec![]);
        assert!(fx.missing(&id));
    }

    #[tokio::test]
    async fn restore_rom_removed_puts_a_kept_card_back_exactly_as_it_was() {
        let fx = Fixture::new().await;
        let id = fx.scan_roms(vec![iso("Okami")]).new_game_ids.remove(0);
        // PORT-NOTE: added a measured size, so its way back is covered too.
        fx.service
            .set_install_sizes(&[(id.clone(), size(5, GameInstallSizeHow::File, None, 0))]);
        let before = fx.game(&id);
        assert!(fx.service.restore_rom_removed(&id).is_none());
        let kept = fx
            .service
            .mark_rom_removed(&id, "github:okami/recomp", None)
            .expect("kept");
        assert_eq!(kept.install_size, None);
        fx.emitted.lock().clear();
        let back = fx.service.restore_rom_removed(&id).expect("restored");
        assert_eq!(back.rom_removed, None);
        assert_eq!(back.rom_path, before.rom_path);
        assert_eq!(back.launch, before.launch);
        assert_eq!(back.install_size, before.install_size);
        assert_eq!(fx.changes(), vec![update_event(&id)]);
    }

    #[tokio::test]
    async fn does_not_overwrite_existing_metadata_unless_asked() {
        let fx = Fixture::with_portal().await;
        fx.metadata(PORTAL, json!({ "description": "first" }), false);
        fx.metadata(
            PORTAL,
            json!({ "description": "second", "developers": ["Valve"] }),
            false,
        );
        assert_match(
            &fx.portal().metadata,
            json!({ "description": "first", "developers": ["Valve"] }),
        );
        fx.metadata(PORTAL, json!({ "description": "third" }), true);
        assert_eq!(fx.portal().metadata.description.as_deref(), Some("third"));
    }

    #[tokio::test]
    async fn takes_the_stores_date_added_for_a_new_owned_game_and_for_one_already_in_the_library() {
        let fx = Fixture::new().await;
        // Installed and found by a scan first: dated the day PlayOut saw it.
        fx.scan(vec![scanned(json!({}))]);
        let seen = fx.portal().added_at;
        fx.owned_steam(json!([
            { "externalId": "620", "title": "Portal 2", "acquiredAt": "2011-04-27T00:00:00.000Z" },
            { "externalId": "9", "title": "Bought last week", "acquiredAt": "2026-11-15T12:00:00.000Z" },
            { "externalId": "10", "title": "No date from the store" }
        ]));
        assert_eq!(fx.portal().added_at, "2011-04-27T00:00:00.000Z");
        assert_ne!(fx.portal().added_at, seen);
        assert_eq!(fx.game("steam:9").added_at, "2026-11-15T12:00:00.000Z");
        let undated = fx.game("steam:10").added_at;
        assert!(ms_of(&undated) > ms_of("2026-11-15T12:00:00.000Z"));
        // A later import without the date (Steam did not answer) keeps what is known; the same date changes nothing.
        let again = fx.owned_steam(json!([
            { "externalId": "620", "title": "Portal 2" },
            { "externalId": "9", "title": "Bought last week", "acquiredAt": "2026-11-15T12:00:00.000Z" },
            { "externalId": "10", "title": "No date from the store" }
        ]));
        assert_eq!(again.updated, 0);
        assert_eq!(fx.portal().added_at, "2011-04-27T00:00:00.000Z");
        assert_eq!(fx.game("steam:10").added_at, undated);
    }

    #[tokio::test]
    async fn never_sets_or_clears_owned() {
        let fx = Fixture::new().await;
        fx.owned_steam(json!([{ "externalId": "620", "title": "Portal 2" }]));
        fx.scan(vec![scanned(json!({}))]);
        assert_match(&fx.portal(), json!({ "installed": true, "owned": true }));
        fx.scan(vec![]);
        assert_match(&fx.portal(), json!({ "installed": false, "owned": true }));
    }

    #[tokio::test]
    async fn reports_provider_art_only_for_kinds_the_game_still_lacks() {
        let fx = Fixture::new().await;
        let cover = "C:\\Steam\\appcache\\librarycache\\620\\library_600x900.jpg";
        let hero = "C:\\Steam\\appcache\\librarycache\\620\\library_hero.jpg";
        let game = || {
            vec![scanned(
                json!({ "localMedia": { "cover": cover, "hero": hero } }),
            )]
        };
        let seed = |kind: MediaKind, path: &str| LocalMediaImport {
            game_id: PORTAL.to_string(),
            kind,
            path: path.to_string(),
        };
        assert_eq!(
            fx.scan(game()).local_media,
            vec![seed(MediaKind::Cover, cover), seed(MediaKind::Hero, hero)]
        );
        fx.service.set_media(
            PORTAL,
            MediaKind::Cover,
            Some("media://cache/steam_620/cover.jpg?v=1"),
        );
        fx.update(
            PORTAL,
            json!({ "user": { "customMedia": { "hero": "C:\\art\\hero.png" } } }),
        );
        // The tracker's confirming scan reports the same files: neither is a seed any more.
        assert_eq!(fx.scan(game()).local_media, vec![]);
    }

    #[tokio::test]
    async fn clears_one_custom_kind_so_automated_art_can_land_there_again() {
        let fx = Fixture::with_portal().await;
        fx.update(
            PORTAL,
            json!({
                "user": { "customMedia": { "cover": "C:\\art\\cover.png", "hero": "C:\\art\\hero.png" } }
            }),
        );
        fx.service
            .clear_custom_media(PORTAL, MediaKind::Cover)
            .unwrap();
        assert_eq!(
            to(&fx.portal().user.custom_media),
            json!({ "hero": "C:\\art\\hero.png" })
        );
        fx.service
            .apply_metadata(
                PORTAL,
                ApplyMetadataUpdate {
                    media: Some(GameMedia {
                        cover: Some("media://cache/steam_620/cover.jpg".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(
            fx.portal().media.cover.as_deref(),
            Some("media://cache/steam_620/cover.jpg")
        );
        fx.service
            .clear_custom_media(PORTAL, MediaKind::Hero)
            .unwrap();
        assert_eq!(fx.portal().user.custom_media, None);
        let err = fx
            .service
            .clear_custom_media("steam:missing", MediaKind::Cover)
            .unwrap_err();
        assert!(err.to_string().contains("Unknown game"));
    }

    #[tokio::test]
    async fn keeps_custom_media_over_scraped_media() {
        let fx = Fixture::with_portal().await;
        fx.update(
            PORTAL,
            json!({ "user": { "customMedia": { "cover": "C:\\art\\cover.png" } } }),
        );
        fx.service.set_media(
            PORTAL,
            MediaKind::Cover,
            Some("media://cache/steam_620/cover.png"),
        );
        fx.service
            .apply_metadata(
                PORTAL,
                ApplyMetadataUpdate {
                    media: Some(from(json!({
                        "cover": "media://cache/steam_620/cover.jpg",
                        "hero": "media://cache/steam_620/hero.jpg"
                    }))),
                    ..Default::default()
                },
                ApplyMetadataOptions {
                    overwrite: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            to(&fx.portal().media),
            json!({
                "cover": "media://cache/steam_620/cover.png",
                "hero": "media://cache/steam_620/hero.jpg"
            })
        );
    }
}

mod sync_store_hidden {
    use super::*;

    #[tokio::test]
    async fn follows_the_store_when_it_hides_and_shows_a_game() {
        let fx = Fixture::with_portal().await;
        assert_eq!(fx.service.sync_store_hidden(STEAM, &ids(&["620"])), 1);
        assert!(fx.portal().hidden);
        assert_eq!(fx.portal().hidden_by_store, Some(true));
        assert_eq!(fx.service.sync_store_hidden(STEAM, &ids(&[])), 1);
        assert!(!fx.portal().hidden);
        assert_eq!(fx.portal().hidden_by_store, None);
    }

    #[tokio::test]
    async fn keeps_a_game_the_user_showed_again_until_the_store_changes_its_mind() {
        let fx = Fixture::with_portal().await;
        fx.service.sync_store_hidden(STEAM, &ids(&["620"]));
        fx.update(PORTAL, json!({ "hidden": false }));
        assert_eq!(fx.service.sync_store_hidden(STEAM, &ids(&["620"])), 0);
        assert!(!fx.portal().hidden);
    }

    #[tokio::test]
    async fn does_not_count_a_store_hidden_game_as_user_state_when_the_owned_list_drops_it() {
        let fx = Fixture::with_portal().await;
        fx.owned_steam(json!([{ "externalId": "9", "title": "Owned only" }]));
        fx.service.sync_store_hidden(STEAM, &ids(&["9"]));
        assert_eq!(fx.owned_steam(json!([])).removed, 1);
        assert!(fx.missing("steam:9"));
    }

    #[tokio::test]
    async fn keeps_a_store_hidden_game_the_user_showed_again_when_the_owned_list_drops_it() {
        let fx = Fixture::with_portal().await;
        fx.owned_steam(json!([{ "externalId": "9", "title": "Owned only" }]));
        fx.service.sync_store_hidden(STEAM, &ids(&["9"]));
        fx.update("steam:9", json!({ "hidden": false }));
        assert_eq!(fx.owned_steam(json!([])).removed, 0);
    }

    #[tokio::test]
    async fn leaves_a_game_the_user_hid_here_alone() {
        let fx = Fixture::with_portal().await;
        fx.update(PORTAL, json!({ "hidden": true }));
        assert_eq!(fx.service.sync_store_hidden(STEAM, &ids(&[])), 0);
        assert!(fx.portal().hidden);
    }

    #[tokio::test]
    async fn does_not_touch_other_sources_survives_a_rescan_and_only_announces_real_changes() {
        let fx = Fixture::with_portal().await;
        fx.take_emitted();
        assert_eq!(
            fx.service.sync_store_hidden(SourceId::Epic, &ids(&["620"])),
            0
        );
        assert!(!fx.portal().hidden);
        assert!(fx.emitted.lock().is_empty());
        fx.service.sync_store_hidden(STEAM, &ids(&["620"]));
        assert_eq!(
            fx.changes(),
            vec![LibraryChangedPayload {
                reason: LibraryChangedReason::Update,
                game_ids: None,
                moved_to: None
            }]
        );
        fx.scan(vec![scanned(json!({}))]);
        assert!(fx.portal().hidden);
    }
}

fn batch_item(game_id: &str, kind: MediaKind) -> MediaBatchItem {
    MediaBatchItem {
        game_id: game_id.to_string(),
        kind,
        url: None,
        source: None,
        quality: None,
        missing: None,
    }
}

fn landed(game_id: &str, kind: MediaKind, url: &str, source: Option<&str>) -> MediaBatchItem {
    MediaBatchItem {
        url: Some(url.to_string()),
        source: source.map(str::to_string),
        ..batch_item(game_id, kind)
    }
}

fn missed(game_id: &str, kind: MediaKind, url: &str) -> MediaBatchItem {
    MediaBatchItem {
        missing: Some(url.to_string()),
        ..batch_item(game_id, kind)
    }
}

mod set_media_batch {
    use super::*;

    #[tokio::test]
    async fn writes_landed_art_with_its_attribution_skips_custom_kinds_and_records_misses() {
        let fx = Fixture::new().await;
        fx.scan(vec![scanned(json!({})), tf2()]);
        fx.update(
            "steam:440",
            json!({ "user": { "customMedia": { "cover": "C:\\art\\own.png" } } }),
        );
        let custom = "media://cache/steam_440/custom-cover.png?v=1";
        fx.service
            .set_media("steam:440", MediaKind::Cover, Some(custom));
        let before = fx.changes().len();
        fx.service.set_media_batch(
            &[
                missed(
                    PORTAL,
                    MediaKind::Cover,
                    "https://cdn/620/library_600x900_2x.jpg",
                ),
                missed(
                    PORTAL,
                    MediaKind::Cover,
                    "https://cdn/620/library_600x900.jpg",
                ),
                missed(
                    PORTAL,
                    MediaKind::Cover,
                    "https://cdn/620/library_600x900.jpg",
                ),
                landed(
                    PORTAL,
                    MediaKind::Hero,
                    "media://cache/steam_620/hero.jpg?v=1",
                    Some("steam-cdn"),
                ),
                // A download that was in flight when the user chose a file: ignored.
                landed(
                    "steam:440",
                    MediaKind::Cover,
                    "media://cache/steam_440/cover.jpg?v=1",
                    Some("steam-cdn"),
                ),
                landed("steam:999", MediaKind::Cover, "media://cache/x", None),
            ],
            None,
        );
        assert_eq!(fx.changes().len(), before + 1);
        let portal = fx.portal();
        assert_eq!(
            to(&portal.media),
            json!({ "hero": "media://cache/steam_620/hero.jpg?v=1" })
        );
        assert_eq!(
            to(&portal.metadata.sources),
            json!({
                "art:cover:missing":
                    "https://cdn/620/library_600x900_2x.jpg https://cdn/620/library_600x900.jpg",
                "art:hero": "steam-cdn"
            })
        );
        assert_eq!(
            missing_art_urls(&portal, MediaKind::Cover),
            vec![
                "https://cdn/620/library_600x900_2x.jpg",
                "https://cdn/620/library_600x900.jpg"
            ]
        );
        assert_eq!(fx.game("steam:440").media.cover.as_deref(), Some(custom));
        assert_eq!(fx.game("steam:440").metadata.sources, None);
        // A landed cover clears the memo of the misses before it.
        fx.service.set_media_batch(
            &[landed(
                PORTAL,
                MediaKind::Cover,
                "media://cache/steam_620/cover.png?v=2",
                Some("steamgriddb"),
            )],
            None,
        );
        assert_eq!(
            to(&fx.portal().metadata.sources),
            json!({ "art:cover": "steamgriddb", "art:hero": "steam-cdn" })
        );
    }

    #[tokio::test]
    async fn apply_metadata_can_write_quietly_for_callers_that_coalesce_their_own_events() {
        let fx = Fixture::with_portal().await;
        let before = fx.changes().len();
        fx.service
            .apply_metadata(
                PORTAL,
                ApplyMetadataUpdate {
                    metadata: Some(from(json!({ "description": "d" }))),
                    ..Default::default()
                },
                ApplyMetadataOptions {
                    quiet: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(fx.changes().len(), before);
        assert_eq!(fx.portal().metadata.description.as_deref(), Some("d"));
    }
}

mod merge_owned {
    use super::*;

    fn seed(kind: MediaKind, url: &str) -> RemoteMediaImport {
        RemoteMediaImport {
            game_id: PORTAL.to_string(),
            kind,
            url: url.to_string(),
        }
    }

    #[tokio::test]
    async fn does_not_report_a_store_url_that_answered_404_in_an_earlier_run() {
        let fx = Fixture::new().await;
        fx.owned_steam(json!([
            { "externalId": "620", "title": "Portal 2", "coverUrl": "https://cdn/620/cover.jpg" }
        ]));
        fx.service.set_media_batch(
            &[missed(
                PORTAL,
                MediaKind::Cover,
                "https://cdn/620/cover.jpg",
            )],
            None,
        );
        let again = fx.owned_steam(json!([{
            "externalId": "620",
            "title": "Portal 2",
            "coverUrl": "https://cdn/620/cover.jpg",
            "heroUrl": "https://cdn/620/hero.jpg"
        }]));
        assert_eq!(
            again.remote_media,
            vec![seed(MediaKind::Hero, "https://cdn/620/hero.jpg")]
        );
    }

    #[tokio::test]
    async fn creates_greyed_records_with_the_install_uri_and_reports_remote_art() {
        let fx = Fixture::new().await;
        let result = fx.owned_steam(json!([
            {
                "externalId": "620",
                "title": "Portal 2",
                "coverUrl": "https://cdn/620/cover.jpg",
                "heroUrl": "https://cdn/620/hero.jpg",
                "storePlaytimeMinutes": 90,
                "releaseDate": "2011-04-18",
                "developer": "Valve",
                "extra": { "steamAppId": 620 }
            },
            { "externalId": "620", "title": "duplicate" },
            { "externalId": " ", "title": "blank id" }
        ]));
        assert_owned_counts(&result, 1, 0, 0);
        assert_eq!(result.new_game_ids, vec![PORTAL]);
        assert_eq!(
            result.remote_media,
            vec![
                seed(MediaKind::Cover, "https://cdn/620/cover.jpg"),
                seed(MediaKind::Hero, "https://cdn/620/hero.jpg")
            ]
        );
        let game = fx.portal();
        assert_match(
            &game,
            json!({
                "installed": false,
                "owned": true,
                "platformId": "steam",
                "launch": { "kind": "uri", "uri": "steam://install/620" },
                "tracking": { "mode": "none" },
                "storePlaytimeMinutes": 90,
                "metadata": { "releaseDate": "2011-04-18", "developers": ["Valve"] },
                "extra": { "steamAppId": 620 }
            }),
        );
        assert_eq!(game.install_dir, None);
        assert_eq!(fx.changes().len(), 1);
        // Nothing changed: not counted, no event (the confirming scans would otherwise refetch every 10 s).
        let same = fx.owned_steam(json!([
            { "externalId": "620", "title": "Portal 2", "extra": { "steamAppId": 620 } }
        ]));
        assert_owned_counts(&same, 0, 0, 0);
        assert_eq!(fx.changes().len(), 1);
    }

    #[tokio::test]
    async fn never_deletes_a_record_the_user_touched_or_a_tracked_install_only_owned_clears() {
        let fx = Fixture::new().await;
        fx.owned_steam(json!([
            { "externalId": "1", "title": "Favourite" },
            { "externalId": "2", "title": "Hidden" },
            { "externalId": "3", "title": "Renamed" },
            { "externalId": "4", "title": "Custom art" },
            { "externalId": "5", "title": "Installing" },
            { "externalId": "6", "title": "Plain" },
            { "externalId": "7", "title": "Completed" },
            { "externalId": "8", "title": "Preferred copy" }
        ]));
        fx.update("steam:1", json!({ "favorite": true }));
        fx.update("steam:2", json!({ "hidden": true }));
        fx.update("steam:3", json!({ "user": { "titleOverride": "Mine" } }));
        fx.update(
            "steam:4",
            json!({ "user": { "customMedia": { "cover": "media://x" } } }),
        );
        fx.update("steam:7", json!({ "completed": true }));
        fx.update("steam:8", json!({ "user": { "preferredCopy": true } }));
        // A store hiccup answers with nothing: every record loses `owned`, only the plain one disappears.
        let result = fx.service.merge_owned(
            StoreSourceId::Steam,
            &[],
            MergeOwnedOptions {
                keep_ids: Some(ids(&["steam:5"])),
            },
        );
        assert_owned_counts(&result, 0, 0, 1);
        assert!(fx.missing("steam:6"));
        for id in [
            "steam:1", "steam:2", "steam:3", "steam:4", "steam:5", "steam:7", "steam:8",
        ] {
            assert_match(&fx.game(id), json!({ "owned": false, "installed": false }));
        }
        assert!(fx.game("steam:1").favorite);
        // The next successful import restores `owned` on the same records (the flags survive).
        fx.owned_steam(json!([{ "externalId": "1", "title": "Favourite" }]));
        assert_match(
            &fx.game("steam:1"),
            json!({ "owned": true, "favorite": true }),
        );
    }

    #[tokio::test]
    async fn folds_an_ea_owned_game_onto_the_installed_record_keyed_by_another_content_id_or_the_offer_id(
    ) {
        let fx = Fixture::new().await;
        fx.service.merge_scan(
            SourceId::Ea,
            [
                scanned(json!({
                    "source": "ea",
                    "externalId": "1013894",
                    "platformId": "ea",
                    "title": "Battlefield 4",
                    "installDir": "C:\\Games\\Battlefield 4",
                    "launch": { "kind": "uri", "uri": "origin2://game/launch?offerIds=1013894" },
                    "extra": { "contentIds": "1013894;1018201", "eaOfferId": "Origin.OFR.50.0001139" }
                })),
                scanned(json!({
                    "source": "ea",
                    "externalId": "path:abc123",
                    "platformId": "ea",
                    "title": "Need for Speed",
                    "installDir": "C:\\Games\\NFS",
                    "launch": { "kind": "uri", "uri": "origin2://library/open" },
                    "extra": { "eaOfferId": "Origin.OFR.50.0002222" }
                })),
            ],
            None,
        );
        let result = fx.owned(
            StoreSourceId::Ea,
            json!([
                { "externalId": "1018201", "title": "Battlefield 4 (edition)", "extra": { "eaOfferId": "x" } },
                { "externalId": "77", "title": "Need for Speed", "extra": { "eaOfferId": "Origin.OFR.50.0002222" } }
            ]),
        );
        assert_eq!(result.added, 0);
        let games = fx.service.games();
        assert_eq!(games.iter().filter(|g| g.source == SourceId::Ea).count(), 2);
        for id in ["ea:1013894", "ea:path:abc123"] {
            assert_match(&fx.game(id), json!({ "installed": true, "owned": true }));
        }
    }

    #[tokio::test]
    async fn flags_an_installed_game_as_owned_without_touching_the_manifest_facts() {
        let fx = Fixture::new().await;
        fx.scan(vec![scanned(json!({
            "storePlaytimeMinutes": 100,
            "lastPlayed": "2026-01-01T00:00:00.000Z"
        }))]);
        let result = fx.owned_steam(json!([{
            "externalId": "620",
            "title": "Portal 2 (store title)",
            "storePlaytimeMinutes": 50,
            "lastPlayedAt": "2026-06-01T00:00:00.000Z",
            "extra": { "fromStore": true }
        }]));
        assert_owned_counts(&result, 0, 1, 0);
        assert_match(
            &fx.portal(),
            json!({
                "installed": true,
                "owned": true,
                "title": "Portal 2",
                "installDir": "C:\\Steam\\steamapps\\common\\Portal 2",
                "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
                "storePlaytimeMinutes": 100,
                "lastPlayed": "2026-06-01T00:00:00.000Z",
                "extra": { "fromStore": true }
            }),
        );
        fx.owned_steam(json!([
            { "externalId": "620", "title": "x", "storePlaytimeMinutes": 200 }
        ]));
        assert_eq!(fx.portal().store_playtime_minutes, Some(200));
    }

    #[tokio::test]
    async fn clears_owned_for_unlisted_games_and_removes_the_ones_that_existed_only_because_of_the_account(
    ) {
        let fx = Fixture::new().await;
        fx.scan(vec![tf2()]);
        fx.owned_steam(json!([
            { "externalId": "440", "title": "TF2" },
            { "externalId": "620", "title": "Portal 2" },
            { "externalId": "70", "title": "Half-Life" },
            { "externalId": "220", "title": "Half-Life 2" }
        ]));
        // 70 was played through PlayOut (a session), 220 was installed once: both stay.
        fx.play("steam:70", None);
        fx.service.merge_scan(
            STEAM,
            [scanned(
                json!({ "externalId": "220", "title": "Half-Life 2" }),
            )],
            MergeScanOptions {
                mark_missing: Some(false),
                ..Default::default()
            },
        );
        fx.scan(vec![tf2()]);
        assert_match(
            &fx.game("steam:220"),
            json!({ "installed": false, "owned": true }),
        );

        // 440 is unchanged (owned already, installed title kept): not counted as updated.
        let result = fx.owned_steam(json!([{ "externalId": "440", "title": "TF2" }]));
        assert_owned_counts(&result, 0, 0, 1);
        assert!(fx.missing(PORTAL));
        assert_match(
            &fx.game("steam:70"),
            json!({ "owned": false, "installed": false, "playCount": 1 }),
        );
        assert_match(
            &fx.game("steam:220"),
            json!({ "owned": false, "installed": false }),
        );
        assert_match(
            &fx.game("steam:440"),
            json!({ "owned": true, "installed": true }),
        );
        // Other sources are never touched.
        fx.owned(
            StoreSourceId::Epic,
            json!([{ "externalId": "Fortnite", "title": "Fortnite" }]),
        );
        fx.owned_steam(json!([]));
        assert_eq!(fx.game("epic:Fortnite").owned, Some(true));
        assert_eq!(fx.game("steam:440").owned, Some(false));
    }

    #[tokio::test]
    async fn refreshes_the_title_of_an_owned_only_record_and_uses_the_id_when_the_store_gives_no_title(
    ) {
        let fx = Fixture::new().await;
        fx.owned(
            StoreSourceId::Gog,
            json!([{ "externalId": "1", "title": "Old" }]),
        );
        fx.owned(
            StoreSourceId::Gog,
            json!([{ "externalId": "1", "title": "New Title" }]),
        );
        assert_match(
            &fx.game("gog:1"),
            json!({ "title": "New Title", "sortTitle": "new title" }),
        );
        fx.owned(
            StoreSourceId::Xbox,
            json!([{ "externalId": "Some.Pfn_abc", "title": "" }]),
        );
        assert_eq!(fx.game("xbox:Some.Pfn_abc").title, "Some.Pfn_abc");
    }
}

/// An install size measured `age_ms` ago.
fn size(bytes: i64, how: GameInstallSizeHow, path: Option<&str>, age_ms: i64) -> GameInstallSize {
    GameInstallSize {
        bytes,
        how,
        path: path.map(str::to_string),
        measured_at: iso_at(now_ms() - age_ms),
        unmeasurable: None,
    }
}

mod set_install_sizes {
    use super::*;
    use GameInstallSizeHow::{File, Folder, Store};

    impl Fixture {
        /// `service.setInstallSizes(items)`.
        fn sizes(&self, items: &[(&str, &GameInstallSize)]) -> Vec<String> {
            let items: Vec<(String, GameInstallSize)> = items
                .iter()
                .map(|(id, size)| (id.to_string(), (*size).clone()))
                .collect();
            self.service.set_install_sizes(&items)
        }

        fn writes(&self) -> usize {
            self.service.size_writes.load(Ordering::Relaxed)
        }
    }

    #[tokio::test]
    async fn writes_and_announces_a_new_size_then_neither_writes_nor_announces_the_same_one_again()
    {
        let fx = Fixture::with_portal().await;
        let before = fx.changes().len();
        let first = size(5, Store, Some("C:\\x"), DAY);
        assert_eq!(fx.sizes(&[(PORTAL, &first)]), vec![PORTAL]);
        assert_eq!(fx.changes().len(), before + 1);
        assert_eq!(fx.portal().install_size, Some(first.clone()));

        let writes = fx.writes();
        // The client's same record seen again later: nothing to write at all, measuredAt kept.
        let later = GameInstallSize {
            measured_at: iso_at(now_ms()),
            ..first.clone()
        };
        assert!(fx.sizes(&[(PORTAL, &later)]).is_empty());
        assert!(fx.sizes(&[(PORTAL, &first)]).is_empty());
        assert_eq!(fx.writes(), writes);
        assert_eq!(fx.changes().len(), before + 1);
        assert_eq!(
            fx.portal().install_size.unwrap().measured_at,
            first.measured_at
        );
    }

    #[tokio::test]
    async fn refreshes_measured_at_of_a_re_walk_with_the_same_result_quietly() {
        let fx = Fixture::with_portal().await;
        let old = size(7, Folder, Some("C:\\g"), 8 * DAY);
        fx.sizes(&[(PORTAL, &old)]);
        let before = fx.changes().len();
        let writes = fx.writes();
        let fresh = size(7, Folder, Some("C:\\g"), 0);
        assert!(fx.sizes(&[(PORTAL, &fresh)]).is_empty());
        assert_eq!(fx.writes(), writes + 1);
        assert_eq!(fx.changes().len(), before);
        assert_eq!(fx.portal().install_size, Some(fresh.clone()));
        // The identical entry again: no write at all.
        assert!(fx.sizes(&[(PORTAL, &fresh)]).is_empty());
        assert_eq!(fx.writes(), writes + 1);
    }

    #[tokio::test]
    async fn also_refreshes_an_unmeasurable_entry_quietly() {
        let fx = Fixture::with_portal().await;
        let old = GameInstallSize {
            unmeasurable: Some(true),
            ..size(0, Folder, Some("C:\\g"), 8 * DAY)
        };
        fx.sizes(&[(PORTAL, &old)]);
        let before = fx.changes().len();
        let fresh = GameInstallSize {
            measured_at: iso_at(now_ms()),
            ..old
        };
        assert!(fx.sizes(&[(PORTAL, &fresh)]).is_empty());
        assert_eq!(fx.changes().len(), before);
        assert_eq!(fx.portal().install_size, Some(fresh));
    }

    #[tokio::test]
    async fn announces_a_change_of_bytes_path_kind_or_measurability_and_only_the_changed_ids() {
        let fx = Fixture::new().await;
        fx.scan(vec![scanned(json!({})), tf2()]);
        let base = size(7, Folder, Some("C:\\g"), 0);
        fx.sizes(&[(PORTAL, &base), ("steam:440", &base)]);
        let variants = [
            GameInstallSize {
                bytes: 8,
                ..base.clone()
            },
            GameInstallSize {
                bytes: 8,
                path: Some("D:\\g".to_string()),
                ..base.clone()
            },
            GameInstallSize {
                bytes: 8,
                path: Some("D:\\g".to_string()),
                how: Store,
                ..base.clone()
            },
            GameInstallSize {
                unmeasurable: Some(true),
                ..size(8, Store, Some("D:\\g"), 0)
            },
        ];
        for variant in &variants {
            let before = fx.changes().len();
            assert_eq!(
                fx.sizes(&[(PORTAL, variant), ("steam:440", &base)]),
                vec![PORTAL]
            );
            assert_eq!(fx.changes().len(), before + 1);
            assert_eq!(fx.portal().install_size.as_ref(), Some(variant));
        }
    }

    #[tokio::test]
    async fn does_not_write_a_stored_size_that_cannot_change_through_the_caller() {
        let fx = Fixture::with_portal().await;
        let mut mine = size(7, Folder, Some("C:\\g"), 0);
        fx.sizes(&[(PORTAL, &mine)]);
        mine.bytes = 99;
        assert_eq!(mine.bytes, 99);
        assert_eq!(fx.portal().install_size.unwrap().bytes, 7);
    }

    // An id removed while its folder was walked: nothing written, nothing announced.
    #[tokio::test]
    async fn ignores_ids_that_are_not_in_the_library() {
        let fx = Fixture::new().await;
        let before = fx.changes().len();
        assert!(fx.sizes(&[("nope", &size(1, File, None, 0))]).is_empty());
        assert_eq!(fx.changes().len(), before);
        assert!(fx.missing("nope"));
    }

    #[tokio::test]
    async fn writes_the_games_in_the_library_and_skips_the_ones_that_are_not_in_one_announcement() {
        let fx = Fixture::with_portal().await;
        let before = fx.changes().len();
        let one = size(3, File, None, 0);
        assert_eq!(
            fx.sizes(&[("gone", &one), (PORTAL, &one), ("also-gone", &one)]),
            vec![PORTAL]
        );
        assert_eq!(fx.writes(), 1);
        assert_eq!(fx.changes().len(), before + 1);
        assert_eq!(fx.portal().install_size, Some(one));
    }
}

mod rekey_rom {
    use super::*;

    // PORT-NOTE: the TS cast a malformed launch and tracking in (`as never`); these are valid ones of the same kinds.
    fn rom(external_id: &str, extra: Option<Value>) -> ScannedGame {
        scanned(json!({
            "source": "rom",
            "externalId": external_id,
            "platformId": "ps2",
            "title": "Game",
            "romPath": format!("D:/roms/{external_id}"),
            "launch": { "kind": "exec", "file": "pcsx2", "args": [] },
            "tracking": { "mode": "process", "processNames": [] },
            "extra": extra
        }))
    }

    #[tokio::test]
    async fn moves_a_converted_roms_record_sessions_and_media_to_its_new_files_id() {
        let fx = Fixture::new().await;
        fx.scan_roms(vec![rom("ps2/Game.iso", None)]);
        let old_id = fx.service.games()[0].id.clone();
        fx.update(&old_id, json!({ "favorite": true }));
        fx.play(&old_id, None);
        let folder: String = old_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        fx.service.set_media(
            &old_id,
            MediaKind::Cover,
            Some(&format!("media://cache/{folder}/cover.jpg")),
        );
        let new_id = fx
            .service
            .rekey_rom(
                &old_id,
                "ps2/Game.chd",
                "D:/roms/ps2/Game.chd",
                Some(Arc::new(|url: &str| {
                    url.replacen("/rom_", "/moved_rom_", 1)
                })),
            )
            .expect("moved");
        assert!(fx.missing(&old_id));
        // The UI is told where it went (an open game page follows it).
        assert!(fx.changes().contains(&LibraryChangedPayload {
            reason: LibraryChangedReason::Remove,
            game_ids: Some(vec![old_id.clone()]),
            moved_to: Some(IndexMap::from([(old_id.clone(), new_id.clone())])),
        }));
        let moved = fx.game(&new_id);
        assert_match(
            &moved,
            json!({
                "favorite": true,
                "externalId": "ps2/Game.chd",
                "romPath": "D:/roms/ps2/Game.chd"
            }),
        );
        assert!(moved.media.cover.unwrap().contains("/moved_rom_"));
        assert_eq!(fx.service.get_sessions(&new_id).len(), 1);
        assert_eq!(fx.service.get_sessions(&old_id).len(), 0);
        // The scan of the new file finds the moved record, not a new game.
        assert_eq!(fx.scan_roms(vec![rom("ps2/Game.chd", None)]).added, 0);
    }

    #[tokio::test]
    // Port-only: what the file held of the record that a Game cannot goes along (store/kept_parts.rs).
    async fn what_a_newer_version_wrote_moves_with_the_record() {
        let fx = Fixture::new().await;
        fx.scan_roms(vec![rom("ps2/Game.iso", None)]);
        let old_id = fx.service.games()[0].id.clone();
        fx.lib_store.patch(&old_id, |game| {
            game.metadata.hltb = Some(from(json!({ "main": 8.5 })));
        });
        assert!(fx.lib_store.try_flush().await);
        let file = fx._dir.path().join("library.json");
        let read =
            || -> Value { serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap() };
        let mut saved = read();
        saved["games"][&old_id]["rank"] = json!(7);
        saved["games"][&old_id]["metadata"]["hltb"]["speedrun"] = json!(1.5);
        std::fs::write(&file, saved.to_string()).unwrap();
        // The next start: a store that is loaded does not read its file again.
        let fx = Fixture::open(fx._dir).await;
        let new_id = fx
            .service
            .rekey_rom(&old_id, "ps2/Game.chd", "D:/roms/ps2/Game.chd", None)
            .expect("moved");
        assert!(fx.lib_store.try_flush().await);
        let games = read()["games"].clone();
        assert_eq!(games.get(&old_id), None);
        assert_eq!(games[&new_id]["rank"], 7);
        assert_eq!(
            games[&new_id]["metadata"]["hltb"],
            json!({ "main": 8.5, "speedrun": 1.5 })
        );
    }

    #[tokio::test]
    async fn drops_the_old_files_folder_flags_when_it_moves_to_the_converted_file() {
        let fx = Fixture::new().await;
        fx.scan_roms(vec![rom(
            "ps3/Game.ps3",
            Some(json!({ "directory": true, "ps3Kind": "disc" })),
        )]);
        let old_id = fx.service.games()[0].id.clone();
        assert_match(
            &fx.game(&old_id).extra,
            json!({ "directory": true, "ps3Kind": "disc" }),
        );
        let new_id = fx
            .service
            .rekey_rom(&old_id, "ps3/Game.iso", "D:/roms/ps3/Game.iso", None)
            .expect("moved");
        let extra = fx.game(&new_id).extra.unwrap_or_default();
        assert!(!extra.contains_key("directory"));
        assert!(!extra.contains_key("ps3Kind"));
    }

    #[tokio::test]
    async fn moves_nothing_when_the_new_file_is_already_a_game_or_the_game_is_not_a_rom() {
        let fx = Fixture::new().await;
        fx.scan_roms(vec![rom("ps2/Game.iso", None), rom("ps2/Game.chd", None)]);
        let games = fx.service.games();
        let iso = games
            .iter()
            .find(|g| g.external_id == "ps2/Game.iso")
            .unwrap();
        let service = &fx.service;
        assert_eq!(
            service.rekey_rom(&iso.id, "ps2/Game.chd", "D:/roms/ps2/Game.chd", None),
            None
        );
        fx.scan(vec![scanned(json!({}))]);
        assert_eq!(service.rekey_rom(PORTAL, "x", "y", None), None);
    }
}

/// One call of the edited hook: the game shown, the key, the whole edit, the change.
type HookCall = (Game, Option<String>, MetadataEdit, MetadataEditChange);

/// `const hook = vi.fn(); service.setMetadataEditedHook(hook)`.
fn spy_hook(fx: &Fixture) -> Arc<Mutex<Vec<HookCall>>> {
    let calls: Arc<Mutex<Vec<HookCall>>> = Arc::default();
    let hook: MetadataEditedHook = {
        let calls = calls.clone();
        Arc::new(
            move |game: &Game,
                  key: Option<&str>,
                  edit: &MetadataEdit,
                  change: &MetadataEditChange|
                  -> BoxFuture<'static, anyhow::Result<()>> {
                calls.lock().push((
                    game.clone(),
                    key.map(str::to_string),
                    edit.clone(),
                    change.clone(),
                ));
                futures::future::ready(Ok(())).boxed()
            },
        )
    };
    fx.service.set_metadata_edited_hook(Some(hook));
    calls
}

fn set_change(fields: Value) -> MetadataEditChange {
    MetadataEditChange {
        set: Some(from(fields)),
        cleared: None,
    }
}

fn cleared_change(fields: &[MetadataEditField]) -> MetadataEditChange {
    MetadataEditChange {
        set: None,
        cleared: Some(fields.to_vec()),
    }
}

/// `cloud.replaceAll(games)`.
fn fill_cloud(cloud: &MetadataCloudOverlay, games: Value) {
    cloud.replace_all(games.as_object().expect("an object"));
}

fn new_cloud(fx: &Fixture) -> Arc<MetadataCloudOverlay> {
    let cloud = Arc::new(MetadataCloudOverlay::new());
    fx.service.set_cloud_overlay(cloud.clone());
    cloud
}

fn list(items: &[&str]) -> Option<Vec<String>> {
    Some(items.iter().map(|item| item.to_string()).collect())
}

mod metadata_edits {
    use super::*;

    #[tokio::test]
    async fn shows_edits_and_the_cloud_over_the_scraped_metadata_scrapers_cannot_replace_them() {
        let fx = Fixture::with_portal().await;
        fx.metadata(
            PORTAL,
            json!({ "description": "Scraped", "developers": ["Valve"], "genres": ["Puzzle"] }),
            false,
        );
        let cloud = new_cloud(&fx);
        fx.emitted.lock().clear();
        fill_cloud(
            &cloud,
            json!({ "steam-620": { "description": "Cloud", "genres": ["Cloud genre"] } }),
        );
        let changed: Vec<_> = fx.changes().into_iter().map(|c| c.game_ids).collect();
        assert_eq!(changed, vec![list(&[PORTAL])]);

        let hook = spy_hook(&fx);
        let edit = json!({ "title": "My Portal", "genres": ["Mine"] });
        let shown = fx
            .service
            .set_metadata_edit(PORTAL, from(edit.clone()), None)
            .unwrap();
        assert_eq!(shown.metadata.genres, list(&["Mine"]));
        assert_eq!(shown.metadata.description.as_deref(), Some("Cloud"));
        assert_eq!(shown.user.title_override.as_deref(), Some("My Portal"));
        {
            let calls = hook.lock();
            assert_eq!(calls.len(), 1);
            let (game, key, whole, change) = &calls[0];
            assert_eq!(game.id, PORTAL);
            assert_eq!(key.as_deref(), Some("steam-620"));
            assert_eq!(*whole, from::<MetadataEdit>(edit.clone()));
            assert_eq!(*change, set_change(edit));
        }

        // A scraper overwriting everything changes only the scraped layer.
        fx.metadata(
            PORTAL,
            json!({ "description": "Rescraped", "genres": ["Rescraped"], "developers": ["New dev"] }),
            true,
        );
        let view = fx.service.get_game_view(PORTAL).unwrap();
        assert_eq!(view.metadata.genres, list(&["Mine"]));
        assert_eq!(view.metadata.description.as_deref(), Some("Cloud"));
        assert_eq!(view.metadata.developers, list(&["New dev"]));
        assert_eq!(
            fx.service.snapshot().games[0].metadata.genres,
            list(&["Mine"])
        );
        // The stored record keeps the scraped values.
        assert_eq!(fx.portal().metadata.genres, list(&["Rescraped"]));

        // Removing the edit falls back to the cloud, then (without a cloud entry) to the scraped value.
        fx.service
            .clear_metadata_edit(PORTAL, Some(&[MetadataEditField::Genres]))
            .unwrap();
        let shown_genres = || fx.service.get_game_view(PORTAL).unwrap().metadata.genres;
        assert_eq!(shown_genres(), list(&["Cloud genre"]));
        {
            let calls = hook.lock();
            let (_, key, whole, change) = calls.last().unwrap();
            assert_eq!(key.as_deref(), Some("steam-620"));
            assert_eq!(
                *whole,
                from::<MetadataEdit>(json!({ "title": "My Portal" }))
            );
            assert_eq!(*change, cleared_change(&[MetadataEditField::Genres]));
        }
        cloud.set("steam-620", None);
        assert_eq!(shown_genres(), list(&["Rescraped"]));
        assert_match(
            &fx.service.metadata_layers(PORTAL).unwrap(),
            json!({
                "key": "steam-620",
                "cloud": null,
                "local": { "title": "My Portal" },
                "scraped": { "genres": ["Rescraped"], "description": "Rescraped" }
            }),
        );
        fx.service.clear_metadata_edit(PORTAL, None).unwrap();
        assert_eq!(fx.portal().user, GameUserData::default());
    }

    #[tokio::test]
    async fn saves_and_clears_in_one_go_and_a_failing_hook_does_not_fail_the_save() {
        let fx = Fixture::with_portal().await;
        let service = &fx.service;
        service
            .set_metadata_edit(
                PORTAL,
                from(json!({ "tags": ["A"], "localPlayers": 2 })),
                None,
            )
            .unwrap();
        service.set_metadata_edited_hook(Some(Arc::new(
            |_: &Game,
             _: Option<&str>,
             _: &MetadataEdit,
             _: &MetadataEditChange|
             -> BoxFuture<'static, anyhow::Result<()>> { panic!("offline") },
        )));
        let shown = service
            .set_metadata_edit(
                PORTAL,
                from(json!({ "localPlayers": 4 })),
                Some(&[MetadataEditField::Tags]),
            )
            .unwrap();
        assert_eq!(to(&shown.user.metadata_edits), json!({ "localPlayers": 4 }));
        assert_eq!(shown.metadata.local_players.unwrap().max, Some(4));
        let err = service
            .set_metadata_edit("nope", MetadataEdit::default(), None)
            .unwrap_err();
        assert!(err.to_string().contains("Unknown game"));
    }
}

mod host_only_games {
    use super::*;

    struct Memory(Mutex<RemoteEditsFile>);

    impl RemoteEditsStore for Memory {
        fn get(&self) -> RemoteEditsFile {
            self.0.lock().clone()
        }

        fn set(&self, mutator: &mut dyn FnMut(&mut RemoteEditsFile)) -> RemoteEditsFile {
            let mut data = self.0.lock();
            mutator(&mut data);
            data.clone()
        }
    }

    /// `service.setRemoteMetadataEdits(new RemoteMetadataEdits(memory()))`.
    fn with_edits(fx: &Fixture) {
        let memory = Arc::new(Memory(Mutex::new(empty_remote_edits())));
        fx.service
            .set_remote_metadata_edits(Arc::new(RemoteMetadataEdits::new(memory)));
    }

    fn host_game(host_id: &str) -> Game {
        from(json!({
            "id": format!("remote:{host_id}:steam:620"),
            "source": "steam",
            "externalId": "620",
            "platformId": "steam",
            "title": "Portal 2",
            "sortTitle": "portal 2",
            "installed": false,
            "owned": false,
            "launch": { "kind": "uri", "uri": "" },
            "tracking": { "mode": "none" },
            "hidden": false,
            "favorite": false,
            "playtimeMinutes": 0,
            "playCount": 0,
            "addedAt": "2026-01-01T00:00:00.000Z",
            "metadata": { "description": "Host", "genres": ["Host genre"], "developers": ["Valve"] },
            "media": {},
            "metadataStatus": "none",
            "user": { "titleOverride": "Portal Two" },
            "remote": {
                "hostId": host_id,
                "hostName": "Living Room",
                "hostGameId": "steam:620",
                "streamable": true,
                "downloadable": false
            }
        }))
    }

    /// `const views = vi.fn(); service.onRemoteViewChange(views)`: how often it was called.
    fn spy_views(fx: &Fixture) -> impl Fn() -> usize {
        let count = Arc::new(Mutex::new(0usize));
        let seen = count.clone();
        // Dropping the unsubscribe leaves the listener there.
        let _ = fx.service.on_remote_view_change(move || *count.lock() += 1);
        move || *seen.lock()
    }

    impl Fixture {
        fn edit_remote(&self, game: &Game, edit: Value) -> Game {
            self.service
                .set_remote_metadata_edit(game, from(edit), None)
                .expect("edited")
        }

        fn remote_description(&self, game: &Game) -> Option<String> {
            self.service.view_remote(game).metadata.description
        }
    }

    #[tokio::test]
    async fn lays_the_cloud_then_the_edit_over_the_host_metadata_and_calls_the_cloud_hook() {
        let fx = Fixture::new().await;
        let service = &fx.service;
        let cloud = new_cloud(&fx);
        with_edits(&fx);
        let views = spy_views(&fx);
        fill_cloud(
            &cloud,
            json!({ "steam-620": { "description": "Cloud", "developers": ["Valve Corporation"] } }),
        );
        assert_eq!(views(), 1);

        let game = host_game("host-1");
        assert_match(
            &service.view_remote(&game).metadata,
            json!({
                "description": "Cloud",
                "genres": ["Host genre"],
                "developers": ["Valve Corporation"]
            }),
        );
        // The host owner's title is the host layer's title.
        assert_match(
            &service.remote_metadata_layers(&game),
            json!({
                "key": "steam-620",
                "scraped": { "title": "Portal Two", "description": "Host" },
                "cloud": { "description": "Cloud" },
                "local": {}
            }),
        );

        let hook = spy_hook(&fx);
        let edit = json!({ "title": "Portal 2 (mine)", "description": "Mine" });
        let shown = fx.edit_remote(&game, edit.clone());
        assert_eq!(shown.id, game.id);
        assert_eq!(shown.metadata.description.as_deref(), Some("Mine"));
        assert_eq!(shown.metadata.developers, list(&["Valve Corporation"]));
        assert_eq!(
            shown.user.title_override.as_deref(),
            Some("Portal 2 (mine)")
        );
        assert_eq!(views(), 2);
        {
            let calls = hook.lock();
            assert_eq!(calls.len(), 1);
            let (hooked, key, whole, change) = &calls[0];
            assert_eq!(hooked.id, game.id);
            assert_eq!(key.as_deref(), Some("steam-620"));
            assert_eq!(*whole, from::<MetadataEdit>(edit.clone()));
            assert_eq!(*change, set_change(edit));
        }
        // The same game from another host (another host id) shows the same edit; nothing goes in library.json.
        assert_eq!(
            fx.remote_description(&host_game("host-2")).as_deref(),
            Some("Mine")
        );
        assert!(service.games().is_empty());

        // Reset falls back to the cloud, then to the host.
        service
            .clear_remote_metadata_edit(&game, Some(&[MetadataEditField::Description]))
            .unwrap();
        assert_eq!(fx.remote_description(&game).as_deref(), Some("Cloud"));
        {
            let calls = hook.lock();
            let (_, key, whole, change) = calls.last().unwrap();
            assert_eq!(key.as_deref(), Some("steam-620"));
            assert_eq!(
                *whole,
                from::<MetadataEdit>(json!({ "title": "Portal 2 (mine)" }))
            );
            assert_eq!(*change, cleared_change(&[MetadataEditField::Description]));
        }
        cloud.set("steam-620", None);
        assert_eq!(fx.remote_description(&game).as_deref(), Some("Host"));
        service.clear_remote_metadata_edit(&game, None).unwrap();
        assert!(service.remote_metadata_layers(&game).local.is_empty());
    }

    #[tokio::test]
    async fn does_not_call_the_cloud_hook_for_a_game_without_a_cloud_key_and_refuses_without_a_store(
    ) {
        let fx = Fixture::new().await;
        let game = Game {
            source: SourceId::Manual,
            external_id: String::new(),
            ..host_game("host-1")
        };
        let err = fx
            .service
            .set_remote_metadata_edit(&game, from(json!({ "description": "x" })), None)
            .unwrap_err();
        assert!(err.to_string().contains("cannot be edited"), "{err}");
        with_edits(&fx);
        let hook = spy_hook(&fx);
        assert_eq!(
            fx.service.remote_edit_key(&game).as_deref(),
            Some("host-game:steam:620")
        );
        let shown = fx.edit_remote(&game, json!({ "description": "x" }));
        assert_eq!(shown.metadata.description.as_deref(), Some("x"));
        assert!(hook.lock().is_empty());
    }

    #[tokio::test]
    async fn never_sends_a_hosts_exe_added_game_to_the_cloud_under_its_stand_in_key() {
        let fx = Fixture::new().await;
        let cloud = new_cloud(&fx);
        with_edits(&fx);
        // The offer's stand-in: id manual:<hash>, externalId the hash, no exePath.
        let mut game = Game {
            id: "remote:host-1:manual:0123456789abcdef".to_string(),
            source: SourceId::Manual,
            external_id: "0123456789abcdef".to_string(),
            platform_id: "pc".to_string(),
            ..host_game("host-1")
        };
        game.remote.as_mut().unwrap().host_game_id = "manual:0123456789abcdef".to_string();
        fill_cloud(
            &cloud,
            json!({ "manual-0123456789abcdef": { "description": "Junk" } }),
        );
        let hook = spy_hook(&fx);
        assert_eq!(fx.remote_description(&game).as_deref(), Some("Host"));
        assert_match(
            &fx.service.remote_metadata_layers(&game),
            json!({ "key": null, "cloud": null }),
        );
        let shown = fx.edit_remote(&game, json!({ "description": "Mine" }));
        assert_eq!(shown.metadata.description.as_deref(), Some("Mine"));
        fx.service.clear_remote_metadata_edit(&game, None).unwrap();
        assert!(hook.lock().is_empty());
    }

    #[tokio::test]
    async fn keeps_the_host_owners_title_above_the_clouds_title_with_the_clouds_other_fields() {
        let fx = Fixture::new().await;
        let cloud = new_cloud(&fx);
        with_edits(&fx);
        fill_cloud(
            &cloud,
            json!({ "steam-620": { "title": "Portal 2 (cloud)", "description": "Cloud" } }),
        );
        let game = host_game("host-1");
        let shown = fx.service.view_remote(&game);
        assert_eq!(shown.title, "Portal Two");
        assert_eq!(shown.metadata.description.as_deref(), Some("Cloud"));
        // In the Edit sheet the title stays the host's (scraped) layer, not the cloud's.
        let layers = fx.service.remote_metadata_layers(&game);
        assert_match(
            &layers,
            json!({ "scraped": { "title": "Portal Two" }, "cloud": { "description": "Cloud" } }),
        );
        assert_eq!(layers.cloud.unwrap().title, None);
        // Without a host owner's title the cloud's title shows.
        let plain = Game {
            user: GameUserData::default(),
            ..game.clone()
        };
        assert_eq!(fx.service.view_remote(&plain).title, "Portal 2 (cloud)");
        // This PC's own title edit still wins.
        fx.edit_remote(&game, json!({ "title": "Mine" }));
        assert_eq!(
            fx.service.view_remote(&game).user.title_override.as_deref(),
            Some("Mine")
        );
    }

    #[tokio::test]
    async fn tidies_the_owners_edit_of_a_host_game_once_the_cloud_carries_it() {
        let fx = Fixture::new().await;
        with_edits(&fx);
        let game = host_game("host-1");
        fx.edit_remote(&game, json!({ "description": "D1", "genres": ["Mine"] }));
        let views = spy_views(&fx);
        fx.service
            .tidy_remote_metadata_edit("steam-620", &from(json!({ "description": "D2" })));
        assert_eq!(views(), 0);
        fx.service
            .tidy_remote_metadata_edit("steam-620", &from(json!({ "description": "D1" })));
        assert_eq!(views(), 1);
        assert_eq!(
            to(&fx.service.remote_metadata_layers(&game).local),
            json!({ "genres": ["Mine"] })
        );
    }

    #[tokio::test]
    async fn keeps_the_owners_title_edit_of_a_host_game_the_host_owner_renamed_after_the_cloud_confirms_it(
    ) {
        let fx = Fixture::new().await;
        let cloud = new_cloud(&fx);
        with_edits(&fx);
        let game = host_game("host-1"); // the host owner's title: 'Portal Two'
        let edit = json!({ "title": "Portal 2 (owner)", "description": "D1" });
        fx.edit_remote(&game, edit.clone());
        // The owner's publish shows up in all.json.
        fill_cloud(&cloud, json!({ "steam-620": edit }));
        fx.service
            .tidy_remote_metadata_edit("steam-620", &from(edit));
        assert_eq!(
            to(&fx.service.remote_metadata_layers(&game).local),
            json!({ "title": "Portal 2 (owner)" })
        );
        let shown = fx.service.view_remote(&game);
        assert_eq!(
            shown.user.title_override.unwrap_or(shown.title),
            "Portal 2 (owner)"
        );
        assert_eq!(shown.metadata.description.as_deref(), Some("D1"));
    }

    #[tokio::test]
    async fn carries_the_edit_over_to_a_downloaded_game_keeping_that_games_own_edits() {
        let fx = Fixture::new().await;
        let service = &fx.service;
        with_edits(&fx);
        fx.edit_remote(
            &host_game("host-1"),
            json!({ "description": "From host card", "genres": ["Mine"] }),
        );
        fx.scan(vec![scanned(json!({}))]);
        service
            .set_metadata_edit(PORTAL, from(json!({ "genres": ["Local"] })), None)
            .unwrap();
        fx.emitted.lock().clear();
        assert!(service.adopt_remote_metadata_edit(PORTAL, Some(PORTAL)));
        assert_eq!(fx.changes(), vec![update_event(PORTAL)]);
        let view = service.get_game_view(PORTAL).unwrap();
        assert_eq!(view.metadata.description.as_deref(), Some("From host card"));
        assert_eq!(view.metadata.genres, list(&["Local"]));
        // Nothing left to take: no second change.
        assert!(!service.adopt_remote_metadata_edit(PORTAL, None));
        assert!(!service.adopt_remote_metadata_edit("nope", None));
    }
}

mod favourite_times {
    use super::*;

    /// `service.onUserFavorite((id) => changes.push(id))`.
    fn spy_favorites(fx: &Fixture) -> Arc<Mutex<Vec<String>>> {
        let changes: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = changes.clone();
        let _ = fx
            .service
            .on_user_favorite(move |id| seen.lock().push(id.to_string()));
        changes
    }

    #[tokio::test]
    async fn stamps_only_the_users_own_favourite_change_and_tells_the_listeners() {
        let fx = Fixture::with_portal().await;
        let changes = spy_favorites(&fx);
        // The core's own callers (custom art, performance profile) never stamp, even with a favourite in the patch.
        fx.update(PORTAL, json!({ "favorite": true }));
        assert_eq!(fx.portal().favorite_at, None);
        assert!(changes.lock().is_empty());
        fx.update_by_user(PORTAL, json!({ "favorite": false }));
        let at = fx.portal().favorite_at;
        assert!(at.as_ref().is_some_and(|at| !at.is_empty()));
        assert_eq!(*changes.lock(), vec![PORTAL]);
        // No change (already not a favourite): no new stamp, nobody told.
        fx.update_by_user(PORTAL, json!({ "favorite": false }));
        fx.update_by_user(PORTAL, json!({ "hidden": true }));
        assert_eq!(fx.portal().favorite_at, at);
        assert_eq!(*changes.lock(), vec![PORTAL]);
    }

    #[tokio::test]
    async fn stamps_strictly_after_a_change_taken_from_another_pc_dated_ahead() {
        let fx = Fixture::with_portal().await;
        let ahead = now_ms() + 60_000;
        fx.service.set_synced_favorite(PORTAL, true, ahead);
        fx.update_by_user(PORTAL, json!({ "favorite": false }));
        assert_eq!(ms_of(&fx.portal().favorite_at.unwrap()), ahead + 1);
    }

    #[tokio::test]
    async fn an_imported_favourite_and_a_synced_one_never_count_as_the_user_change() {
        let fx = Fixture::with_portal().await;
        let service = &fx.service;
        let changes = spy_favorites(&fx);
        service.apply_imported_state(
            PORTAL,
            ImportedState {
                favorite: Some(true),
                ..Default::default()
            },
        );
        assert!(fx.portal().favorite);
        assert_eq!(fx.portal().favorite_at, None);
        let at = ms_of("2026-11-10T10:00:00.000Z");
        fx.take_emitted();
        assert!(service.set_synced_favorite(PORTAL, false, at));
        assert_match(
            &fx.portal(),
            json!({ "favorite": false, "favoriteAt": iso_at(at) }),
        );
        assert_eq!(fx.take_emitted(), vec!["library:changed"]);
        // Only the time (the favourite already agrees): no library event.
        service.set_synced_favorite(PORTAL, false, at + 5);
        assert!(fx.take_emitted().is_empty());
        // Never changed: kept without a time.
        service.set_synced_favorite(PORTAL, true, 0);
        assert_eq!(fx.portal().favorite_at, None);
        assert!(changes.lock().is_empty());
        assert!(!service.set_synced_favorite("steam:nope", true, at));
    }

    #[tokio::test]
    async fn a_converted_rom_keeps_its_favourites_time() {
        let fx = Fixture::new().await;
        fx.scan_roms(vec![iso("Game")]);
        let old_id = fx.service.games()[0].id.clone();
        fx.update_by_user(&old_id, json!({ "favorite": true }));
        let at = fx.game(&old_id).favorite_at;
        assert!(at.is_some());
        let new_id = fx
            .service
            .rekey_rom(&old_id, "ps2/Game.chd", "D:/roms/ps2/Game.chd", None)
            .expect("moved");
        assert!(fx.game(&new_id).favorite);
        assert_eq!(fx.game(&new_id).favorite_at, at);
    }
}

mod play_sessions_from_paired_pcs {
    use super::*;

    fn session(id: &str, game_id: &str, minutes: i64) -> SyncedSession {
        SyncedSession {
            id: id.to_string(),
            game_id: game_id.to_string(),
            started_at: "2026-11-10T10:00:00.000Z".to_string(),
            ended_at: "2026-11-10T10:30:00.000Z".to_string(),
            minutes,
            store: None,
        }
    }

    #[tokio::test]
    async fn counts_each_new_session_once_in_play_time_play_count_and_last_played_without_session_events(
    ) {
        let fx = Fixture::with_portal().await;
        let service = &fx.service;
        fx.take_emitted();
        let added = service.add_synced_sessions(
            &[session("s_a", PORTAL, 30), session("s_b", PORTAL, 15)],
            "pc-b",
        );
        assert_eq!(added, 2);
        assert_match(
            &fx.portal(),
            json!({
                "playtimeMinutes": 45,
                "playCount": 2,
                "lastPlayed": "2026-11-10T10:00:00.000Z"
            }),
        );
        assert_eq!(fx.take_emitted(), vec!["library:changed"]);
        let sessions = service.get_sessions(PORTAL);
        assert_match(
            &sessions,
            json!([{ "id": "s_a", "from": "pc-b" }, { "id": "s_b", "from": "pc-b" }]),
        );
        assert!(sessions[0].synced_at.is_some());
        assert!(service.has_session("s_a"));
        // The same sessions again (a repeat, or through another PC): nothing changes.
        let again = service.add_synced_sessions(
            &[session("s_a", PORTAL, 30), session("s_b", PORTAL, 30)],
            "pc-c",
        );
        assert_eq!(again, 0);
        assert_match(
            &fx.portal(),
            json!({ "playtimeMinutes": 45, "playCount": 2 }),
        );
        assert!(fx.take_emitted().is_empty());
    }

    #[tokio::test]
    async fn a_last_played_taken_from_a_paired_pc_raises_the_date_only_and_never_lowers_it() {
        let fx = Fixture::with_portal().await;
        let service = &fx.service;
        let at = ms_of("2026-11-10T10:00:00.000Z");
        let entry = |id: &str, at_ms: i64| SyncedLastPlayed {
            id: id.to_string(),
            at_ms,
        };
        fx.take_emitted();
        // PORT-NOTE: the TS list also held NaN, which an i64 cannot be; a time out of a date's range stands in.
        assert_eq!(
            service.set_synced_last_played(&[
                entry(PORTAL, at),
                entry("steam:999", at),
                entry(PORTAL, i64::MAX),
                entry(PORTAL, 0),
            ]),
            1
        );
        assert_match(
            &fx.portal(),
            json!({
                "lastPlayed": "2026-11-10T10:00:00.000Z",
                "playtimeMinutes": 0,
                "playCount": 0
            }),
        );
        assert!(service.get_sessions(PORTAL).is_empty());
        assert_eq!(fx.take_emitted(), vec!["library:changed"]);
        // The same date again, or an earlier one: nothing changes and nobody is told.
        assert_eq!(
            service.set_synced_last_played(&[entry(PORTAL, at), entry(PORTAL, at - 60_000)]),
            0
        );
        let last_played = || fx.portal().last_played;
        assert_eq!(last_played().as_deref(), Some("2026-11-10T10:00:00.000Z"));
        assert!(fx.take_emitted().is_empty());
        assert_eq!(
            service.set_synced_last_played(&[entry(PORTAL, at + 60_000)]),
            1
        );
        assert_eq!(last_played().as_deref(), Some("2026-11-10T10:01:00.000Z"));
    }

    #[tokio::test]
    async fn never_takes_a_session_of_an_unknown_game_and_keeps_a_newer_last_played() {
        let fx = Fixture::with_portal().await;
        let service = &fx.service;
        fx.play(PORTAL, Some(5));
        let mine = fx.portal().last_played;
        assert_eq!(
            service.add_synced_sessions(&[session("s_x", "steam:999", 30)], "pc-b"),
            0
        );
        assert_eq!(
            service.add_synced_sessions(&[session("s_y", PORTAL, 30)], "pc-b"),
            1
        );
        assert_match(
            &fx.portal(),
            json!({ "playtimeMinutes": 35, "playCount": 2, "lastPlayed": mine }),
        );
        // This PC's own session is not taken again either (by id).
        let sessions = service.get_sessions(PORTAL);
        let own = sessions.iter().find(|s| s.from.is_none()).unwrap();
        assert_eq!(
            service.add_synced_sessions(&[session(&own.id, PORTAL, 99)], "pc-b"),
            0
        );
        assert_eq!(service.all_sessions().len(), 2);
    }

    #[tokio::test]
    async fn adds_no_minutes_for_a_session_the_copys_own_store_total_already_counts() {
        let fx = Fixture::with_portal().await;
        let added = fx.service.add_synced_sessions(
            &[
                // Played on the other PC's Steam copy: this PC's Steam total (storePlaytimeMinutes) already has it.
                SyncedSession {
                    store: Some("steam".to_string()),
                    ..session("s_steam", PORTAL, 30)
                },
                // Played on a GOG copy there: Steam's total does not count it.
                SyncedSession {
                    started_at: "2026-11-11T10:00:00.000Z".to_string(),
                    ..session("s_gog", PORTAL, 20)
                },
            ],
            "pc-b",
        );
        assert_eq!(added, 2);
        assert_match(
            &fx.portal(),
            json!({
                "playtimeMinutes": 20,
                "playCount": 2,
                "lastPlayed": "2026-11-11T10:00:00.000Z"
            }),
        );
        assert_match(
            &fx.service.get_sessions(PORTAL)[0],
            json!({ "id": "s_steam", "store": "steam" }),
        );
    }
}

fn recomp_info(installed: &[&str]) -> GameRecompInfo {
    GameRecompInfo {
        title_key: "n64:mm".to_string(),
        count: 1,
        installed: installed.iter().map(|id| id.to_string()).collect(),
        preferred: "github:a/b".to_string(),
        ..Default::default()
    }
}

mod a_recompilations_own_card {
    use super::*;

    fn input(title: &str) -> AddRecompGameInput {
        AddRecompGameInput {
            title_key: "n64:mm".to_string(),
            title: title.to_string(),
            platform_id: "n64".to_string(),
            recomp: recomp_info(&["github:a/b"]),
        }
    }

    #[tokio::test]
    async fn is_added_once_as_a_rom_card_with_no_file_and_goes_when_removed() {
        let fx = Fixture::new().await;
        let added = fx
            .service
            .add_recomp_game(input("Majora's Mask"))
            .expect("added");
        assert_match(
            &added,
            json!({
                "source": "rom",
                "platformId": "n64",
                "title": "Majora's Mask",
                "installed": false,
                "extra": { "recompOnly": "n64:mm" },
                "metadata": { "recomp": to(&recomp_info(&["github:a/b"])) }
            }),
        );
        assert_eq!(added.rom_path, None);
        assert_eq!(fx.service.add_recomp_game(input("x")), None);
        // A ROM scan never prunes it (it is not installed, so it is no scanned game gone missing).
        fx.scan_roms(vec![]);
        assert!(!fx.missing(&added.id));
        fx.service.remove_game(&added.id);
        assert!(fx.missing(&added.id));
    }

    #[tokio::test]
    async fn merges_its_play_history_into_the_original_games_card() {
        let fx = Fixture::new().await;
        let own = fx.service.add_recomp_game(input("MM")).unwrap();
        fx.scan(vec![scanned(json!({}))]);
        fx.play(&own.id, None);
        fx.update(&own.id, json!({ "favorite": true }));
        let before = fx.game(&own.id);
        assert!(fx.service.absorb_game(&own.id, PORTAL));
        assert!(fx.missing(&own.id));
        let into = fx.portal();
        assert_eq!(into.play_count, before.play_count);
        assert_eq!(into.last_played, before.last_played);
        assert!(!fx.service.absorb_game(&own.id, PORTAL));
    }

    #[tokio::test]
    async fn carries_the_players_settings_the_original_lacks_never_over_the_originals() {
        let fx = Fixture::new().await;
        let own = fx.service.add_recomp_game(input("MM")).unwrap();
        fx.scan(vec![scanned(json!({}))]);
        fx.lib_store.patch(&own.id, |g| {
            g.user = from(json!({
                "titleOverride": "My MM",
                "notes": "card note",
                "playlist": ["a.mp3"]
            }));
            g.completed = Some(true);
        });
        fx.lib_store.patch(PORTAL, |g| {
            g.user = from(json!({ "notes": "original note", "playlist": ["b.mp3"] }));
        });
        fx.service.absorb_game(&own.id, PORTAL);
        let into = fx.portal();
        assert_eq!(into.completed, Some(true));
        assert_match(
            &into.user,
            json!({
                "titleOverride": "My MM",
                "notes": "original note\n\ncard note",
                "playlist": ["b.mp3"]
            }),
        );
    }
}

mod a_recompilation_added_from_the_browser {
    use super::*;

    #[tokio::test]
    async fn is_its_own_card_not_installed_with_the_catalog_text_once_a_rom_scan_leaves_it() {
        let fx = Fixture::new().await;
        let input = AddRecompEntryGameInput {
            recomp_id: "github:a/b".to_string(),
            title: "Zelda 64: Recompiled".to_string(),
            platform_id: "n64".to_string(),
            recomp: recomp_info(&[]),
            favorite: true,
            description: "A native port.".to_string(),
            developer: "Someone".to_string(),
        };
        let card = fx.service.add_recomp_entry_game(input.clone());
        assert_match(
            &card,
            json!({
                "source": "rom",
                "installed": false,
                "favorite": true,
                "metadataStatus": "done",
                "extra": { "recompAdded": "github:a/b" },
                "metadata": {
                    "description": "A native port.",
                    "developers": ["Someone"],
                    "recomp": to(&recomp_info(&[]))
                }
            }),
        );
        assert_eq!(fx.service.add_recomp_entry_game(input).id, card.id);
        fx.scan_roms(vec![]);
        assert!(!fx.missing(&card.id));
    }
}

mod launch_options {
    use super::*;

    fn option(id: &str, source: &str) -> Value {
        json!({
            "id": id,
            "name": id,
            "spec": {
                "kind": "exec",
                "file": format!("C:\\G\\{}.exe", id.replacen(':', "_", 1)),
                "args": []
            },
            "isPlay": true,
            "source": source
        })
    }

    fn option_ids(game: &Game) -> Vec<&str> {
        game.launch_options
            .iter()
            .flatten()
            .map(|o| o.id.as_str())
            .collect()
    }

    #[tokio::test]
    async fn replaces_them_when_a_scan_reports_them_keeps_them_when_it_does_not_deletes_them_when_empty(
    ) {
        let fx = Fixture::new().await;
        let first = option("gog:aaaaaaaaaa", "store");
        fx.scan(vec![scanned(
            json!({ "launchOptions": [first.clone()], "launchName": "Launcher" }),
        )]);
        assert_eq!(option_ids(&fx.portal()), vec!["gog:aaaaaaaaaa"]);
        assert_eq!(fx.portal().launch_name.as_deref(), Some("Launcher"));
        let mine = json!({ "defaultId": "gog:aaaaaaaaaa", "names": { "default": "L" } });
        fx.service
            .update_game(
                PORTAL,
                GameUserPatch {
                    user: Some(GameUserDataPatch {
                        launch: Some(Some(from::<GameLaunchUserData>(mine.clone()))),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let default_id = || fx.portal().user.launch.and_then(|launch| launch.default_id);

        // A rescan without the fields (a manual game's installed check) keeps them; the user's state is never touched.
        fx.scan(vec![scanned(json!({}))]);
        assert_eq!(option_ids(&fx.portal()).len(), 1);
        assert_eq!(to(&fx.portal().user.launch), mine);

        fx.scan(vec![scanned(json!({
            "launchOptions": [first, option("gog:bbbbbbbbbb", "store")],
            "launchName": "Launcher"
        }))]);
        assert_eq!(option_ids(&fx.portal()).len(), 2);
        assert_eq!(default_id().as_deref(), Some("gog:aaaaaaaaaa"));

        fx.scan(vec![scanned(
            json!({ "launchOptions": [], "launchName": "" }),
        )]);
        assert_eq!(fx.portal().launch_options, None);
        assert_eq!(fx.portal().launch_name, None);
        assert_eq!(default_id().as_deref(), Some("gog:aaaaaaaaaa"));
    }

    #[tokio::test]
    async fn set_launch_options_replaces_the_folder_entries_and_keeps_the_store_ones() {
        let fx = Fixture::new().await;
        fx.scan(vec![scanned(json!({
            "launchOptions": [option("gog:aaaaaaaaaa", "store"), option("scan:1111111111", "scan")]
        }))]);
        let found: LaunchOption = from(option("scan:2222222222", "scan"));
        fx.service.set_launch_options(PORTAL, vec![found]).unwrap();
        assert_eq!(
            option_ids(&fx.portal()),
            vec!["gog:aaaaaaaaaa", "scan:2222222222"]
        );
    }
}

// PORT-NOTE: not in the TS tests: the parts written differently here (clear_metadata_field takes a field's name, the
// merges go field by field).
mod port_helpers {
    use super::*;

    #[tokio::test]
    async fn an_old_record_without_play_counters_or_user_data_loads_and_absorbs() {
        let fx = Fixture::with_portal().await;
        let mut old = to(&scanned_rom_card());
        for key in ["playtimeMinutes", "playCount", "user"] {
            old.as_object_mut().unwrap().remove(key);
        }
        let old: Game = from(old);
        fx.lib_store.upsert(old.clone());
        fx.play(PORTAL, Some(5));
        assert!(fx.service.absorb_game(&old.id, PORTAL));
        assert_match(
            &fx.portal(),
            json!({ "playtimeMinutes": 5, "playCount": 1, "user": {} }),
        );
    }

    /// A ROM card as library.json holds it.
    fn scanned_rom_card() -> Game {
        from(json!({
            "id": "rom:ps2:old",
            "source": "rom",
            "externalId": "ps2/Old.iso",
            "platformId": "ps2",
            "title": "Old",
            "sortTitle": "old",
            "installed": false,
            "launch": { "kind": "emulator", "systemId": "ps2", "romPath": "" },
            "tracking": { "mode": "spawned" },
            "hidden": false,
            "favorite": false,
            "playtimeMinutes": 0,
            "playCount": 0,
            "addedAt": "2026-01-01T00:00:00.000Z",
            "metadata": {},
            "media": {},
            "metadataStatus": "none",
            "user": {}
        }))
    }

    #[tokio::test]
    async fn clear_metadata_field_removes_a_field_by_its_name_in_the_file() {
        let fx = Fixture::with_portal().await;
        fx.metadata(
            PORTAL,
            json!({ "shortDescription": "s", "players": "1-2" }),
            false,
        );
        let service = &fx.service;
        assert!(service.clear_metadata_field(PORTAL, "shortDescription", None));
        assert!(!service.clear_metadata_field(PORTAL, "shortDescription", None));
        assert!(!service.clear_metadata_field("nope", "players", None));
        let GameMetadata {
            short_description,
            players,
            ..
        } = fx.portal().metadata;
        assert_eq!((short_description, players.as_deref()), (None, Some("1-2")));
    }

    // Port-only: TS spread the objects, so a field its types do not name took part like any other.
    #[tokio::test]
    async fn a_field_this_version_does_not_know_is_merged_and_cleared_like_the_others() {
        let fx = Fixture::with_portal().await;
        fx.metadata(PORTAL, json!({ "moods": ["Funny"], "players": "1" }), false);
        fx.metadata(PORTAL, json!({ "moods": ["Dark"], "pace": 3 }), false);
        assert_eq!(
            to(&fx.portal().metadata.unknown),
            json!({ "moods": ["Funny"], "pace": 3 })
        );
        fx.metadata(PORTAL, json!({ "moods": ["Dark"] }), true);
        assert_eq!(
            to(&fx.portal().metadata.unknown),
            json!({ "moods": ["Dark"], "pace": 3 })
        );
        assert!(fx.service.clear_metadata_field(PORTAL, "pace", None));
        assert!(!fx.service.clear_metadata_field(PORTAL, "pace", None));
        // A scan and the user's own changes leave them alone.
        fx.lib_store.patch(PORTAL, |game| {
            game.unknown.insert("rank".to_string(), json!(7));
        });
        fx.update(
            PORTAL,
            json!({ "favorite": true, "user": { "notes": "Mine" } }),
        );
        fx.scan(vec![scanned(json!({}))]);
        let game = fx.portal();
        assert_eq!(to(&game.unknown), json!({ "rank": 7 }));
        assert_eq!(to(&game.metadata.unknown), json!({ "moods": ["Dark"] }));
    }

    #[tokio::test]
    async fn a_blank_unknown_field_replaces_nothing_and_is_itself_replaced() {
        let fx = Fixture::with_portal().await;
        fx.lib_store.patch(PORTAL, |game| {
            for (key, value) in [
                ("moods", json!(["Funny"])),
                ("pace", json!(3)),
                ("tone", json!("")),
                ("themes", json!([])),
                ("mood", json!(null)),
            ] {
                game.metadata.unknown.insert(key.to_string(), value);
            }
        });
        // Nothing to say never replaces what is there, even when asked to overwrite.
        fx.metadata(PORTAL, json!({ "moods": [], "pace": null }), true);
        // An empty text, an empty list and null count as absent.
        fx.metadata(
            PORTAL,
            json!({ "moods": ["Dark"], "tone": "Dry", "themes": ["Space"], "mood": 1 }),
            false,
        );
        assert_eq!(
            to(&fx.portal().metadata.unknown),
            json!({ "moods": ["Funny"], "pace": 3, "tone": "Dry", "themes": ["Space"], "mood": 1 })
        );
    }

    #[tokio::test]
    async fn an_empty_list_never_replaces_a_field_and_sources_are_merged_or_replaced() {
        let fx = Fixture::with_portal().await;
        fx.metadata(
            PORTAL,
            json!({ "genres": ["Puzzle"], "sources": { "igdb": "1", "rawg": "2" } }),
            false,
        );
        fx.metadata(
            PORTAL,
            json!({ "genres": [], "sources": { "igdb": "3" } }),
            true,
        );
        assert_match(
            &fx.portal().metadata,
            json!({ "genres": ["Puzzle"], "sources": { "igdb": "3", "rawg": "2" } }),
        );
        fx.service
            .apply_metadata(
                PORTAL,
                ApplyMetadataUpdate {
                    metadata: Some(from(json!({ "sources": { "igdb": "4" } }))),
                    ..Default::default()
                },
                ApplyMetadataOptions {
                    replace_sources: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(to(&fx.portal().metadata.sources), json!({ "igdb": "4" }));
    }

    #[tokio::test]
    async fn a_rom_marked_removed_twice_still_restores_its_first_launch() {
        let fx = Fixture::new().await;
        let id = fx.scan_roms(vec![iso("Okami")]).new_game_ids.remove(0);
        fx.service.mark_rom_removed(&id, "github:a/b", None);
        fx.service.mark_rom_removed(&id, "github:c/d", None);
        let back = fx.service.restore_rom_removed(&id).expect("restored");
        let path = "D:\\ROMs\\ps2\\Okami.iso";
        assert_eq!(back.rom_path.as_deref(), Some(path));
        assert!(matches!(back.launch, LaunchSpec::Emulator { rom_path, .. } if rom_path == path));
    }
}
