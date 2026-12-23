use std::path::Path;

use chrono::{DateTime, SecondsFormat};
use indexmap::IndexSet;
use playout_shared::types::Game;
use serde_json::{json, Value};

use super::recency_relay::*;
use crate::logger::Logger;

const HOUR: i64 = 3_600_000;

fn ms(iso: &str) -> i64 {
    DateTime::parse_from_rfc3339(iso)
        .unwrap()
        .timestamp_millis()
}

/// Date.parse('2026-11-17T12:00:00.000Z')
fn now() -> i64 {
    ms("2026-11-17T12:00:00.000Z")
}

fn entry(game: &str, at: i64) -> RecencyEntry {
    RecencyEntry {
        game: game.to_string(),
        at,
    }
}

fn set(ids: &[&str]) -> IndexSet<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

fn relay_in(file: Option<&Path>) -> RecencyRelay {
    create_recency_relay(CreateRecencyRelayOptions {
        file: file.map(Path::to_path_buf),
        log: Logger::silent(),
    })
}

// --- isStoreGameId ---

#[test]
fn is_true_for_a_store_games_library_id_only() {
    for id in [
        "steam:620",
        "gog:1207658924",
        "epic:ns:item",
        "xbox:9NBLGGH4R315",
        "ea:x",
    ] {
        assert!(is_store_game_id(id), "{id}");
    }
    let long = format!("steam:{}", "9".repeat(201));
    for id in [
        "rom:snes/z.sfc",
        "manual:abc",
        "remote:host-1:steam:620",
        "steam:",
        "steam",
        "steam:6\n20",
        long.as_str(),
    ] {
        assert!(!is_store_game_id(id), "{id}");
    }
    // What is no text (the TS passed 620, null and undefined to the same check) is refused where it is read.
    assert!(parse_wanted(&json!([620, null])).is_empty());
}

// --- ownRecency ---

fn game(id: &str, last_played: Option<&str>, hidden: bool) -> Game {
    let mut raw = json!({
        "id": id, "source": id.split(':').next().unwrap(), "externalId": "x", "platformId": "pc",
        "title": "Game", "sortTitle": "game", "installed": true,
        "launch": { "kind": "uri", "uri": "" }, "tracking": { "mode": "none" },
        "hidden": hidden, "favorite": false, "playtimeMinutes": 0, "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z", "metadata": {}, "media": {}, "metadataStatus": "done", "user": {}
    });
    if let Some(at) = last_played {
        raw["lastPlayed"] = json!(at);
    }
    serde_json::from_value(raw).unwrap()
}

#[test]
fn sends_the_last_played_of_the_store_games_asked_for_never_a_hidden_unplayed_or_other_game() {
    let games = [
        game("steam:1", Some("2026-11-10T10:00:00.000Z"), false),
        game("gog:2", Some("2026-11-12T10:00:00.000Z"), false),
        game("steam:3", Some("2026-11-11T10:00:00.000Z"), true),
        game("steam:4", None, false),
        game("steam:5", Some("never"), false),
        game("rom:snes/z.sfc", Some("2026-11-13T10:00:00.000Z"), false),
        game("manual:abc", Some("2026-11-13T10:00:00.000Z"), false),
        game("steam:6", Some("2026-11-14T10:00:00.000Z"), false),
    ];
    assert_eq!(
        own_recency(&games, |g| g.id != "steam:6"),
        [
            entry("gog:2", ms("2026-11-12T10:00:00.000Z")),
            entry("steam:1", ms("2026-11-10T10:00:00.000Z"))
        ]
    );
}

#[test]
fn sends_the_most_recent_ones_only() {
    let games: Vec<Game> = (0..MAX_RECENCY_ENTRIES + 20)
        .map(|i| {
            let at = DateTime::from_timestamp_millis(now() - i as i64 * HOUR).unwrap();
            let iso = at.to_rfc3339_opts(SecondsFormat::Millis, true);
            game(&format!("steam:{i}"), Some(&iso), false)
        })
        .collect();
    let sent = own_recency(&games, |_| true);
    assert_eq!(sent.len(), MAX_RECENCY_ENTRIES);
    assert_eq!(sent[0], entry("steam:0", now()));
    let oldest = format!("steam:{MAX_RECENCY_ENTRIES}");
    assert!(!sent.iter().any(|e| e.game == oldest));
}

