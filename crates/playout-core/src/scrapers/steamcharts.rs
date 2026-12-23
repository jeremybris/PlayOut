// A Steam game's players on SteamCharts (steamcharts.com). Steam's own Web API only gives the number online now
// (ISteamUserStats/GetNumberOfCurrentPlayers, steam_store.rs); SteamCharts has recorded that number for every game it
// tracks since 2012 and publishes the history per game as JSON: [time ms, players] pairs, one per month at first, then
// per day and per hour. The highest value is the all-time peak; the last point (an hour or two old) is the number
// online lately, which the Active Players sort reads for the whole library (active_players.rs).

use std::sync::LazyLock;

use chrono::DateTime;
use indexmap::IndexMap;
use serde_json::Value;

use super::http::{http_json, HttpError, HttpOptions, RateLimiter, RequestInit};
use super::steam_store::paced;
use crate::achievements::gog::js::to_iso_string;
use crate::logger::{create_logger, Logger};

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("scrapers:steamcharts"));

pub const STEAMCHARTS_CHART_URL: &str = "https://steamcharts.com/app";

// A free community site: one request at a time, well apart.
static LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(paced(1.0), 1.0));
/// Held by the request in flight (the next one waits for it, in order): never two at once, whoever asks.
static IN_FLIGHT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A point's `[time, players]`; `None` unless it has both and the count is usable. The count is rounded.
fn usable_point(point: &Value) -> Option<(&Value, i64)> {
    let point = point.as_array()?;
    let (time, players) = (point.first()?, point.get(1)?.as_f64()?);
    (players >= 0.0).then(|| (time, (players + 0.5).floor() as i64))
}

/// The highest player count of a SteamCharts history; `None` when there is no usable point.
pub fn peak_of_chart(data: &Value) -> Option<i64> {
    data.as_array()?
        .iter()
        .filter_map(usable_point)
        .map(|(_, count)| count)
        .max()
}

/// What one read of a game's SteamCharts history says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChartPlayers {
    /// The players of the history's last usable point (the latest hour); `None` when no point has a usable time.
    pub current: Option<i64>,
    /// That point's time (ISO); `None` with `current`.
    pub at: Option<String>,
    /// The all-time peak (peak_of_chart).
    pub peak: i64,
}

/// SteamCharts' answer about a game (TS: `ChartPlayers | 'untracked'`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChartAnswer {
    Players(ChartPlayers),
    /// SteamCharts does not track the game.
    Untracked,
}

/// The latest count (the last point with a usable time and count) and the peak of a history; `None` without points.
pub fn players_of_chart(data: &Value) -> Option<ChartPlayers> {
    let peak = peak_of_chart(data)?;
    let last = data.as_array()?.iter().rev().find_map(|point| {
        let (time, count) = usable_point(point)?;
        let time = time.as_f64().filter(|time| *time > 0.0)?;
        let at = DateTime::from_timestamp_millis(time as i64)?;
        Some((count, to_iso_string(&at)))
    });
    let (current, at) = last.unzip();
    Some(ChartPlayers { current, at, peak })
}

/// One read of `app_id`'s SteamCharts history (chart-data.json): its latest count and peak, `Untracked` when
/// SteamCharts does not track the game (it answers 404 for those, or a history without points; nothing to ask again
/// soon), or `None` when it could not be read (offline, the site down, a bad app id).
pub async fn steam_charts_players(app_id: i64) -> Option<ChartAnswer> {
    if app_id <= 0 {
        return None;
    }
    let _turn = IN_FLIGHT.lock().await;
    LIMITER.take().await;
    let answer = http_json::<Value>(
        &format!("{STEAMCHARTS_CHART_URL}/{app_id}/chart-data.json"),
        RequestInit {
            headers: IndexMap::from([("Accept".to_string(), "application/json".to_string())]),
            ..RequestInit::default()
        },
        HttpOptions {
            timeout_ms: Some(15_000),
            retries: Some(1),
            ..HttpOptions::default()
        },
    )
    .await;
    match answer {
        Ok(data) => {
            Some(players_of_chart(&data).map_or(ChartAnswer::Untracked, ChartAnswer::Players))
        }
        Err(err)
            if err
                .downcast_ref::<HttpError>()
                .is_some_and(|http| http.status == 404) =>
        {
            Some(ChartAnswer::Untracked)
        }
        Err(err) => {
            LOG.debug(format!("players unavailable for {app_id}: {err}"));
            None
        }
    }
}

/// The all-time peak of `app_id` on SteamCharts: a number, `0` when SteamCharts does not track the game (it answers
/// 404 for those; nothing to ask again soon), or `None` when it could not be read (offline, the site down).
pub async fn steam_charts_peak(app_id: i64) -> Option<i64> {
    Some(match steam_charts_players(app_id).await? {
        ChartAnswer::Players(players) => players.peak,
        ChartAnswer::Untracked => 0,
    })
}
