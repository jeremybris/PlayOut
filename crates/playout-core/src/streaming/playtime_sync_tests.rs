use std::cmp::Ordering;
use std::path::Path;

use playout_shared::types::{Game, PlaySession, SourceId};
use serde_json::{json, Value};

use super::playtime_sync::*;
use crate::logger::Logger;

const NOW_ISO: &str = "2026-11-17T12:00:00.000Z";

fn ms(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso)
        .unwrap()
        .timestamp_millis()
}

fn now() -> i64 {
    ms(NOW_ISO)
}

/// `{ ...value, ...overrides }`.
fn with(mut value: Value, overrides: Value) -> Value {
    for (key, v) in overrides.as_object().unwrap() {
        value[key] = v.clone();
    }
    value
}

fn wire(id: &str, overrides: Value) -> Value {
    with(
        json!({
            "id": id,
            "game": "steam:620",
            "startedAt": "2026-11-17T10:00:00.000Z",
            "endedAt": "2026-11-17T11:00:00.000Z",
            "minutes": 60
        }),
        overrides,
    )
}

fn session(id: &str, ended_at: Option<&str>) -> PlaySession {
    PlaySession {
        id: id.to_string(),
        game_id: "steam:620".to_string(),
        started_at: "2026-11-17T09:00:00.000Z".to_string(),
        ended_at: ended_at.map(str::to_string),
        minutes: 10,
        ..Default::default()
    }
}

/// A copy of a game: only what the store questions read.
#[derive(Debug, Clone, PartialEq)]
struct Copy {
    id: &'static str,
    source: SourceId,
    store_playtime_minutes: Option<i64>,
}

impl StoreCopy for Copy {
    fn source(&self) -> SourceId {
        self.source
    }
    fn store_playtime_minutes(&self) -> Option<i64> {
        self.store_playtime_minutes
    }
}

fn copy(id: &'static str, source: SourceId) -> Copy {
    Copy {
        id,
        source,
        store_playtime_minutes: None,
    }
}

fn game_of(source: &str) -> Game {
    serde_json::from_value(json!({
        "id": format!("{source}:1"), "source": source, "externalId": "1", "platformId": source,
        "title": "Game", "sortTitle": "game", "installed": true,
        "launch": { "kind": "uri", "uri": "" }, "tracking": { "mode": "none" },
        "hidden": false, "favorite": false, "playtimeMinutes": 0, "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z", "metadata": {}, "media": {}, "metadataStatus": "done", "user": {}
    }))
    .unwrap()
}

fn ids_and_minutes(out: Option<Vec<WireSession>>) -> Vec<(String, i64)> {
    out.unwrap()
        .into_iter()
        .map(|s| (s.id, s.minutes))
        .collect()
}

// --- parseWireSessions ---

#[test]
fn keeps_the_valid_sessions_the_first_of_each_id() {
    let raw = json!([
        wire("s_a", json!({})),
        wire("s_a", json!({ "minutes": 5 })),
        wire("bad id!", json!({})),
        wire("s_b", json!({ "minutes": -1 })),
        wire("s_c", json!({ "endedAt": "never" })),
        // Ends before it starts.
        wire("s_d", json!({ "endedAt": "2026-11-17T09:00:00.000Z" })),
        wire("s_e", json!({ "game": "" })),
        wire("s_f", json!({ "minutes": 1e9 })),
        "nope",
        wire("s_g", json!({ "minutes": 12.6 }))
    ]);
    assert_eq!(
        ids_and_minutes(parse_wire_sessions(&raw, now(), None)),
        [
            ("s_a".to_string(), 60),
            // More minutes than the session ran: cut to its start to end, never dropped.
            ("s_f".to_string(), 60),
            ("s_g".to_string(), 13)
        ]
    );
}

#[test]
fn keeps_a_session_longer_than_a_week_a_game_left_running_its_minutes_as_measured() {
    let raw = json!([wire(
        "s_long",
        json!({
            "startedAt": "2026-11-08T10:00:00.000Z",
            "endedAt": "2026-11-16T10:00:00.000Z",
            "minutes": 11_500
        })
    )]);
    assert_eq!(
        ids_and_minutes(parse_wire_sessions(&raw, now(), None)),
        [("s_long".to_string(), 11_500)]
    );
}