// --- parseRecency ---

#[test]
fn keeps_the_valid_dates_the_latest_of_each_game_latest_first() {
    let now = now();
    let raw = json!([
        { "game": "steam:1", "at": now - 3 * HOUR },
        { "game": "gog:2", "at": now - HOUR },
        { "game": "steam:1", "at": now - 2 * HOUR },
        { "game": "rom:snes/z.sfc", "at": now - HOUR },
        { "game": "steam:3", "at": "2026-11-17T10:00:00.000Z" },
        { "game": "steam:4", "at": f64::NAN },
        { "game": "steam:5", "at": 0 },
        { "game": "steam:6", "at": -5 },
        { "at": now },
        null,
        "junk"
    ]);
    assert_eq!(
        parse_recency(&raw, now, None).unwrap(),
        [entry("gog:2", now - HOUR), entry("steam:1", now - 2 * HOUR)]
    );
    assert_eq!(parse_recency(&json!([]), now, None), Some(vec![]));
}

#[test]
fn is_null_for_what_is_no_list_or_one_too_long() {
    let now = now();
    assert_eq!(parse_recency(None, now, None), None);
    assert_eq!(
        parse_recency(&json!({ "game": "steam:1", "at": now }), now, None),
        None
    );
    let mut many: Vec<Value> = (0..=MAX_RECENCY_ENTRIES)
        .map(|i| json!({ "game": format!("steam:{i}"), "at": now - HOUR }))
        .collect();
    assert_eq!(parse_recency(&json!(many), now, None), None);
    many.remove(0);
    assert_eq!(
        parse_recency(&json!(many), now, None).unwrap().len(),
        MAX_RECENCY_ENTRIES
    );
}

#[test]
fn puts_the_dates_on_this_pcs_clock_and_never_ahead_of_it() {
    let now = now();
    let raw = json!([{ "game": "steam:1", "at": now - HOUR }]);
    // The other PC's clock runs an hour ahead.
    assert_eq!(
        parse_recency(&raw, now, HOUR as f64).unwrap(),
        [entry("steam:1", now - 2 * HOUR)]
    );
    // Below a second the difference is the request's own timing.
    assert_eq!(
        parse_recency(&raw, now, 400.0).unwrap(),
        [entry("steam:1", now - HOUR)]
    );
    assert_eq!(
        parse_recency(&raw, now, f64::NAN).unwrap(),
        [entry("steam:1", now - HOUR)]
    );
    // Ahead of this PC's clock by less than a day: taken as now. Further: a wrong clock, dropped.
    let ahead = json!([
        { "game": "steam:1", "at": now + 3 * HOUR },
        { "game": "steam:2", "at": now + 25 * HOUR }
    ]);
    assert_eq!(
        parse_recency(&ahead, now, None).unwrap(),
        [entry("steam:1", now)]
    );
}

// --- latestRecency ---

#[test]
fn keeps_one_date_a_game_the_latest_in_a_stable_order_up_to_the_limit() {
    let entries = [
        entry("steam:b", 5),
        entry("steam:a", 5),
        entry("steam:c", 9),
        entry("steam:a", 3),
    ];
    assert_eq!(
        latest_recency(&entries, None),
        [
            entry("steam:c", 9),
            entry("steam:a", 5),
            entry("steam:b", 5)
        ]
    );
    assert_eq!(latest_recency(&entries, 1), [entry("steam:c", 9)]);
}

// --- the relay table ---

fn both() -> IndexSet<String> {
    set(&["steam:1", "gog:2"])
}

