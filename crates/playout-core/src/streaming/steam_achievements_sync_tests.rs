use serde_json::{json, Value};

use super::steam_achievements_sync::{
    parse_steam_id, parse_steam_reads, same_steam_account, steam_reads_to_send, MAX_STEAM_READS,
};
use crate::achievements::achievements_service::{SteamRead, SteamReadKind};

const NOW: i64 = 1_800_000_000_000;

fn read(app_id: i64, at: i64, kind: SteamReadKind, counts: Option<(i64, i64)>) -> SteamRead {
    SteamRead {
        game_id: format!("steam:{app_id}"),
        app_id,
        at,
        kind,
        unlocked: counts.map(|c| c.0),
        total: counts.map(|c| c.1),
    }
}

// describe('parseSteamReads')

#[test]
fn keeps_readable_answers_on_this_pc_clock_and_drops_broken_ones() {
    let out = parse_steam_reads(
        &json!([
            { "gameId": "steam:620", "appId": 620, "at": NOW - 5000, "kind": "counts", "unlocked": 3, "total": 51 },
            { "gameId": "steam:2640", "appId": 2640, "at": NOW - 4000, "kind": "none" },
            { "gameId": "steam:440", "appId": 440, "at": NOW - 3000, "kind": "empty" },
            // An id naming another app, counts without a total, more unlocked than total, an unknown kind, not a Steam
            // id.
            { "gameId": "steam:1", "appId": 2, "at": NOW, "kind": "none" },
            { "gameId": "steam:3", "appId": 3, "at": NOW, "kind": "counts", "unlocked": 1 },
            { "gameId": "steam:4", "appId": 4, "at": NOW, "kind": "counts", "unlocked": 9, "total": 3 },
            { "gameId": "steam:5", "appId": 5, "at": NOW, "kind": "maybe" },
            { "gameId": "gog:5", "appId": 5, "at": NOW, "kind": "none" },
            "junk"
        ]),
        NOW,
        // Their clock is 10 s ahead.
        10_000,
    );
    assert_eq!(
        out,
        Some(vec![
            read(620, NOW - 15_000, SteamReadKind::Counts, Some((3, 51))),
            read(2640, NOW - 14_000, SteamReadKind::None, None),
            read(440, NOW - 13_000, SteamReadKind::Empty, None),
        ])
    );
}

#[test]
fn ignores_a_tiny_clock_difference_drops_answers_from_the_future_and_caps_the_list() {
    let near = parse_steam_reads(
        &json!([{ "gameId": "steam:1", "appId": 1, "at": NOW, "kind": "none" }]),
        NOW,
        500,
    )
    .expect("a list");
    assert_eq!(near[0].at, NOW);
    assert_eq!(
        parse_steam_reads(
            &json!([{ "gameId": "steam:1", "appId": 1, "at": NOW + 25 * 3_600_000, "kind": "none" }]),
            NOW,
            0
        ),
        Some(vec![])
    );
    let many: Vec<Value> = (1..=MAX_STEAM_READS + 5)
        .map(|i| json!({ "gameId": format!("steam:{i}"), "appId": i, "at": NOW, "kind": "none" }))
        .collect();
    assert_eq!(
        parse_steam_reads(&Value::Array(many), NOW, 0).map(|reads| reads.len()),
        Some(MAX_STEAM_READS)
    );
    assert_eq!(parse_steam_reads(&json!({}), NOW, 0), None);
}

// describe('steamReadsToSend and the account check')

fn reads() -> Vec<SteamRead> {
    vec![
        read(620, 1, SteamReadKind::Counts, Some((1, 2))),
        read(2640, 3, SteamReadKind::None, None),
        read(440, 2, SteamReadKind::Empty, None),
    ]
}

fn ids(reads: &[SteamRead]) -> Vec<&str> {
    reads.iter().map(|r| r.game_id.as_str()).collect()
}

#[test]
fn sends_everything_newest_first_to_a_pc_reading_the_same_steam_account() {
    assert_eq!(
        ids(&steam_reads_to_send(&reads(), true)),
        ["steam:2640", "steam:440", "steam:620"]
    );
}

#[test]
fn sends_only_no_achievements_to_a_pc_reading_another_account_or_none() {
    assert_eq!(ids(&steam_reads_to_send(&reads(), false)), ["steam:2640"]);
}

#[test]
fn matches_accounts_by_steam_id64_only_when_both_are_known() {
    assert_eq!(
        parse_steam_id(&json!("76561197984228275")).as_deref(),
        Some("76561197984228275")
    );
    assert_eq!(parse_steam_id(&json!("123")), None);
    assert_eq!(parse_steam_id(&json!(76561197984i64)), None);
    assert!(same_steam_account(
        Some("76561197984228275"),
        Some("76561197984228275")
    ));
    assert!(!same_steam_account(
        Some("76561197984228275"),
        Some("76561197984228276")
    ));
    assert!(!same_steam_account(None, None));
}
