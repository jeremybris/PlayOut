// Port of src/main/achievements/scan-scheduler.test.ts.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use playout_shared::types::PlaySession;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::scan_scheduler::{
    create_scan_record, create_scan_runner, date_parse_ms, fail_entries, last_session_times,
    played_after, read_entry, scan_backoff, scan_due, shared_failure, CreateScanRecordOptions,
    ScanEntries, ScanEntry, ScanRunnerOptions, ScanWrite, SCAN_PARK_AFTER,
};
use crate::scrapers::http::{HttpError, HttpErrorInfo};

const HOUR: i64 = 60 * 60 * 1000;

/// `new HttpError(message, { status, url: 'https://x', retryAfterMs })`.
fn http_error(message: &str, status: u16, retry_after_ms: Option<i64>) -> anyhow::Error {
    anyhow::Error::new(HttpError::new(
        message,
        HttpErrorInfo {
            status: status.into(),
            url: "https://x".into(),
            retry_after_ms: retry_after_ms.map(Into::into),
            ..Default::default()
        },
    ))
}

fn at() -> i64 {
    date_parse_ms("2026-11-01T12:00:00Z").expect("a date")
}

/// The `playedSince` of a game, its record line and its last session.
fn played<'a>(
    game: Option<&'a str>,
    entry: &'a ScanEntry,
    last_session: Option<i64>,
) -> impl Fn(i64) -> bool + 'a {
    move |since| played_after(&game, entry, since, last_session)
}

// --- scanDue and playedAfter ---

#[test]
fn reads_a_game_never_read_and_one_whose_failed_read_waited_long_enough() {
    let at = at();
    assert!(scan_due(None, at, |_| false));
    let waiting = ScanEntry {
        fails: Some(1),
        retry_at: Some(at + 1000),
        ..Default::default()
    };
    assert!(!scan_due(Some(&waiting), at, |_| false));
    let waited = ScanEntry {
        fails: Some(1),
        retry_at: Some(at - 1),
        ..Default::default()
    };
    assert!(scan_due(Some(&waited), at, |_| false));
}

#[test]
fn reads_a_game_again_only_after_it_was_played_since_its_last_read() {
    let at = at();
    let entry = ScanEntry {
        at: Some(at),
        seen: Some(Some("2026-10-30T10:00:00.000Z".to_string())),
        ..Default::default()
    };
    let game = Some("2026-10-30T10:00:00.000Z");
    assert!(!scan_due(
        Some(&entry),
        at + HOUR,
        played(game, &entry, None)
    ));
    // A PlayOut session ended after the read, a paired PC's session arrived, or the last played moved on.
    let ended = ScanEntry {
        played_at: Some(at + 1),
        ..entry.clone()
    };
    assert!(scan_due(
        Some(&ended),
        at + HOUR,
        played(game, &ended, None)
    ));
    assert!(scan_due(
        Some(&entry),
        at + HOUR,
        played(game, &entry, Some(at + 5))
    ));
    let later = Some("2026-11-02T10:00:00.000Z");
    assert!(scan_due(
        Some(&entry),
        at + HOUR,
        played(later, &entry, None)
    ));
}

#[test]
fn keeps_a_parked_game_until_it_is_played() {
    let at = at();
    let entry = ScanEntry {
        fails: Some(SCAN_PARK_AFTER),
        parked_at: Some(at),
        ..Default::default()
    };
    assert!(!scan_due(
        Some(&entry),
        at + 100 * HOUR,
        played(None, &entry, None)
    ));
    assert!(scan_due(
        Some(&entry),
        at + 100 * HOUR,
        played(None, &entry, Some(at + 10))
    ));
}

#[test]
fn records_the_last_played_seen_and_keeps_a_session_that_ended_after_the_read() {
    let at = at();
    let after = ScanEntry {
        played_at: Some(at + 5),
        ..Default::default()
    };
    assert_eq!(
        read_entry(&Some("x"), Some(&after), at),
        ScanEntry {
            at: Some(at),
            seen: Some(Some("x".to_string())),
            played_at: Some(at + 5),
            ..Default::default()
        }
    );
    let before = ScanEntry {
        played_at: Some(at - 5),
        ..Default::default()
    };
    let entry = read_entry(&None::<&str>, Some(&before), at);
    assert_eq!(
        entry,
        ScanEntry {
            at: Some(at),
            seen: Some(None),
            ..Default::default()
        }
    );
    // As the file holds it: `{ at, seen: null }`.
    assert_eq!(
        serde_json::to_value(&entry).expect("json"),
        json!({ "at": at, "seen": null })
    );
}