#[test]
fn keeps_the_latest_date_of_each_game_and_never_tells_a_pc_what_it_said_itself() {
    let now = now();
    let (t1, t2) = (now - 3 * HOUR, now - 2 * HOUR);
    let relay = relay_in(None);
    assert_eq!(
        relay.take(&[entry("steam:1", t1), entry("gog:2", t2)], "pc-a"),
        2
    );
    // An older or equal date changes nothing (and the PC it came from stays).
    assert_eq!(relay.take(&[entry("steam:1", t1)], "pc-b"), 0);
    assert_eq!(relay.take(&[entry("steam:1", t1 - HOUR)], "pc-b"), 0);
    assert_eq!(relay.entries_for("pc-a", &both()), []);
    assert_eq!(
        relay.entries_for("pc-b", &both()),
        [entry("gog:2", t2), entry("steam:1", t1)]
    );
    // A later play on another PC replaces it: now it is the first PC's to hear.
    assert_eq!(relay.take(&[entry("steam:1", now - HOUR)], "pc-b"), 1);
    assert_eq!(
        relay.entries_for("pc-a", &both()),
        [entry("steam:1", now - HOUR)]
    );
    assert_eq!(relay.entries_for("pc-b", &both()), [entry("gog:2", t2)]);
    assert_eq!(relay.entries_for("pc-c", &both()).len(), 2);
    // A sender that is no PC id is not kept.
    assert_eq!(relay.take(&[entry("steam:9", now)], "not a pc"), 0);
}

#[test]
fn a_date_that_comes_back_a_little_later_is_the_same_play_nothing_changes_and_it_stays_the_first_pcs(
) {
    let t1 = now() - 3 * HOUR;
    let relay = relay_in(None);
    let one = set(&["steam:1"]);
    assert!(!is_later_play(t1 + RECENCY_TOLERANCE_MS, t1));
    assert!(is_later_play(t1 + RECENCY_TOLERANCE_MS + 1, t1));
    assert!(is_later_play(t1, 0));
    assert!(!is_later_play(0, 0));
    relay.take(&[entry("steam:1", t1)], "pc-a");
    // pc-b took the date and sends it back: its two clock corrections put it some milliseconds later.
    for drift in [3, 6, 1000, RECENCY_TOLERANCE_MS] {
        assert_eq!(relay.take(&[entry("steam:1", t1 + drift)], "pc-b"), 0);
    }
    assert_eq!(relay.entries_for("pc-a", &one), []);
    assert_eq!(relay.entries_for("pc-b", &one), [entry("steam:1", t1)]);
    // A real later play is taken.
    let later = t1 + RECENCY_TOLERANCE_MS + 1;
    assert_eq!(relay.take(&[entry("steam:1", later)], "pc-b"), 1);
    assert_eq!(relay.entries_for("pc-a", &one), [entry("steam:1", later)]);
}

#[test]
fn tells_a_pc_only_about_the_games_it_names() {
    let (t1, t2) = (now() - 3 * HOUR, now() - 2 * HOUR);
    let relay = relay_in(None);
    relay.take(&[entry("steam:1", t1), entry("gog:2", t2)], "pc-a");
    assert_eq!(relay.entries_for("pc-b", &set(&[])), []);
    assert_eq!(
        relay.entries_for("pc-b", &set(&["gog:2", "steam:404"])),
        [entry("gog:2", t2)]
    );
    let wanted = parse_wanted(&json!([
        "gog:2",
        "gog:2",
        "rom:snes/z.sfc",
        7,
        null,
        "steam:1"
    ]));
    assert_eq!(wanted.into_iter().collect::<Vec<_>>(), ["gog:2", "steam:1"]);
    assert_eq!(parse_wanted(&json!("gog:2")).len(), 0);
    assert_eq!(parse_wanted(None).len(), 0);
    let many = json!(vec!["gog:2"; MAX_RECENCY_WANTED + 1]);
    assert_eq!(parse_wanted(&many).len(), 0);
}

