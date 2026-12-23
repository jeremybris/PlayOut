// Port of src/main/scrapers/steamcharts.test.ts.
//
// PORT-NOTE: the TS replaced `httpJson`; here the transport under it is stubbed (`set_fetch_for_tests`), so a failure
// SteamCharts answers with 503 (or none at all) is asked once more, on the paused clock. JSON has no NaN: the points
// the TS tests gave one have `null` there.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat};
use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::http::{set_fetch_for_tests, FetchRequest, FetchResponse};
use super::steamcharts::*;

#[derive(Clone)]
enum Answer {
    Json(Value),
    Status(u16),
    Offline,
}

/// The stubbed transport; dropping it puts the real one back.
struct Stub {
    urls: Arc<Mutex<Vec<String>>>,
    answer: Arc<Mutex<Answer>>,
    /// The most requests that were on their way at once (each takes 5 ms).
    most: Arc<AtomicUsize>,
}

impl Stub {
    fn answering(answer: Answer) -> Stub {
        let stub = Stub {
            urls: Arc::default(),
            answer: Arc::new(Mutex::new(answer)),
            most: Arc::default(),
        };
        let (urls, answer, most) = (stub.urls.clone(), stub.answer.clone(), stub.most.clone());
        let active = Arc::new(AtomicUsize::new(0));
        set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
            urls.lock().push(request.url);
            let answer = answer.lock().clone();
            let (active, most) = (active.clone(), most.clone());
            async move {
                most.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                let (status, body) = match answer {
                    Answer::Json(value) => (200, value.to_string()),
                    Answer::Status(status) => (status, String::new()),
                    Answer::Offline => anyhow::bail!("offline"),
                };
                Ok(FetchResponse {
                    status,
                    body: body.into_bytes(),
                    ..Default::default()
                })
            }
            .boxed()
        })));
        stub
    }

    fn answer(&self, answer: Answer) {
        *self.answer.lock() = answer;
    }

    fn urls(&self) -> Vec<String> {
        self.urls.lock().clone()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

fn iso(ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(ms).map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn players(current: i64, at: i64, peak: i64) -> ChartPlayers {
    ChartPlayers {
        current: Some(current),
        at: iso(at),
        peak,
    }
}

// --- peakOfChart ---

#[test]
fn is_the_highest_player_count_of_the_history() {
    assert_eq!(
        peak_of_chart(&json!([
            [1643673600000_i64, 807951],
            [1646092800000_i64, 952523],
            [1794776561000_i64, 23690]
        ])),
        Some(952523)
    );
}

#[test]
fn skips_malformed_points_and_is_null_without_any_usable_one() {
    assert_eq!(
        peak_of_chart(&json!([[1, "x"], [2], null, [3, -5], [4, 12.6]])),
        Some(13)
    );
    assert_eq!(peak_of_chart(&json!([])), None);
    assert_eq!(peak_of_chart(&json!({ "peak": 5 })), None);
    assert_eq!(peak_of_chart(&json!([[1, null]])), None);
}

// --- steamChartsPeak ---

#[tokio::test(start_paused = true)]
async fn reads_the_games_steamcharts_history() {
    let stub = Stub::answering(Answer::Json(json!([[1, 100], [2, 6731]])));
    assert_eq!(steam_charts_peak(1245620).await, Some(6731));
    assert_eq!(
        stub.urls()[0],
        format!("{STEAMCHARTS_CHART_URL}/1245620/chart-data.json")
    );
}

#[tokio::test(start_paused = true)]
async fn is_0_for_a_game_steamcharts_does_not_track_404_or_has_no_points_for() {
    let stub = Stub::answering(Answer::Status(404));
    assert_eq!(steam_charts_peak(10).await, Some(0));
    stub.answer(Answer::Json(json!([])));
    assert_eq!(steam_charts_peak(10).await, Some(0));
}

/// PORT-NOTE: the TS also asked for app id 1.5, which an `i64` cannot be.
#[tokio::test(start_paused = true)]
async fn is_null_when_steamcharts_cannot_be_read_and_for_a_bad_app_id() {
    let stub = Stub::answering(Answer::Status(503));
    assert_eq!(steam_charts_peak(10).await, None);
    stub.answer(Answer::Offline);
    assert_eq!(steam_charts_peak(10).await, None);
    assert_eq!(steam_charts_peak(0).await, None);
}

// --- playersOfChart ---

#[test]
fn is_the_last_points_count_and_time_and_the_peak() {
    assert_eq!(
        players_of_chart(&json!([
            [1341100800000_i64, 1642],
            [1795644122000_i64, 667694],
            [1795651271000_i64, 500886.4]
        ])),
        Some(players(500886, 1795651271000, 667694))
    );
}

#[test]
fn takes_the_last_usable_point_and_has_no_current_without_a_usable_time() {
    assert_eq!(
        players_of_chart(&json!([
            [1000, 5],
            [2000, 7],
            [3000, "x"],
            [null, 9],
            [4000]
        ])),
        Some(players(7, 2000, 9))
    );
    assert_eq!(
        players_of_chart(&json!([["when", 9]])),
        Some(ChartPlayers {
            current: None,
            at: None,
            peak: 9
        })
    );
}

#[test]
fn is_null_for_garbage_or_a_history_without_points() {
    assert_eq!(players_of_chart(&json!([])), None);
    assert_eq!(players_of_chart(&json!("<html>")), None);
    assert_eq!(players_of_chart(&json!({ "current": 5 })), None);
    assert_eq!(players_of_chart(&json!([[1, -1], null])), None);
}

// --- steamChartsPlayers ---

#[tokio::test(start_paused = true)]
async fn reads_the_games_steamcharts_history_once() {
    let stub = Stub::answering(Answer::Json(json!([[1000, 10], [2000, 4]])));
    assert_eq!(
        steam_charts_players(730).await,
        Some(ChartAnswer::Players(players(4, 2000, 10)))
    );
    assert_eq!(
        stub.urls(),
        [format!("{STEAMCHARTS_CHART_URL}/730/chart-data.json")]
    );
}

#[tokio::test(start_paused = true)]
async fn is_untracked_for_a_404_or_a_history_without_points_null_when_it_cannot_be_read() {
    let stub = Stub::answering(Answer::Status(404));
    assert_eq!(steam_charts_players(10).await, Some(ChartAnswer::Untracked));
    stub.answer(Answer::Json(json!([])));
    assert_eq!(steam_charts_players(10).await, Some(ChartAnswer::Untracked));
    stub.answer(Answer::Status(503));
    assert_eq!(steam_charts_players(10).await, None);
    stub.answer(Answer::Offline);
    assert_eq!(steam_charts_players(10).await, None);
    assert_eq!(steam_charts_players(-3).await, None);
}

#[tokio::test(start_paused = true)]
async fn never_has_two_requests_in_flight_at_once() {
    let stub = Stub::answering(Answer::Json(json!([[1, 1]])));
    tokio::join!(
        steam_charts_players(1),
        steam_charts_peak(2),
        steam_charts_players(3)
    );
    assert_eq!(stub.most.load(Ordering::SeqCst), 1);
    assert_eq!(stub.urls().len(), 3);
}