#[test]
fn keeps_a_known_store_and_a_session_naming_an_unknown_one_without_it() {
    let raw = json!([
        wire("s_a", json!({ "store": "steam" })),
        wire("s_b", json!({ "store": "nope" }))
    ]);
    let out: Vec<(String, Option<String>)> = parse_wire_sessions(&raw, now(), None)
        .unwrap()
        .into_iter()
        .map(|s| (s.id, s.store))
        .collect();
    assert_eq!(
        out,
        [
            ("s_a".to_string(), Some("steam".to_string())),
            ("s_b".to_string(), None)
        ]
    );
}

#[test]
fn refuses_what_is_not_a_list_or_too_long_a_list() {
    assert_eq!(parse_wire_sessions(&json!({}), now(), None), None);
    assert_eq!(parse_wire_sessions(&Value::Null, now(), None), None);
    assert_eq!(parse_wire_sessions(None, now(), None), None);
    let many: Vec<Value> = (0..=MAX_SESSIONS_PER_REQUEST)
        .map(|i| wire(&format!("s_{i}"), json!({})))
        .collect();
    assert_eq!(parse_wire_sessions(&Value::Array(many), now(), None), None);
}

#[test]
fn puts_the_times_on_this_pcs_clock_and_drops_a_session_more_than_a_day_ahead() {
    // The other PC's clock is an hour ahead.
    let raw = json!([
        wire("s_a", json!({})),
        wire(
            "s_late",
            json!({ "startedAt": "2026-11-19T10:00:00.000Z", "endedAt": "2026-11-19T11:00:00.000Z" })
        )
    ]);
    let out = parse_wire_sessions(&raw, now(), 3_600_000.0).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].id, "s_a");
    assert_eq!(out[0].started_at, "2026-11-17T09:00:00.000Z");
    assert_eq!(out[0].ended_at, "2026-11-17T10:00:00.000Z");
    // A difference under a second is the request's own timing.
    let out = parse_wire_sessions(&json!([wire("s_a", json!({}))]), now(), 400.0).unwrap();
    assert_eq!(out[0].started_at, "2026-11-17T10:00:00.000Z");
}

// --- cursors ---

fn cursor(at: i64, id: &str) -> SessionCursor {
    SessionCursor {
        at,
        id: id.to_string(),
    }
}

#[test]
fn orders_by_recorded_time_taken_here_else_ended_then_id() {
    // Still running.
    assert_eq!(cursor_of(&session("s_a", None)), None);
    let ended = "2026-11-17T10:00:00.000Z";
    assert_eq!(
        cursor_of(&session("s_a", Some(ended))),
        Some(cursor(ms(ended), "s_a"))
    );
    let taken = PlaySession {
        synced_at: Some("2026-11-17T11:30:00.000Z".to_string()),
        ..session("s_a", Some(ended))
    };
    assert_eq!(
        cursor_of(&taken).unwrap().at,
        ms("2026-11-17T11:30:00.000Z")
    );
    assert_eq!(
        compare_cursors(Some(&cursor(1, "b")), Some(&cursor(1, "a"))),
        Ordering::Greater
    );
    assert_eq!(
        compare_cursors(Some(&cursor(1, "b")), Some(&cursor(2, "a"))),
        Ordering::Less
    );
    assert_eq!(compare_cursors(None, Some(&cursor(0, "a"))), Ordering::Less);
    assert_eq!(compare_cursors(None, None), Ordering::Equal);
    assert_eq!(
        parse_cursor(&json!({ "at": 5, "id": "s_x" })),
        Some(cursor(5, "s_x"))
    );
    assert_eq!(parse_cursor(&json!({ "at": -1, "id": "s_x" })), None);
    assert_eq!(parse_cursor(&json!("x")), None);
}

#[test]
fn pages_sessions_in_recorded_order_including_ties_on_the_same_time() {
    let t = Some("2026-11-17T10:00:00.000Z");
    // Several sessions taken at once share their recorded time.
    let all = [
        session("s_c", t),
        session("s_a", t),
        session("s_run", None),
        session("s_b", t),
        PlaySession {
            game_id: "other".to_string(),
            ..session("s_x", t)
        },
    ];
    let keep = |s: &PlaySession| s.game_id == "steam:620";
    let ids =
        |page: &SessionsAfter| -> Vec<String> { page.page.iter().map(|s| s.id.clone()).collect() };
    let first = sessions_after(&all, keep, None, 2);
    assert_eq!(ids(&first), ["s_a", "s_b"]);
    assert!(first.more);
    let second = sessions_after(&all, keep, first.next.as_ref(), 2);
    assert_eq!(ids(&second), ["s_c"]);
    assert!(!second.more);
    let none = sessions_after(&all, keep, second.next.as_ref(), 2);
    assert_eq!(
        none,
        SessionsAfter {
            page: vec![],
            next: second.next,
            more: false
        }
    );
}