#[tokio::test]
async fn a_pcs_list_replaces_what_it_sent_before_and_a_pc_that_is_forgotten_takes_its_dates_with_it(
) {
    let (t1, t2) = (now() - 3 * HOUR, now() - 2 * HOUR);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recency-relay.json");
    let relay = relay_in(Some(&path));
    relay.take(&[entry("steam:1", t1), entry("gog:2", t2)], "pc-a");
    relay.take(&[entry("steam:3", t2)], "pc-b");
    let all = set(&["steam:1", "gog:2", "steam:3"]);
    // pc-a hid steam:1 (it no longer lists it): the others are no longer told. pc-b's own date is not pc-a's to drop.
    assert_eq!(relay.take(&[entry("gog:2", t2)], "pc-a"), 1);
    assert_eq!(
        relay.entries_for("pc-c", &all),
        [entry("gog:2", t2), entry("steam:3", t2)]
    );
    // pc-a is unpaired.
    assert_eq!(relay.forget("pc-a"), 1);
    assert_eq!(relay.forget("pc-a"), 0);
    assert_eq!(relay.entries_for("pc-c", &all), [entry("steam:3", t2)]);
    relay.flush().await;
    let again = relay_in(Some(&path));
    again.load().await;
    assert_eq!(again.entries_for("pc-c", &all), [entry("steam:3", t2)]);
}

#[test]
fn keeps_the_most_recent_games_only() {
    let relay = relay_in(None);
    let many: Vec<RecencyEntry> = (0..MAX_RECENCY_ENTRIES)
        .map(|i| entry(&format!("steam:{i}"), 1000 + i as i64))
        .collect();
    relay.take(&many, "pc-a");
    relay.take(&[entry("gog:new", 5000)], "pc-c");
    let mut wanted = set(&["gog:new"]);
    wanted.extend(many.iter().map(|e| e.game.clone()));
    let kept = relay.entries_for("pc-b", &wanted);
    assert_eq!(kept.len(), MAX_RECENCY_ENTRIES);
    assert_eq!(kept[0], entry("gog:new", 5000));
    // The oldest one made room.
    assert!(!kept.iter().any(|e| e.game == "steam:0"));
}

#[tokio::test]
async fn is_kept_across_a_restart_and_a_damaged_file_is_an_empty_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recency-relay.json");
    let relay = relay_in(Some(&path));
    relay.load().await;
    relay.take(&[entry("steam:1", 100)], "pc-a");
    relay.take(&[entry("gog:2", 200)], "pc-b");
    relay.flush().await;
    // The file the TypeScript version reads and writes, byte for byte.
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r#"{"version":1,"games":{"steam:1":{"at":100,"from":"pc-a"},"gog:2":{"at":200,"from":"pc-b"}}}"#
    );
    let again = relay_in(Some(&path));
    // A date taken before the file was read stays when it is the later one.
    again.take(&[entry("steam:1", 150)], "pc-c");
    again.load().await;
    assert_eq!(
        again.entries_for("pc-z", &both()),
        [entry("gog:2", 200), entry("steam:1", 150)]
    );
    assert_eq!(again.entries_for("pc-b", &both()), [entry("steam:1", 150)]);
    again.flush().await;

    let damaged = json!({
        "games": {
            "steam:1": { "at": 100, "from": "pc-a" },
            "rom:snes/z.sfc": { "at": 100, "from": "pc-a" },
            "steam:2": { "at": "soon", "from": "pc-a" },
            "steam:3": { "at": 100, "from": "not a pc" },
            "steam:4": null
        }
    });
    std::fs::write(&path, damaged.to_string()).unwrap();
    let checked = relay_in(Some(&path));
    checked.load().await;
    let any = set(&["steam:1", "steam:2", "steam:3", "steam:4"]);
    assert_eq!(checked.entries_for("pc-z", &any), [entry("steam:1", 100)]);
    std::fs::write(&path, "{ not json").unwrap();
    let empty = relay_in(Some(&path));
    empty.load().await;
    assert_eq!(empty.entries_for("pc-z", &any), []);
}
