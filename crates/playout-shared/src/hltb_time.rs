use crate::js_date::date_parse_ms;
use crate::types::{Game, GameMetadataHltb};

/// The HowLongToBeat time PlayOut goes by, in hours: "Main Story", else "Solo" for a game without a Main Story time.
/// None when HLTB has neither (a record with only Extra or Completionist times has no time either). One rule for
/// the UI (the H.L.T.B. filter, sort and game page) and the core (the H.L.T.B. sort's lookups of games without one).
pub fn hltb_time_hours(hltb: Option<&GameMetadataHltb>) -> Option<f64> {
    let hltb = hltb?;
    let hours = hltb.main.or(hltb.solo)?;
    (hours > 0.0).then_some(hours)
}

/// Whether a game has the time the H.L.T.B. sort goes by (hltb_time_hours). A record with only Extra or
/// Completionist times has none: the sort shows it under "No time yet".
pub fn has_hltb_times(game: &Game) -> bool {
    hltb_time_hours(game.metadata.hltb.as_ref()).is_some()
}

fn older_than(iso: &str, now: i64, ms: i64) -> bool {
    match date_parse_ms(iso) {
        None => true,
        Some(at) => now - at >= ms,
    }
}

/// Whether the H.L.T.B. sort looks a game up: no time (has_hltb_times), and never looked up (no record) or HLTB's
/// last answer is older than `miss_retry_ms`: its "no match" (`missedAt`), or a match without a Main Story or Solo
/// time (`updatedAt`; an unreadable or missing date counts as old). Never a host's game or one still waiting for its
/// import. The core's scrapers/hltb_times and the mock API both go by it.
pub fn hltb_times_due(game: &Game, now: i64, miss_retry_ms: i64) -> bool {
    if game.remote.is_some() || game.id.starts_with("remote:") {
        return false;
    }
    if has_hltb_times(game) {
        return false;
    }
    let Some(hltb) = game.metadata.hltb.as_ref() else {
        return game.metadata_status.as_str() != "pending";
    };
    if let Some(missed_at) = hltb.missed_at.as_deref().filter(|at| !at.is_empty()) {
        return older_than(missed_at, now, miss_retry_ms);
    }
    let answered = hltb.main.is_some()
        || hltb.solo.is_some()
        || hltb.extra.is_some()
        || hltb.completionist.is_some();
    // HLTB matched it but has no Main Story or Solo time (only Extra or Completionist): asked again like a miss.
    if answered {
        return older_than(hltb.updated_at.as_deref().unwrap_or(""), now, miss_retry_ms);
    }
    // A record with neither times nor a miss: never really answered.
    true
}
