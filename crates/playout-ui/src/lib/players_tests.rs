use playout_shared::types::GameMetadata;
use serde_json::{json, Value};

use super::players::{current_share, players_of, Players};

const AT: &str = "2026-11-15T00:00:00.000Z";

fn of(metadata: Value) -> Option<Players> {
    let metadata: GameMetadata = serde_json::from_value(metadata).expect("metadata");
    players_of(&metadata)
}

#[test]
fn players_of_is_null_when_neither_number_is_known() {
    assert_eq!(of(json!({})), None);
    // 0: SteamCharts does not track the game.
    assert_eq!(
        of(json!({ "peakPlayers": { "count": 0, "updatedAt": AT } })),
        None
    );
}

#[test]
fn players_of_gives_both_numbers_the_peak_never_below_the_number_online_now() {
    assert_eq!(
        of(json!({
            "currentPlayers": { "count": 6731, "updatedAt": AT },
            "peakPlayers": { "count": 25642, "updatedAt": AT }
        })),
        Some(Players {
            current: Some(6731),
            peak: Some(25642)
        })
    );
    assert_eq!(
        of(json!({
            "currentPlayers": { "count": 30000, "updatedAt": AT },
            "peakPlayers": { "count": 25642, "updatedAt": AT }
        })),
        Some(Players {
            current: Some(30000),
            peak: Some(30000)
        })
    );
}

#[test]
fn players_of_shows_one_number_when_the_other_is_unknown() {
    assert_eq!(
        of(json!({ "currentPlayers": { "count": 40, "updatedAt": AT } })),
        Some(Players {
            current: Some(40),
            peak: None
        })
    );
    assert_eq!(
        of(json!({ "peakPlayers": { "count": 900, "updatedAt": AT } })),
        Some(Players {
            current: None,
            peak: Some(900)
        })
    );
}

#[test]
fn current_share_is_the_number_online_now_as_a_share_of_the_peak_with_a_visible_sliver() {
    // toBeCloseTo(28.8, 1): within 0.05.
    assert!((current_share(Some(136_228), Some(472_962)) - 28.8).abs() < 0.05);
    assert_eq!(current_share(Some(20_841), Some(953_426)), 4.0);
    assert_eq!(current_share(Some(5), Some(5)), 100.0);
}

#[test]
fn current_share_is_empty_with_nobody_online_full_without_a_peak() {
    assert_eq!(current_share(Some(0), Some(1000)), 0.0);
    assert_eq!(current_share(None, Some(1000)), 0.0);
    assert_eq!(current_share(Some(50), None), 100.0);
}
