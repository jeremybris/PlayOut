//! Port of `src/main/metadata-edits/remote-edits.test.ts`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use chrono::DateTime;
use parking_lot::Mutex;
use playout_shared::metadata_edit::{MetadataEdit, MetadataEditField};
use playout_shared::types::Game;
use serde::Serialize;
use serde_json::{json, Value};

use super::remote_edits::{
    empty_remote_edits, host_layer, normalize_remote_edits, remote_edit_key, RemoteEditsFile,
    RemoteEditsStore, RemoteMetadataEdits,
};

/// An in-memory stand-in for the JSON store.
struct MemoryStore {
    data: Mutex<RemoteEditsFile>,
    writes: AtomicUsize,
}

impl RemoteEditsStore for MemoryStore {
    fn get(&self) -> RemoteEditsFile {
        self.data.lock().clone()
    }

    fn set(&self, mutator: &mut dyn FnMut(&mut RemoteEditsFile)) -> RemoteEditsFile {
        let mut data = self.data.lock();
        mutator(&mut data);
        self.writes.fetch_add(1, Ordering::Relaxed);
        data.clone()
    }
}

fn memory_store() -> Arc<MemoryStore> {
    Arc::new(MemoryStore {
        data: Mutex::new(empty_remote_edits()),
        writes: AtomicUsize::new(0),
    })
}

/// A value as JSON, for the TS `toEqual` on plain objects.
fn j<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("serializable")
}

fn edit(value: Value) -> MetadataEdit {
    serde_json::from_value(value).expect("a metadata edit")
}

