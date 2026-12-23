// metadata-service.test.ts: describe('HowLongToBeat: Solo times for games looked up before') and
// describe('HowLongToBeat: the H.L.T.B. sort looks up games without times').
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{HltbProgress, PlayOutEvent, PlayOutEventName, SourceId};
use serde_json::{json, Value};

use super::support::*;
use super::{HADES, PORTAL};
use crate::scrapers::hltb_times::{HltbTimesLookup, HltbTimesOutcome};
use crate::scrapers::metadata_service::HLTB_MATCH_RULES;

const DAY: i64 = 24 * 60 * 60 * 1000;

type Asked = Arc<Mutex<Vec<String>>>;

fn old(main: f64) -> Value {
    json!({ "main": main, "updatedAt": "2026-01-01T00:00:00.000Z" })
}

/// Records the title of every lookup and gives each the same answer.
fn recording(asked: &Asked, times: Option<Value>, failed: bool) -> HltbTimesLookup {
    let asked = Arc::clone(asked);
    hltb_outcome(move |title, _, _| {
        asked.lock().push(title.to_string());
        (times.clone(), failed)
    })
}

fn with_outcome(lookup: HltbTimesLookup) -> Extras {
    Extras {
        hltb_outcome: Some(lookup),
        ..Default::default()
    }
}

fn hltb_reports(h: &Harness) -> Arc<Mutex<Vec<HltbProgress>>> {
    let reports: Arc<Mutex<Vec<HltbProgress>>> = Arc::default();
    let seen = Arc::clone(&reports);
    let _ = h.events.on(PlayOutEventName::HltbProgress, move |event| {
        if let PlayOutEvent::HltbProgress(p) = event {
            seen.lock().push(p.clone());
        }
    });
    reports
}

fn main_time(h: &Harness, id: &str) -> Option<f64> {
    h.game(id).metadata.hltb.and_then(|times| times.main)
}

// describe('HowLongToBeat: Solo times for games looked up before')

#[tokio::test]
async fn looks_up_again_the_games_whose_hltb_times_predate_solo_times_once() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.scan(SourceId::Epic, &[epic_game()]);
    h.overwrite(PORTAL, json!({ "metadata": { "hltb": old(8.6) } }));
    h.overwrite(
        HADES,
        json!({
            "metadata": {
                "hltb": { "main": 20, "combined": false, "updatedAt": "2026-01-01T00:00:00.000Z" }
            }
        }),
    );
    let asked: Asked = Arc::default();
    let titles = Arc::clone(&asked);
    let svc = h.create(
        &[],
        Extras {
            hltb: Some(hltb(move |title, _, _| {
                titles.lock().push(title.to_string());
                Some(json!({ "main": 60.4, "solo": 67.2, "combined": true }))
            })),
            ..Default::default()
        },
    );
    svc.backfill_hltb().await.expect("done");
    // Hades already carries the flag: not asked.
    assert_eq!(*asked.lock(), ["Portal 2"]);
    assert_match(
        &h.game(PORTAL).metadata.hltb,
        json!({ "main": 60.4, "solo": 67.2, "combined": true }),
    );
    assert_eq!(main_time(&h, HADES), Some(20.0));
    // Once per run.
    svc.backfill_hltb().await.expect("done");
    assert_eq!(asked.lock().len(), 1);
}

#[tokio::test]
async fn keeps_the_old_times_when_hltb_does_not_answer_and_stops_after_five_failures_in_a_row() {
    let h = Harness::new().await;
    let scans: Vec<_> = (0..7)
        .map(|i| steam_scan(100 + i, &format!("Game {i}")))
        .collect();
    for id in h.scan(SourceId::Steam, &scans) {
        h.overwrite(&id, json!({ "metadata": { "hltb": old(5.0) } }));
    }
    let asked: Asked = Arc::default();
    let svc = h.create(&[], with_outcome(recording(&asked, None, true)));
    svc.backfill_hltb().await.expect("done");
    assert_eq!(asked.lock().len(), 5);
    assert_same(&h.game("steam:100").metadata.hltb, old(5.0));
}

#[tokio::test]
async fn looks_up_again_a_scraped_game_that_has_no_times_and_records_a_real_no_match_for_a_month() {
    let h = Harness::new().await;
    // Phoenix Wright: Ace Attorney Trilogy before the year fix: scraped, no HLTB times.
    h.scan(
        SourceId::Steam,
        &[
            steam_scan(787480, "Phoenix Wright: Ace Attorney Trilogy"),
            steam_scan(999, "Unknown Game"),
        ],
    );
    h.apply("steam:787480", json!({ "status": "done" }));
    h.apply("steam:999", json!({ "status": "done" }));
    let asked: Asked = Arc::default();
    let titles = Arc::clone(&asked);
    let svc = h.create(
        &[],
        with_outcome(hltb_outcome(move |title, _, _| {
            titles.lock().push(title.to_string());
            let times = title
                .starts_with("Phoenix")
                .then(|| json!({ "main": 60.4, "solo": 67.2, "combined": true }));
            (times, false)
        })),
    );
    svc.backfill_hltb().await.expect("done");
    assert_eq!(
        sorted(asked.lock().clone()),
        ["Phoenix Wright: Ace Attorney Trilogy", "Unknown Game"]
    );
    assert_match(
        &h.game("steam:787480").metadata.hltb,
        json!({ "solo": 67.2, "combined": true }),
    );
    assert_match(
        &h.game("steam:999").metadata.hltb,
        json!({ "missedAt": ANY }),
    );

    // The next run skips the recorded miss; a month later it is asked again.
    let next = h.create(&[], with_outcome(recording(&asked, None, false)));
    next.backfill_hltb().await.expect("done");
    assert_eq!(asked.lock().len(), 2);
    h.overwrite(
        "steam:999",
        json!({ "metadata": { "hltb": { "missedAt": iso_ago(31 * DAY) } } }),
    );
    let later = h.create(&[], with_outcome(recording(&asked, None, false)));
    later.backfill_hltb().await.expect("done");
    assert_eq!(asked.lock().len(), 3);
}

