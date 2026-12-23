// Port of src/main/store/sessions-store.test.ts.

use playout_shared::types::PlaySession;

use super::sessions_store::SessionsStore;

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-sessions-")
        .tempdir()
        .unwrap()
}

fn synced(id: &str) -> PlaySession {
    PlaySession {
        id: id.to_string(),
        game_id: "g".to_string(),
        started_at: "2026-01-01T00:00:00.000Z".to_string(),
        ended_at: Some("2026-01-01T01:00:00.000Z".to_string()),
        minutes: 60,
        from: Some("pc-b".to_string()),
        synced_at: None,
        store: None,
        unknown: Default::default(),
    }
}

fn ids(sessions: &[PlaySession]) -> Vec<&str> {
    sessions.iter().map(|s| s.id.as_str()).collect()
}

#[tokio::test]
async fn adds_sessions_from_another_pc_once_by_id() {
    let dir = temp_dir();
    let store = SessionsStore::new(dir.path().join("sessions.json"));
    let own = store.start("g", "2026-01-02T00:00:00.000Z");
    let added = store.add(&[synced("s_1"), synced("s_1"), synced("s_2")]);
    assert_eq!(ids(&added), vec!["s_1", "s_2"]);
    assert!(store.add(&[synced("s_1"), synced(&own.id)]).is_empty());
    assert_eq!(store.all().len(), 3);
}

#[tokio::test]
async fn still_knows_the_sessions_dropped_by_its_limit_after_a_restart_too() {
    let dir = temp_dir();
    let file = dir.path().join("sessions.json");
    let store = SessionsStore::new(file.clone());
    store.load().await.unwrap();
    store.add(&[synced("s_old")]);
    let many: Vec<PlaySession> = (0..10_000).map(|i| synced(&format!("s_{i}"))).collect();
    store.add(&many);
    assert_eq!(store.all().len(), 10_000);
    assert!(!store.all().iter().any(|s| s.id == "s_old"));
    assert!(store.has("s_old"));
    assert!(store.add(&[synced("s_old")]).is_empty());
    store.flush().await;
    let again = SessionsStore::new(file);
    again.load().await.unwrap();
    assert!(again.has("s_old"));
    assert!(again.has("s_9999"));
    assert!(!again.has("s_new"));
}

#[tokio::test]
async fn drops_sessions_taken_from_other_pcs_before_this_pcs_own() {
    let dir = temp_dir();
    let store = SessionsStore::new(dir.path().join("sessions.json"));
    let own = store.start("g", "2025-01-01T00:00:00.000Z");
    store.end(&own.id, "2025-01-01T01:00:00.000Z", 60);
    store.add(&[synced("s_first")]);
    let many: Vec<PlaySession> = (0..10_000).map(|i| synced(&format!("s_{i}"))).collect();
    store.add(&many);
    let all = store.all();
    assert_eq!(all.len(), 10_000);
    // The oldest is this PC's own: kept; the oldest taken ones went instead.
    assert_eq!(all[0].id, own.id);
    assert!(!all.iter().any(|s| s.id == "s_first" || s.id == "s_0"));
    assert!(store.has("s_first") && store.has("s_0"));
}

// Port-only: the TypeScript store kept every entry unchecked; a typed one must not lose a session over its minutes,
// nor the file over an entry that is no session.
#[tokio::test]
async fn keeps_sessions_with_odd_minutes_and_backs_the_file_up_when_an_entry_is_no_session() {
    let dir = temp_dir();
    let file = dir.path().join("sessions.json");
    let entry = |id: &str, minutes: serde_json::Value| {
        serde_json::json!({
            "id": id, "gameId": "g", "startedAt": "2026-01-01T00:00:00.000Z", "minutes": minutes
        })
    };
    let odd = serde_json::json!({
        "version": 1,
        "sessions": [entry("a", serde_json::json!(4.6)), entry("b", serde_json::json!(null))]
    });
    std::fs::write(&file, odd.to_string()).unwrap();
    let store = SessionsStore::new(file.clone());
    store.load().await.unwrap();
    let minutes: Vec<i64> = store.all().iter().map(|s| s.minutes).collect();
    assert_eq!(minutes, vec![5, 0]);
    assert!(!dir.path().join("sessions.json.bak").exists());

    let broken = serde_json::json!({
        "version": 1,
        "sessions": ["x", entry("c", serde_json::json!(1))]
    })
    .to_string();
    std::fs::write(&file, &broken).unwrap();
    let store = SessionsStore::new(file);
    store.load().await.unwrap();
    assert_eq!(ids(&store.all()), vec!["c"]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sessions.json.bak")).unwrap(),
        broken
    );
}

// Port-only: what a newer PlayOut wrote is still there after a load and a save.
#[tokio::test]
async fn sessions_keep_unknown_fields_and_the_entries_that_do_not_read_keep_their_place() {
    let dir = temp_dir();
    let file = dir.path().join("sessions.json");
    let session = |id: &str| {
        serde_json::json!({
            "id": id, "gameId": "g", "startedAt": "2026-01-01T00:00:00.000Z", "minutes": 5,
            "device": { "name": "Deck" }
        })
    };
    let saved = serde_json::json!({
        "version": 1,
        "sessions": [session("a"), { "kind": "note", "text": "x" }, 7, session("b"), "end"],
        "dropped": ["old"]
    });
    std::fs::write(&file, saved.to_string()).unwrap();
    let store = SessionsStore::new(file.clone());
    store.load().await.unwrap();
    assert_eq!(ids(&store.all()), vec!["a", "b"]);
    store.rekey("g", "h");
    assert!(store.try_flush().await);
    let mut expected = saved;
    expected["sessions"][0]["gameId"] = "h".into();
    expected["sessions"][3]["gameId"] = "h".into();
    let now = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&now).unwrap(),
        expected
    );
    // One backup, however often the file is loaded.
    let again = SessionsStore::new(file);
    again.load().await.unwrap();
    assert!(dir.path().join("sessions.json.bak").exists());
    assert!(!dir.path().join("sessions.json.bak.1").exists());
}

// Port-only: a session this version cannot read is still in the file, so the play time sync must not add it again.
#[tokio::test]
async fn knows_the_id_of_a_session_it_cannot_read() {
    let dir = temp_dir();
    let file = dir.path().join("sessions.json");
    let saved = serde_json::json!({
        "version": 1,
        "sessions": [{
            "id": "s_x", "gameId": "g", "startedAt": 5, "minutes": 5
        }]
    });
    std::fs::write(&file, saved.to_string()).unwrap();
    let store = SessionsStore::new(file);
    store.load().await.unwrap();
    assert!(store.all().is_empty());
    assert!(store.has("s_x"));
    assert_eq!(
        ids(&store.add(&[synced("s_x"), synced("s_y")])),
        vec!["s_y"]
    );
}