/// The TS tests' `hostGame(overrides, hostId)`: a host's SNES game with `overrides` laid over it; an `id` among them
/// is the host's id of the game.
fn host_game_of(overrides: Value, host_id: &str) -> Game {
    let host_game_id = overrides
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("rom:snes:abc")
        .to_string();
    let mut game = json!({
        "source": "rom",
        "externalId": "snes/Mega Man X (USA).sfc",
        "platformId": "snes",
        "title": "Mega Man X",
        "sortTitle": "mega man x",
        "installed": false,
        "owned": false,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        // PORT-NOTE: the TS helper left `metadataStatus` out (a cast); the Rust record needs it.
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(overrides)) = (game.as_object_mut(), overrides.as_object()) {
        for (key, value) in overrides {
            base.insert(key.clone(), value.clone());
        }
        base.insert(
            "id".to_string(),
            json!(format!("remote:{host_id}:{host_game_id}")),
        );
        base.insert(
            "remote".to_string(),
            json!({
                "hostId": host_id,
                "hostName": "Living Room",
                "hostGameId": host_game_id,
                "streamable": true,
                "downloadable": true
            }),
        );
    }
    serde_json::from_value(game).expect("a game")
}

fn host_game_with(overrides: Value) -> Game {
    host_game_of(overrides, "host-1")
}

fn host_game() -> Game {
    host_game_with(json!({}))
}

/// A `vi.fn()` listener: how often it was called.
fn counter() -> (Arc<AtomicUsize>, impl Fn() + Send + Sync + 'static) {
    let calls = Arc::new(AtomicUsize::new(0));
    let sink = calls.clone();
    (calls, move || {
        sink.fetch_add(1, Ordering::Relaxed);
    })
}

mod remote_edit_key_ {
    use super::*;

    #[test]
    fn is_the_games_cloud_key_the_same_whichever_host_offers_it() {
        assert_eq!(
            remote_edit_key(&host_game()).as_deref(),
            Some("snes-mega-man-x")
        );
        assert_eq!(
            remote_edit_key(&host_game_of(json!({}), "host-2")).as_deref(),
            Some("snes-mega-man-x")
        );
        assert_eq!(
            remote_edit_key(&host_game_with(
                json!({ "id": "steam:620", "source": "steam", "externalId": "620" })
            ))
            .as_deref(),
            Some("steam-620")
        );
    }

    #[test]
    fn falls_back_to_the_hosts_id_of_the_game_without_the_host_id() {
        let game = host_game_with(json!({ "id": "rom::x", "platformId": "", "externalId": "" }));
        assert_eq!(remote_edit_key(&game).as_deref(), Some("host-game:rom::x"));
    }
}

mod host_layer_ {
    use super::*;

    #[test]
    fn makes_the_host_owners_title_the_title_and_drops_user_data() {
        let game = host_game_with(json!({ "user": { "titleOverride": "MMX" } }));
        let layer = host_layer(&game);
        assert_eq!(layer.title, "MMX");
        assert_eq!(j(&layer.user), json!({}));
        assert_eq!(j(&game.user), json!({ "titleOverride": "MMX" }));
    }
}

mod remote_metadata_edits {
    use super::*;

    #[test]
    fn saves_merges_and_clears_an_edit_and_tells_its_listeners() {
        let store = memory_store();
        let at = DateTime::parse_from_rfc3339("2026-11-17T00:00:00Z")
            .expect("a date")
            .timestamp_millis();
        let edits = RemoteMetadataEdits::with_now(store.clone(), move || at);
        let (calls, listener) = counter();
        let _off = edits.on_change(listener);
        let game = host_game();
        assert_eq!(
            j(&edits
                .set(
                    &game,
                    &edit(json!({ "title": "Rockman X", "genres": ["Action"] })),
                    None
                )
                .expect("saved")),
            json!({ "title": "Rockman X", "genres": ["Action"] })
        );
        assert_eq!(
            j(&edits
                .set(
                    &game,
                    &edit(json!({ "localPlayers": 1 })),
                    Some(&[MetadataEditField::Genres])
                )
                .expect("saved")),
            json!({ "title": "Rockman X", "localPlayers": 1 })
        );
        let stored = store
            .get()
            .games
            .get("snes-mega-man-x")
            .cloned()
            .expect("an entry");
        assert_eq!(stored.host_game_ids, vec!["rom:snes:abc"]);
        assert_eq!(stored.updated_at, "2026-11-17T00:00:00.000Z");
        // An empty title removes the title edit.
        assert_eq!(
            j(&edits
                .set(&game, &edit(json!({ "title": "  " })), None)
                .expect("saved")),
            json!({ "localPlayers": 1 })
        );
        assert_eq!(
            j(&edits
                .clear(&game, Some(&[MetadataEditField::LocalPlayers]))
                .expect("cleared")),
            json!({})
        );
        assert_eq!(j(&store.get().games), json!({}));
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        assert_eq!(store.writes.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn tidies_the_fields_the_cloud_now_carries_with_the_same_value() {
        let store = memory_store();
        let edits = RemoteMetadataEdits::new(store.clone());
        let (calls, listener) = counter();
        edits
            .set(
                &host_game(),
                &edit(json!({ "description": "D1", "genres": ["Action"] })),
                None,
            )
            .expect("saved");
        let _off = edits.on_change(listener);
        // Another key, or a different value: nothing changes.
        assert_eq!(
            edits.tidy("snes-other", &edit(json!({ "description": "D1" }))),
            Vec::<MetadataEditField>::new()
        );
        assert_eq!(
            edits.tidy("snes-mega-man-x", &edit(json!({ "description": "D2" }))),
            Vec::<MetadataEditField>::new()
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            edits.tidy(
                "snes-mega-man-x",
                &edit(json!({ "description": "D1", "hltb": { "main": 3 } }))
            ),
            vec![MetadataEditField::Description]
        );
        assert_eq!(j(&edits.get(&host_game())), json!({ "genres": ["Action"] }));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // The last field gone: the entry goes.
        assert_eq!(
            edits.tidy("snes-mega-man-x", &edit(json!({ "genres": ["Action"] }))),
            vec![MetadataEditField::Genres]
        );
        assert_eq!(j(&store.get().games), json!({}));
    }

    #[test]
    fn moves_an_entry_stored_under_host_game_id_to_the_games_cloud_key_once_it_has_one() {
        let store = memory_store();
        let edits = RemoteMetadataEdits::new(store.clone());
        let unknown = host_game_with(json!({ "id": "rom::x", "platformId": "", "externalId": "" }));
        edits
            .set(&unknown, &edit(json!({ "genres": ["Action"] })), None)
            .expect("saved");
        assert_eq!(
            store.get().games.keys().cloned().collect::<Vec<_>>(),
            vec!["host-game:rom::x"]
        );
        // The host identified the game: the same host id, now with a cloud key.
        let known = host_game_with(json!({ "id": "rom::x" }));
        assert_eq!(
            j(&edits
                .set(&known, &edit(json!({ "description": "D1" })), None)
                .expect("saved")),
            json!({ "genres": ["Action"], "description": "D1" })
        );
        assert_eq!(
            store.get().games.keys().cloned().collect::<Vec<_>>(),
            vec!["snes-mega-man-x"]
        );
        assert_eq!(
            store.get().games["snes-mega-man-x"].host_game_ids,
            vec!["rom::x"]
        );
        // The cloud's confirmation under that key finds it.
        assert_eq!(
            edits.tidy("snes-mega-man-x", &edit(json!({ "description": "D1" }))),
            vec![MetadataEditField::Description]
        );
        assert_eq!(j(&edits.get(&known)), json!({ "genres": ["Action"] }));
    }

    #[test]
    fn finds_the_edit_from_another_host_and_by_the_host_game_id_when_the_key_changed() {
        let store = memory_store();
        let edits = RemoteMetadataEdits::new(store);
        edits
            .set(&host_game(), &edit(json!({ "description": "Mine" })), None)
            .expect("saved");
        assert_eq!(
            j(&edits.get(&host_game_of(json!({}), "host-2"))),
            json!({ "description": "Mine" })
        );
        // The host learned a serial (another key): the host's id of it still finds the edit.
        let renamed = host_game_with(json!({ "externalId": "snes/MMX.sfc" }));
        assert_eq!(j(&edits.get(&renamed)), json!({ "description": "Mine" }));
        assert_eq!(
            j(&edits.get(&host_game_with(
                json!({ "id": "rom:snes:other", "externalId": "snes/Other.sfc" })
            ))),
            json!({})
        );
    }

    #[test]
    fn gives_a_downloaded_game_the_edit_by_its_key_else_by_the_hosts_id_of_it() {
        let edits = RemoteMetadataEdits::new(memory_store());
        edits
            .set(
                &host_game(),
                &edit(json!({ "genres": ["Platformer"] })),
                None,
            )
            .expect("saved");
        let mut local = host_game();
        local.id = "rom:snes:local".to_string();
        local.remote = None;
        local.rom_path = Some("D:/roms/snes/Mega Man X (USA).sfc".to_string());
        assert_eq!(
            j(&edits.for_local(&local, None)),
            json!({ "genres": ["Platformer"] })
        );
        let mut elsewhere = local.clone();
        elsewhere.rom_path = Some("D:/roms/snes/Renamed.sfc".to_string());
        elsewhere.external_id = "snes/Renamed.sfc".to_string();
        assert_eq!(edits.for_local(&elsewhere, None), None);
        assert_eq!(
            j(&edits.for_local(&elsewhere, Some("rom:snes:abc"))),
            json!({ "genres": ["Platformer"] })
        );
    }

    // Not in the original (one thread there): changes made at the same time must not undo each other.
    #[test]
    fn keeps_every_field_when_changes_come_from_several_threads() {
        for _ in 0..50 {
            let edits = RemoteMetadataEdits::new(memory_store());
            let game = host_game();
            edits
                .set(&game, &edit(json!({ "description": "D1" })), None)
                .expect("saved");
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for change in [
                    json!({ "genres": ["Action"] }),
                    json!({ "tags": ["A"] }),
                    json!({ "localPlayers": 2 }),
                ] {
                    let (edits, game, start) = (&edits, &game, &start);
                    scope.spawn(move || {
                        let change = edit(change);
                        start.wait();
                        edits.set(game, &change, None).expect("saved");
                    });
                }
                start.wait();
                edits.tidy("snes-mega-man-x", &edit(json!({ "description": "D1" })));
            });
            assert_eq!(
                j(&edits.get(&game)),
                json!({ "genres": ["Action"], "tags": ["A"], "localPlayers": 2 })
            );
        }
    }

    #[test]
    fn reads_only_valid_entries_from_the_file() {
        let file = normalize_remote_edits(&json!({
            "games": {
                "steam-620": {
                    "edit": { "genres": ["Puzzle"] },
                    "hostGameIds": ["steam:620", 3],
                    "updatedAt": "x"
                },
                "bad": { "edit": { "localPlayers": "many" } },
                "empty": { "edit": {} },
                "nothing": null
            }
        }));
        assert_eq!(
            j(&file),
            json!({
                "version": 1,
                "games": {
                    "steam-620": {
                        "edit": { "genres": ["Puzzle"] },
                        "hostGameIds": ["steam:620"],
                        "updatedAt": "x"
                    }
                }
            })
        );
        assert_eq!(normalize_remote_edits(&Value::Null), empty_remote_edits());
    }
}
