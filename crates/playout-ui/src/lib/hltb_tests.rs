use playout_shared::types::{Game, GameMetadataHltb};
use serde_json::{json, Value};

use super::hltb::{hltb_bucket_of, hltb_hours, hltb_uses_solo, ALL_HLTB, HLTB_BUCKETS};
use crate::testing::ui_test;

fn with_hltb(hltb: Option<Value>) -> Game {
    let mut game: Game = serde_json::from_value(json!({
        "id": "game",
        "source": "steam",
        "externalId": "game",
        "platformId": "steam",
        "title": "game",
        "sortTitle": "game",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "tracking": { "mode": "none" },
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
    .expect("a game");
    game.metadata.hltb = hltb.map(|times| {
        serde_json::from_value::<GameMetadataHltb>(times).expect("HowLongToBeat times")
    });
    game
}

// hltbHours

#[test]
fn goes_by_main_story_for_a_usual_game() {
    let game = with_hltb(Some(
        json!({ "main": 12, "extra": 20, "completionist": 40, "combined": false }),
    ));
    assert_eq!(hltb_hours(&game), Some(12.0));
    assert!(!hltb_uses_solo(&game));
}

/// As the HLTB page now does (Kingdom Hearts HD 1.5 + 2.5 ReMIX).
#[test]
fn goes_by_main_story_for_a_compilation_too() {
    let game = with_hltb(Some(json!({
        "main": 112.8,
        "extra": 155.7,
        "completionist": 303.6,
        "solo": 158.3,
        "combined": true
    })));
    assert_eq!(hltb_hours(&game), Some(112.8));
    assert!(!hltb_uses_solo(&game));
}

#[test]
fn falls_back_to_solo_for_a_game_without_a_main_story_time() {
    let game = with_hltb(Some(json!({ "solo": 4, "combined": false })));
    assert_eq!(hltb_hours(&game), Some(4.0));
    assert!(hltb_uses_solo(&game));
}

#[test]
fn uses_main_story_when_a_combined_game_has_no_solo_time_and_nothing_without_times() {
    let hours = |hltb: Option<Value>| hltb_hours(&with_hltb(hltb));
    assert_eq!(
        hours(Some(json!({ "main": 9, "combined": true }))),
        Some(9.0)
    );
    assert_eq!(hours(Some(json!({ "extra": 9 }))), None);
    assert_eq!(hours(None), None);
}

// hltbBucketOf

#[test]
fn puts_times_in_the_bands_of_the_filter_the_upper_bound_exclusive() {
    ui_test(async {
        let labels: Vec<String> = HLTB_BUCKETS.iter().map(|b| b.label()).collect();
        assert_eq!(
            labels,
            [
                "0-3 Hours",
                "3-10 Hours",
                "10-20 Hours",
                "20-50 Hours",
                "50-100 Hours",
                "100+ Hours"
            ]
        );
        let label = |hours: f64| -> String {
            let id = hltb_bucket_of(Some(hours)).expect("a band");
            let band = HLTB_BUCKETS.iter().find(|b| b.id == id);
            band.expect("a known band").label()
        };
        assert_eq!(label(0.5), "0-3 Hours");
        assert_eq!(label(3.0), "3-10 Hours");
        assert_eq!(label(9.9), "3-10 Hours");
        assert_eq!(label(20.0), "20-50 Hours");
        assert_eq!(label(67.2), "50-100 Hours");
        assert_eq!(label(100.0), "100+ Hours");
        assert_eq!(label(1500.0), "100+ Hours");
        assert_eq!(hltb_bucket_of(None), None);
        assert_eq!(hltb_bucket_of(Some(0.0)), None);
        assert!(!HLTB_BUCKETS.iter().any(|b| b.id == ALL_HLTB));
    });
}