#[test]
fn takes_the_newest_session_of_each_game_a_synced_one_by_when_it_arrived() {
    let times = last_session_times(&[
        PlaySession {
            game_id: "a".into(),
            ended_at: Some("2026-11-01T00:00:00Z".into()),
            ..Default::default()
        },
        PlaySession {
            game_id: "a".into(),
            ended_at: Some("2026-10-01T00:00:00Z".into()),
            synced_at: Some("2026-11-03T00:00:00Z".into()),
            ..Default::default()
        },
        PlaySession {
            game_id: "b".into(),
            ..Default::default()
        },
    ]);
    assert_eq!(
        times.get("a").copied(),
        date_parse_ms("2026-11-03T00:00:00Z")
    );
    assert!(!times.contains_key("b"));
}

// --- failEntries ---

#[test]
fn waits_longer_after_each_failure_and_parks_a_game_after_five_in_a_row() {
    let mut table: ScanEntries<ScanEntry> = ScanEntries::new();
    table.insert(
        "a".into(),
        ScanEntry {
            at: Some(1),
            ..Default::default()
        },
    );
    let ids = ["a".to_string()];
    let now: i64 = 1_000_000;
    let err = anyhow::anyhow!("x");
    assert_eq!(
        fail_entries(&mut table, &ids, 1000, &err, Some(now)),
        (now + 1000) as f64
    );
    assert_eq!(
        fail_entries(&mut table, &ids, 1000, &err, Some(now)),
        (now + 2000) as f64
    );
    for _ in 2..SCAN_PARK_AFTER - 1 {
        fail_entries(&mut table, &ids, 1000, &err, Some(now));
    }
    assert_eq!(
        fail_entries(&mut table, &ids, 1000, &err, Some(now)),
        f64::INFINITY
    );
    let a = &table["a"];
    assert_eq!(a.at, Some(1));
    assert_eq!(a.fails, Some(SCAN_PARK_AFTER));
    assert_eq!(a.parked_at, Some(now));
    assert_eq!(a.retry_at, None);
}

#[test]
fn waits_at_least_as_long_as_the_servers_retry_after() {
    let mut table: ScanEntries<ScanEntry> = ScanEntries::new();
    let err = http_error("slow down", 429, Some(60_000));
    assert_eq!(
        fail_entries(&mut table, &["a".to_string()], 1000, &err, Some(0)),
        60_000.0
    );
    assert!(shared_failure(&err));
    assert!(!shared_failure(&http_error("gone", 404, None)));
    assert_eq!(scan_backoff(1000, 40), 6 * HOUR);
}

// Not in the TS tests: the waits and the dates only the port could get wrong.
#[test]
fn a_retry_after_past_the_end_of_time_waits_instead_of_wrapping_round() {
    let mut table: ScanEntries<ScanEntry> = ScanEntries::new();
    let err = http_error("slow down", 429, Some(i64::MAX));
    let now: i64 = 1_000_000;
    let retry = fail_entries(&mut table, &["a".to_string()], 1000, &err, Some(now));
    assert!(retry > now as f64);
    assert_eq!(table["a"].retry_at, Some(i64::MAX));
}

#[test]
fn reads_a_date_as_date_parse_does() {
    let at = Some(at());
    assert_eq!(date_parse_ms("2026-11-01T12:00:00.000Z"), at);
    assert_eq!(date_parse_ms("2026-11-01T12:00Z"), at);
    assert_eq!(date_parse_ms("2026-11-01T13:00:00+01:00"), at);
    assert_eq!(date_parse_ms("2026-11-01T13:00:00+0100"), at);
    assert_eq!(
        date_parse_ms("2026-11-01"),
        date_parse_ms("2026-11-01T00:00:00Z")
    );
    assert_eq!(date_parse_ms(""), None);
    assert_eq!(date_parse_ms("never"), None);
}

// --- createScanRecord ---

/// `ScanEntry & { none?: boolean }`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct TestEntry {
    #[serde(flatten)]
    scan: ScanEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    none: Option<bool>,
}

impl AsRef<ScanEntry> for TestEntry {
    fn as_ref(&self) -> &ScanEntry {
        &self.scan
    }
}

impl AsMut<ScanEntry> for TestEntry {
    fn as_mut(&mut self) -> &mut ScanEntry {
        &mut self.scan
    }
}

