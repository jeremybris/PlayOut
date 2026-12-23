//! Keeps the Active Players counts fresh while they are sorted by: the port of hooks/useActivePlayersRefresh.ts.

use crate::api::client::api;
use crate::react::*;
use crate::rt;

/// How often the counts are asked for again while the Active Players sort stays shown.
pub const ACTIVE_PLAYERS_REFRESH_MS: u64 = 60 * 60 * 1000;

/// While `shown` (the Library shows the Active Players sort, on any tab), ask the core to read SteamCharts' latest
/// player counts (scrapers/active_players): when it becomes shown (the sort picked, or the Library opened with it,
/// right after start-up too) and every hour after. The core skips counts younger than six hours and runs one read at a
/// time, so asking again is cheap; the games arrive as 'library:changed' batches and the grid re-sorts by itself.
pub fn use_active_players_refresh(shown: bool) {
    use_effect_with(shown, |shown| {
        if !*shown {
            return no_cleanup();
        }
        let refresh = || {
            rt::spawn_detached(async {
                if let Err(err) = api().refresh_active_players().await {
                    tracing::warn!("[playout:active-players] refreshActivePlayers failed: {err}");
                }
            });
        };
        refresh();
        let timer = rt::set_interval(ACTIVE_PLAYERS_REFRESH_MS, refresh);
        cleanup(move || rt::clear_interval(timer))
    });
}