#[tokio::test]
async fn looks_a_miss_recorded_by_older_matching_up_again_at_once_a_new_miss_waits_a_month() {
    let h = Harness::new().await;
    const ID: &str = "steam:2552430";
    const TITLE: &str = "KINGDOM HEARTS -HD 1.5+2.5 ReMIX-";
    h.scan(SourceId::Steam, &[steam_scan(2552430, TITLE)]);
    h.apply(ID, json!({ "status": "done" }));
    h.overwrite(
        ID,
        json!({ "metadata": { "hltb": { "missedAt": iso_ago(0) } } }),
    );
    let asked: Arc<Mutex<Vec<(String, Option<i64>)>>> = Arc::default();
    let lookup = || {
        let asked = Arc::clone(&asked);
        with_outcome(hltb_outcome(move |title, year, _| {
            asked.lock().push((title.to_string(), year));
            (None, false)
        }))
    };
    let svc = h.create(&[], lookup());
    svc.backfill_hltb().await.expect("done");
    assert_eq!(*asked.lock(), [(TITLE.to_string(), None)]);
    assert_match(
        &h.game(ID).metadata.hltb,
        json!({ "rules": HLTB_MATCH_RULES }),
    );
    let next = h.create(&[], lookup());
    next.backfill_hltb().await.expect("done");
    assert_eq!(asked.lock().len(), 1);
}

#[tokio::test]
async fn looks_a_game_plus_add_on_game_up_again_when_its_times_came_from_older_matching_maybe_the_add_on_times(
) {
    let h = Harness::new().await;
    const KH3: &str = "steam:2552450";
    h.scan(
        SourceId::Steam,
        &[
            steam_scan(2552450, "KINGDOM HEARTS III + Re Mind (DLC)"),
            steam_scan(620, "Portal 2"),
        ],
    );
    for id in [KH3, PORTAL] {
        h.apply(id, json!({ "status": "done" }));
        h.overwrite(
            id,
            json!({
                "metadata": { "hltb": { "main": 4.2, "combined": false, "updatedAt": iso_ago(0) } }
            }),
        );
    }
    let asked: Asked = Arc::default();
    let times = json!({ "main": 28.9, "extra": 40.2, "completionist": 64.6, "combined": false });
    let svc = h.create(&[], with_outcome(recording(&asked, Some(times), false)));
    svc.backfill_hltb().await.expect("done");
    assert_eq!(*asked.lock(), ["KINGDOM HEARTS III + Re Mind (DLC)"]);
    assert_match(
        &h.game(KH3).metadata.hltb,
        json!({ "main": 28.9, "rules": HLTB_MATCH_RULES }),
    );
    assert_eq!(main_time(&h, PORTAL), Some(4.2));
}

#[tokio::test]
async fn shows_its_progress_on_the_bottom_bar_and_clears_it_when_done() {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[steam_scan(1, "Alpha"), steam_scan(2, "Beta")],
    );
    h.apply("steam:1", json!({ "status": "done" }));
    h.apply("steam:2", json!({ "status": "done" }));
    let reports = hltb_reports(&h);
    let svc = h.create(
        &[],
        with_outcome(hltb_outcome(|_, _, _| {
            (Some(json!({ "main": 5, "combined": false })), false)
        })),
    );
    svc.backfill_hltb().await.expect("done");
    let reports = reports.lock().clone();
    assert_same(&reports[0], json!({ "done": 0, "total": 2 }));
    assert!(reports
        .iter()
        .any(|r| r.total == 2 && r.current.as_deref().is_some_and(|c| !c.is_empty())));
    assert_same(
        reports.last().expect("reports"),
        json!({ "done": 0, "total": 0 }),
    );
}

#[tokio::test]
async fn clears_its_bar_when_howlongtobeat_stops_answering() {
    let h = Harness::new().await;
    let scans: Vec<_> = (0..6)
        .map(|i| steam_scan(i + 1, &format!("Game {i}")))
        .collect();
    for id in h.scan(SourceId::Steam, &scans) {
        h.apply(&id, json!({ "status": "done" }));
    }
    let reports = hltb_reports(&h);
    let svc = h.create(&[], with_outcome(hltb_outcome(|_, _, _| (None, true))));
    svc.backfill_hltb().await.expect("done");
    assert_same(
        reports.lock().last().expect("reports"),
        json!({ "done": 0, "total": 0 }),
    );
}

