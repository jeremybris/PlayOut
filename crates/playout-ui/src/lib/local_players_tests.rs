use playout_shared::types::GameMetadata;
use serde_json::{json, Value};

use super::local_players::{local_players_shown, MAX_LOCAL_PLAYERS};

fn shown(metadata: Value) -> Option<i64> {
    let metadata: GameMetadata = serde_json::from_value(metadata).expect("metadata");
    local_players_shown(&metadata)
}

#[test]
fn shows_launch_box_counts_up_to_eight_nothing_for_online_sized_counts_or_none() {
    assert_eq!(MAX_LOCAL_PLAYERS, 8);
    assert_eq!(shown(json!({ "localPlayers": { "max": 1 } })), Some(1));
    assert_eq!(
        shown(json!({ "localPlayers": { "max": 4, "coop": true } })),
        Some(4)
    );
    assert_eq!(shown(json!({ "localPlayers": { "max": 8 } })), Some(8));
    assert_eq!(shown(json!({ "localPlayers": { "max": 16 } })), None);
    assert_eq!(shown(json!({ "localPlayers": { "max": 64 } })), None);
    assert_eq!(shown(json!({ "localPlayers": { "missedAt": "T" } })), None);
    assert_eq!(shown(json!({})), None);
}
