// Port of src/main/streaming/host-achievements.test.ts.

use serde_json::{json, Value};

use super::host_achievements::{
    sanitize_achievements_info, sanitize_achievements_summary, AchievementsSummary,
    MAX_ACHIEVEMENTS,
};

fn steam_list() -> Value {
    json!({
        "provider": "steam",
        "total": 3,
        "unlocked": 1,
        "list": [
            {
                "id": "ACH_1",
                "name": "First",
                "description": "Do the first thing",
                "unlocked": true,
                "unlockedAt": "2026-10-01T10:00:00.000Z",
                "icon": "https://cdn.example.com/1.jpg"
            },
            { "id": "ACH_2", "name": "Second", "unlocked": false, "hidden": true },
            { "id": "ACH_3", "name": "Third", "unlocked": false }
        ]
    })
}

/// The list with some of its fields replaced.
fn steam_list_with(over: Value) -> Value {
    let mut list = steam_list();
    for (key, value) in over.as_object().unwrap() {
        list[key] = value.clone();
    }
    list
}

fn sanitized(raw: &Value) -> Value {
    serde_json::to_value(sanitize_achievements_info(raw).unwrap()).unwrap()
}

#[test]
fn info_keeps_a_well_formed_list_as_it_is() {
    assert_eq!(sanitized(&steam_list()), steam_list());
    let retro = json!({
        "provider": "retroachievements",
        "total": 1,
        "unlocked": 1,
        "points": { "earned": 10, "total": 10 },
        "url": "https://retroachievements.org/game/1",
        "list": [{ "id": "7", "name": "Ring", "unlocked": true, "points": 10, "hardcore": true }]
    });
    assert_eq!(sanitized(&retro), retro);
    let epic = json!({
        "provider": "epic",
        "total": 1,
        "unlocked": 1,
        "points": { "earned": 5, "total": 5 },
        "url": "https://store.epicgames.com/en-US/p/hades",
        "list": [{ "id": "AchOne", "name": "One", "unlocked": true, "points": 5 }]
    });
    assert_eq!(sanitized(&epic), epic);
}

#[test]
fn info_is_none_for_what_is_not_a_list() {
    let too_many = vec![Value::Null; MAX_ACHIEVEMENTS + 1];
    for raw in [
        Value::Null,
        json!("x"),
        json!({ "total": 1, "unlocked": 0 }),
        json!({ "total": -1, "unlocked": 0, "list": [] }),
        json!({ "total": 1, "unlocked": 0, "list": too_many }),
    ] {
        assert_eq!(sanitize_achievements_info(&raw), None);
    }
}

#[test]
fn info_drops_broken_entries_and_fields_and_repeated_ids() {
    let info = sanitize_achievements_info(&steam_list_with(json!({
        "provider": "xbox",
        "url": "javascript:alert(1)",
        "points": { "earned": 20, "total": 10 },
        "list": [
            { "id": "A", "name": "Fine", "unlocked": true, "icon": "file:///C:/secret.png", "points": -3 },
            { "id": "A", "name": "Again", "unlocked": false },
            { "id": "", "name": "No id", "unlocked": false },
            { "id": "B", "name": "No state" },
            { "id": "C", "name": "x".repeat(5000), "unlocked": false, "unlockedAt": "yesterday" },
            "junk"
        ]
    })))
    .unwrap();
    assert_eq!(info.provider, None);
    assert_eq!(info.url, None);
    assert_eq!(info.points, None);
    let ids: Vec<&str> = info.list.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, ["A", "C"]);
    assert_eq!(
        serde_json::to_value(&info.list[0]).unwrap(),
        json!({ "id": "A", "name": "Fine", "unlocked": true })
    );
    assert_eq!(info.list[1].name.len(), 300);
    assert_eq!(info.list[1].unlocked_at, None);
}

#[test]
fn info_keeps_the_counts_within_the_list() {
    let info =
        sanitize_achievements_info(&steam_list_with(json!({ "total": 1, "unlocked": 9 }))).unwrap();
    assert_eq!((info.total, info.unlocked), (3, 3));
}

#[test]
fn summary_takes_unlocked_of_total() {
    let summary = |raw: Value| sanitize_achievements_summary(&raw);
    assert_eq!(
        summary(json!({ "unlocked": 0, "total": 4, "updatedAt": "x" })),
        Some(AchievementsSummary {
            unlocked: 0,
            total: 4
        })
    );
    assert_eq!(summary(json!({ "unlocked": 5, "total": 4 })), None);
    assert_eq!(summary(json!({ "unlocked": 0, "total": 0 })), None);
    assert_eq!(sanitize_achievements_summary(None::<&Value>), None);
}