#[tokio::test]
async fn does_nothing_while_howlongtobeat_is_turned_off() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.overwrite(PORTAL, json!({ "metadata": { "hltb": old(8.6) } }));
    h.patch_settings(|s| s.scrapers.hltb.enabled = false);
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let svc = h.create(
        &[],
        Extras {
            hltb: Some(hltb(move |_, _, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                None
            })),
            ..Default::default()
        },
    );
    svc.backfill_hltb().await.expect("done");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

// describe('HowLongToBeat: the H.L.T.B. sort looks up games without times')

#[tokio::test]
async fn looks_up_the_games_without_times_writes_them_and_announces_them_never_games_with_times_or_recent_misses(
) {
    let h = Harness::new().await;
    let games = h.scan(
        SourceId::Steam,
        &[
            steam_scan(620, "Portal 2"),
            steam_scan(400, "Portal"),
            steam_scan(70, "Half-Life"),
            steam_scan(220, "Half-Life 2"),
        ],
    );
    for id in &games {
        h.apply(id, json!({ "status": "done" }));
    }
    let now = iso_ago(0);
    h.overwrite(
        "steam:400",
        json!({ "metadata": { "hltb": { "main": 3, "combined": false, "updatedAt": now } } }),
    );
    h.overwrite(
        "steam:70",
        json!({ "metadata": { "hltb": { "missedAt": now } } }),
    );
    h.overwrite(
        "steam:220",
        json!({ "metadata": { "hltb": { "missedAt": iso_ago(31 * DAY) } } }),
    );
    let asked: Asked = Arc::default();
    let changed: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let seen = Arc::clone(&changed);
    let _ = h.events.on(PlayOutEventName::LibraryChanged, move |event| {
        if let PlayOutEvent::LibraryChanged(p) = event {
            if let Some(ids) = &p.game_ids {
                seen.lock().push(ids.clone());
            }
        }
    });
    let progress = hltb_reports(&h);
    let titles = Arc::clone(&asked);
    let svc = h.create(
        &[],
        with_outcome(hltb_outcome(move |title, _, _| {
            titles.lock().push(title.to_string());
            ((title == "Portal 2").then(|| json!({ "main": 8.5 })), false)
        })),
    );
    svc.refresh_hltb_times().await.expect("done");
    assert_eq!(sorted(asked.lock().clone()), ["Half-Life 2", "Portal 2"]);
    assert_match(
        &h.game(PORTAL).metadata.hltb,
        json!({ "main": 8.5, "rules": HLTB_MATCH_RULES }),
    );
    // A miss is recorded again (not asked for another month).
    assert_match(
        &h.game("steam:220").metadata.hltb,
        json!({ "missedAt": ANY }),
    );
    assert_eq!(main_time(&h, "steam:400"), Some(3.0));
    assert!(changed.lock().contains(&ids(&[PORTAL])));
    assert_match(
        &progress.lock()[0],
        json!({ "done": 0, "total": 2, "source": "sort" }),
    );
    assert_same(
        progress.lock().last().expect("reports"),
        json!({ "done": 0, "total": 0, "source": "sort" }),
    );
    // Asked again: nothing is due now.
    svc.refresh_hltb_times().await.expect("done");
    assert_eq!(asked.lock().len(), 2);
}

#[tokio::test]
async fn does_nothing_with_howlongtobeat_turned_off() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[steam_scan(620, "Portal 2")]);
    h.patch_settings(|s| s.scrapers.hltb.enabled = false);
    let asked: Asked = Arc::default();
    let svc = h.create(
        &[],
        with_outcome(recording(&asked, Some(json!({ "main": 1 })), false)),
    );
    svc.refresh_hltb_times().await.expect("done");
    assert!(asked.lock().is_empty());
    assert_eq!(h.game(PORTAL).metadata.hltb, None);
}

#[tokio::test]
async fn waits_for_the_start_up_pass_and_does_not_look_a_game_up_twice() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[steam_scan(620, "Portal 2")]);
    h.apply(PORTAL, json!({ "status": "done" }));
    let asked: Asked = Arc::default();
    let titles = Arc::clone(&asked);
    let lookup: HltbTimesLookup = Arc::new(move |title, _, _| {
        titles.lock().push(title);
        async {
            sleep_ms(5).await;
            Ok(HltbTimesOutcome {
                times: Some(hltb_times(json!({ "main": 8.5 }))),
                failed: false,
            })
        }
        .boxed()
    });
    let svc = h.create(&[], with_outcome(lookup));
    let backfill = svc.backfill_hltb();
    let (backfilled, sorted) = tokio::join!(backfill, svc.refresh_hltb_times());
    backfilled.expect("done");
    sorted.expect("done");
    assert_eq!(*asked.lock(), ["Portal 2"]);
    assert_eq!(main_time(&h, PORTAL), Some(8.5));
}