#[test]
fn names_the_store_whose_account_total_counts_a_session_and_picks_the_other_pcs_copy_of_it() {
    assert_eq!(
        account_total_store(&copy("steam:1", SourceId::Steam)),
        Some("steam")
    );
    assert_eq!(account_total_store(&copy("gog:1", SourceId::Gog)), None);
    let read = Copy {
        store_playtime_minutes: Some(5),
        ..copy("gog:1", SourceId::Gog)
    };
    assert_eq!(account_total_store(&read), Some("gog"));
    assert_eq!(account_total_store(&copy("rom:1", SourceId::Rom)), None);
    let own = session("s_a", Some("2026-11-17T10:00:00.000Z"));
    let (steam, gog) = (game_of("steam"), game_of("gog"));
    assert_eq!(
        to_wire(&own, "h:1", Some(&steam)).store.as_deref(),
        Some("steam")
    );
    assert_eq!(to_wire(&own, "h:1", Some(&gog)).store, None);
    // A session taken from another PC keeps the store it came with, whatever copy took it here.
    let taken = PlaySession {
        from: Some("pc".to_string()),
        store: Some("epic".to_string()),
        ..session("s_b", Some("2026-11-17T10:00:00.000Z"))
    };
    assert_eq!(
        to_wire(&taken, "h:1", Some(&steam)).store.as_deref(),
        Some("epic")
    );
    let copies = [
        copy("gog:1", SourceId::Gog),
        copy("steam:1", SourceId::Steam),
    ];
    assert_eq!(
        copy_for_store(&copies, Some("steam"), &copies[0]).id,
        "steam:1"
    );
    assert_eq!(
        copy_for_store(&copies, Some("epic"), &copies[0]).id,
        "gog:1"
    );
    assert_eq!(copy_for_store(&copies, None, &copies[0]).id, "gog:1");
}

#[test]
fn reads_game_ids_and_sends_a_session_by_the_id_the_other_pc_knows() {
    assert_eq!(
        parse_game_ids(&json!(["a", 1, "", "b\u{1}", "manual:x"])),
        Some(vec!["a".to_string(), "manual:x".to_string()])
    );
    assert_eq!(parse_game_ids(&json!("a")), None);
    let taken = PlaySession {
        from: Some("pc".to_string()),
        ..session("s_a", Some("2026-11-17T10:00:00.000Z"))
    };
    // As it crosses the wire: no `store` field at all.
    assert_eq!(
        serde_json::to_value(to_wire(&taken, "host:1", None)).unwrap(),
        json!({
            "id": "s_a",
            "game": "host:1",
            "startedAt": "2026-11-17T09:00:00.000Z",
            "endedAt": "2026-11-17T10:00:00.000Z",
            "minutes": 10
        })
    );
}

// --- createPlaytimeSyncState ---

fn state_in(file: &Path) -> PlaytimeSyncState {
    create_playtime_sync_state(CreatePlaytimeSyncStateOptions {
        file: file.to_path_buf(),
        log: Logger::silent(),
    })
}

#[tokio::test]
async fn keeps_each_hosts_cursors_across_a_restart_and_ignores_a_damaged_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("playtime-sync.json");
    let a = state_in(&file);
    a.load().await;
    assert_eq!(a.get("host-1"), PlaytimeHostState::default());
    let exchanged = PlaytimeHostState {
        sent: Some(cursor(5, "s_a")),
        sent_games: vec!["steam:620".to_string()],
        received: Some(cursor(7, "s_b")),
        received_games: vec!["rom:ps2:x".to_string()],
    };
    a.set("host-1", exchanged.clone());
    a.set("bad id!", PlaytimeHostState::default());
    a.flush().await;
    // The file the TypeScript version reads and writes, byte for byte.
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        concat!(
            r#"{"version":1,"hosts":{"host-1":{"sent":{"at":5,"id":"s_a"},"sentGames":["steam:620"],"#,
            r#""received":{"at":7,"id":"s_b"},"receivedGames":["rom:ps2:x"]}}}"#
        )
    );
    let b = state_in(&file);
    b.load().await;
    assert_eq!(b.get("host-1"), exchanged);
    std::fs::write(&file, r#"{"hosts":{"host-1":{"sent":"x","sentGames":5}}}"#).unwrap();
    b.load().await;
    assert_eq!(b.get("host-1"), PlaytimeHostState::default());
}
