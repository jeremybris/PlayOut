//! How many players a game's page shows for one couch.

use playout_shared::types::GameMetadata;

/// Most players the game page's controller badge shows. LaunchBox's MaxPlayers counts online players too (16, 32, 64
/// and more for online games); up to eight it is almost always people on one couch, so larger counts show nothing.
pub const MAX_LOCAL_PLAYERS: i64 = 8;

/// How many local players the game page shows for a game; `None` when there is no count to show.
pub fn local_players_shown(metadata: &GameMetadata) -> Option<i64> {
    let max = metadata.local_players.as_ref()?.max?;
    (1..=MAX_LOCAL_PLAYERS).contains(&max).then_some(max)
}