fn write() -> ScanWrite {
    Arc::new(|file, value: Value| {
        async move {
            tokio::fs::write(&file, serde_json::to_string(&value)?).await?;
            Ok(())
        }
        .boxed()
    })
}

#[tokio::test]
async fn gives_parked_games_one_more_try_on_start_applies_an_early_change_once_read_and_drops_games_that_left(
) {
    let dir = tempfile::Builder::new()
        .prefix("playout-scan-")
        .tempdir()
        .expect("a temp dir");
    let file = dir.path().join("scans.json");
    (write())(
        file.clone(),
        json!({ "a": { "at": 1, "fails": 5, "parkedAt": 2 }, "b": { "at": 1 }, "gone": { "at": 1 } }),
    )
    .await
    .expect("the record written");
    let record = create_scan_record::<TestEntry>(CreateScanRecordOptions {
        file: file.clone(),
        keep: Arc::new(|id| id != "gone"),
        write: write(),
        on_save_error: Arc::new(|_| {}),
    });
    record.change(|t| {
        t.shift_remove("b");
    });
    assert!(record.loaded().is_none());
    let table = record.load().await;
    {
        let table = table.lock();
        assert_eq!(
            table.get("a"),
            Some(&TestEntry {
                scan: ScanEntry {
                    at: Some(1),
                    ..Default::default()
                },
                none: None
            })
        );
        assert!(table.get("b").is_none());
    }
    record.save().await;
    let saved: Value =
        serde_json::from_str(&tokio::fs::read_to_string(&file).await.expect("the record"))
            .expect("json");
    assert_eq!(saved, json!({ "a": { "at": 1 } }));
}

// --- createScanRunner ---

/// Let the tasks a timer started (the timer's, then the pass's) run.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// vi.advanceTimersByTimeAsync on tokio's paused clock.
async fn advance(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    settle().await;
}

#[tokio::test]
async fn runs_one_pass_at_a_time_and_once_more_for_a_call_made_during_one() {
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());
    let runner = create_scan_runner(ScanRunnerOptions {
        start_delay_ms: 0,
        kick_delay_ms: 5,
        backoff_ms: 1000,
        pass: {
            let calls = calls.clone();
            let release = release.clone();
            Arc::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                let release = release.clone();
                async move {
                    release.notified().await;
                    Ok(())
                }
                .boxed()
            })
        },
        on_error: Arc::new(|_| {}),
    });
    let first = runner.run();
    drop(runner.run());
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(20)).await;
    release.notify_one();
    first.await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    runner.dispose();
}

#[tokio::test(start_paused = true)]
async fn waits_for_the_start_delay_then_pauses_longer_after_each_failure_until_a_pass_goes_through()
{
    let calls = Arc::new(AtomicUsize::new(0));
    let runner = create_scan_runner(ScanRunnerOptions {
        start_delay_ms: 1000,
        kick_delay_ms: 5,
        backoff_ms: 100,
        pass: {
            let calls = calls.clone();
            Arc::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }.boxed()
            })
        },
        on_error: Arc::new(|_| {}),
    });
    runner.run().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    advance(1000).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(runner.pause(None), 100);
    assert!(runner.paused_for() > 0);
    // A kick does not cut the pause short; the pass runs once it is over.
    runner.kick();
    advance(50).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    advance(60).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // A second failure in a row waits twice as long; a pass that went through starts over.
    assert_eq!(runner.pause(None), 200);
    runner.passed();
    assert_eq!(runner.pause(None), 100);
    runner.clear_pause();
    assert_eq!(runner.paused_for(), 0);
    runner.dispose();
}

// Not in the TS tests: JS has one thread, here a library change may be told from a thread outside the runtime.
#[tokio::test]
async fn a_kick_from_a_thread_outside_the_runtime_runs_a_pass() {
    let calls = Arc::new(AtomicUsize::new(0));
    let runner = create_scan_runner(ScanRunnerOptions {
        start_delay_ms: 0,
        kick_delay_ms: 5,
        backoff_ms: 1000,
        pass: {
            let calls = calls.clone();
            Arc::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }.boxed()
            })
        },
        on_error: Arc::new(|_| {}),
    });
    let elsewhere = runner.clone();
    std::thread::spawn(move || elsewhere.kick())
        .join()
        .expect("the kick");
    for _ in 0..200 {
        if calls.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    runner.dispose();
}
