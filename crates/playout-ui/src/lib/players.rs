//! The Players stat of a Steam game's page.

use playout_shared::types::GameMetadata;

/// What [`players_of`] answers: the number online now and the all-time peak, `None` for the one that is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Players {
    pub current: Option<i64>,
    pub peak: Option<i64>,
}

/// What the Players stat shows for a Steam game: the number online now (Steam's Web API) and the all-time peak
/// (SteamCharts; 0 when SteamCharts does not track the game). `None` when neither is known.
pub fn players_of(meta: &GameMetadata) -> Option<Players> {
    let current = meta.current_players.as_ref().map(|p| p.count.max(0));
    let peak = meta
        .peak_players
        .as_ref()
        .map(|p| p.count)
        .filter(|count| *count > 0);
    if current.is_none() && peak.is_none() {
        return None;
    }
    // The peak SteamCharts recorded can trail a new record set since it was read: never below the number online now.
    let peak = match (peak, current) {
        (Some(peak), Some(current)) => Some(peak.max(current)),
        _ => peak,
    };
    Some(Players { current, peak })
}

/// The orange bar's share of the green one (0-100): the number online now against the all-time peak.
pub fn current_share(current: Option<i64>, peak: Option<i64>) -> f64 {
    let Some(current) = current.filter(|n| *n > 0) else {
        return 0.0;
    };
    let Some(peak) = peak.filter(|n| *n > 0) else {
        return 100.0;
    };
    // A game with players always shows a sliver, however far below its peak.
    ((current as f64 / peak as f64) * 100.0).clamp(4.0, 100.0)
}
