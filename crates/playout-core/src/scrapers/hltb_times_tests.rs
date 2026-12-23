// Port of src/main/scrapers/hltb-times.test.ts.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::hltb_time::hltb_time_hours;
use playout_shared::types::{Game, GameMetadata, HltbProgress, HltbProgressSource};
use serde_json::{json, Value};
use tokio::sync::{oneshot, watch};

use super::hltb::HltbTimes;
use super::hltb_times::{
    create_hltb_times, hltb_times_due, HltbTimesApplyOptions, HltbTimesDeps, HltbTimesLibrary,
    HltbTimesLookup, HltbTimesMetadataUpdate, HltbTimesOutcome, HltbTimesQuery, HltbTimesService,
};
use crate::logger::Logger;

const DAY: i64 = 24 * 60 * 60 * 1000;
const RETRY: i64 = 30 * DAY;

/// `Date.parse('2026-11-26T12:00:00.000Z')`.
fn now_ms() -> i64 {
    DateTime::parse_from_rfc3339("2026-11-26T12:00:00.000Z")
        .expect("a valid date")
        .timestamp_millis()
}

fn iso(at: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(at)
        .expect("a valid time")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn game(id: &str, patch: Value) -> Game {
    let mut value = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": id,
        "sortTitle": id,
        "installed": false,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{id}") },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Value::Object(patch)) = (value.as_object_mut(), patch) {
        for (key, entry) in patch {
            base.insert(key, entry);
        }
    }
    serde_json::from_value(value).expect("a valid game")
}

fn times(value: Value) -> HltbTimes {
    serde_json::from_value(value).expect("valid times")
}

#[derive(Debug, Clone, PartialEq)]
struct Write {
    id: String,
    metadata: GameMetadata,
    quiet: Option<bool>,
}

struct FakeLibrary {
    by_id: Mutex<IndexMap<String, Game>>,
    writes: Mutex<Vec<Write>>,
}

impl FakeLibrary {
    fn new(games: Vec<Game>) -> Self {
        FakeLibrary {
            by_id: Mutex::new(games.into_iter().map(|g| (g.id.clone(), g)).collect()),
            writes: Mutex::new(Vec::new()),
        }
    }

    fn hltb(&self, id: &str) -> Option<Value> {
        self.get_game(id)
            .and_then(|g| g.metadata.hltb)
            .map(|hltb| serde_json::to_value(hltb).expect("serializable"))
    }
}

impl HltbTimesLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.by_id.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.by_id.lock().get(id).cloned()
    }

    fn apply_metadata(
        &self,
        id: &str,
        update: HltbTimesMetadataUpdate,
        options: HltbTimesApplyOptions,
    ) {
        let mut by_id = self.by_id.lock();
        let Some(g) = by_id.get_mut(id) else {
            return;
        };
        // { ...g.metadata, ...update.metadata }
        let mut merged = serde_json::to_value(&g.metadata).expect("serializable");
        let patch = serde_json::to_value(update.metadata.clone().unwrap_or_default())
            .expect("serializable");
        if let (Some(base), Value::Object(patch)) = (merged.as_object_mut(), patch) {
            for (key, entry) in patch {
                base.insert(key, entry);
            }
        }
        g.metadata = serde_json::from_value(merged).expect("valid metadata");
        self.writes.lock().push(Write {
            id: id.to_string(),
            metadata: update.metadata.unwrap_or_default(),
            quiet: options.quiet,
        });
    }
}

type Asked = Arc<Mutex<Vec<String>>>;

struct Setup {
    service: HltbTimesService,
    library: Arc<FakeLibrary>,
    asked: Asked,
    changed: Arc<Mutex<Vec<Vec<String>>>>,
    progress: Arc<Mutex<Vec<HltbProgress>>>,
}

#[derive(Default)]
struct Overrides {
    lookup: Option<HltbTimesLookup>,
    enabled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    paused: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    busy: Option<Arc<dyn Fn() -> Option<BoxFuture<'static, ()>> + Send + Sync>>,
    max_failures: Option<i64>,
}

fn outcome(times_value: Option<Value>, failed: bool) -> anyhow::Result<HltbTimesOutcome> {
    Ok(HltbTimesOutcome {
        times: times_value.map(times),
        failed,
    })
}

fn setup_with(games: Vec<Game>, asked: Asked, overrides: Overrides) -> Setup {
    let library = Arc::new(FakeLibrary::new(games));
    let changed: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let progress: Arc<Mutex<Vec<HltbProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let default_lookup: HltbTimesLookup = {
        let asked = asked.clone();
        Arc::new(move |title, _year, _consoles| {
            asked.lock().push(title);
            async { outcome(Some(json!({ "main": 10 })), false) }.boxed()
        })
    };
    let service = create_hltb_times(HltbTimesDeps {
        library: library.clone(),
        enabled: overrides.enabled.unwrap_or_else(|| Arc::new(|| true)),
        paused: overrides.paused.unwrap_or_else(|| Arc::new(|| false)),
        lookup: overrides.lookup.unwrap_or(default_lookup),
        query_of: Arc::new(|g: &Game| HltbTimesQuery {
            title: g.title.clone(),
            year: None,
            consoles: None,
        }),
        match_rules: 5,
        miss_retry_ms: RETRY,
        busy: overrides.busy,
        on_changed: {
            let changed = changed.clone();
            Arc::new(move |ids| changed.lock().push(ids))
        },
        on_progress: {
            let progress = progress.clone();
            Arc::new(move |p| progress.lock().push(p))
        },
        log: Logger::silent(),
        now: Some(Arc::new(now_ms)),
        batch_interval_ms: Some(60_000),
        progress_interval_ms: Some(0),
        max_failures: overrides.max_failures,
    });
    Setup {
        service,
        library,
        asked,
        changed,
        progress,
    }
}

fn setup(games: Vec<Game>, overrides: Overrides) -> Setup {
    setup_with(games, Arc::new(Mutex::new(Vec::new())), overrides)
}

fn sort_progress(done: i64, total: i64, current: Option<&str>) -> HltbProgress {
    HltbProgress {
        done,
        total,
        current: current.map(str::to_string),
        source: Some(HltbProgressSource::Sort),
    }
}

/// `vi.waitFor`: until `check` holds (or two seconds went by).
async fn wait_for(check: impl Fn() -> bool) {
    for _ in 0..2000 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the awaited condition never held");
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

// --- hltbTimesDue ---

#[test]
fn selects_games_without_times_never_looked_up_or_whose_miss_is_over_a_month_old() {
    let now = now_ms();
    assert!(hltb_times_due(&game("new", json!({})), now, RETRY));
    assert!(hltb_times_due(
        &game("none", json!({ "metadataStatus": "none" })),
        now,
        RETRY
    ));
    assert!(hltb_times_due(
        &game(
            "old",
            json!({ "metadata": { "hltb": { "missedAt": iso(now - 31 * DAY) } } })
        ),
        now,
        RETRY
    ));
    assert!(hltb_times_due(
        &game(
            "bad",
            json!({ "metadata": { "hltb": { "missedAt": "nope" } } })
        ),
        now,
        RETRY
    ));
}

#[test]
fn skips_games_with_times_recent_misses_hosts_games_and_imports_still_pending() {
    let now = now_ms();
    assert!(!hltb_times_due(
        &game("t", json!({ "metadata": { "hltb": { "main": 3 } } })),
        now,
        RETRY
    ));
    assert!(!hltb_times_due(
        &game("s", json!({ "metadata": { "hltb": { "solo": 3 } } })),
        now,
        RETRY
    ));
    assert!(!hltb_times_due(
        &game(
            "m",
            json!({ "metadata": { "hltb": { "missedAt": iso(now - 2 * DAY) } } })
        ),
        now,
        RETRY
    ));
    assert!(!hltb_times_due(&game("remote:h:1", json!({})), now, RETRY));
    let mut hosted = game("r", json!({}));
    hosted.remote = Some(Default::default());
    assert!(!hltb_times_due(&hosted, now, RETRY));
    assert!(!hltb_times_due(
        &game("p", json!({ "metadataStatus": "pending" })),
        now,
        RETRY
    ));
}

// --- createHltbTimes ---

#[tokio::test]
async fn looks_up_only_the_due_games_most_recently_played_first_and_records_times_and_misses() {
    let now = now_ms();
    let asked: Asked = Arc::new(Mutex::new(Vec::new()));
    let lookup: HltbTimesLookup = {
        let asked = asked.clone();
        Arc::new(move |title, _year, _consoles| {
            asked.lock().push(title.clone());
            async move {
                outcome(
                    if title == "Old" {
                        None
                    } else {
                        Some(json!({ "main": 10 }))
                    },
                    false,
                )
            }
            .boxed()
        })
    };
    let s = setup_with(
        vec![
            game("a", json!({ "title": "A" })),
            game("b", json!({ "title": "B", "lastPlayed": iso(now - DAY) })),
            game(
                "timed",
                json!({ "title": "Timed", "metadata": { "hltb": { "main": 4 } } }),
            ),
            game(
                "recent-miss",
                json!({ "title": "Recent", "metadata": { "hltb": { "missedAt": iso(now - DAY) } } }),
            ),
            game(
                "old-miss",
                json!({ "title": "Old", "metadata": { "hltb": { "missedAt": iso(now - 40 * DAY) } } }),
            ),
            game("remote:h:1", json!({ "title": "Remote" })),
        ],
        asked,
        Overrides {
            lookup: Some(lookup),
            ..Overrides::default()
        },
    );
    s.service.refresh().await;
    assert_eq!(*s.asked.lock(), strings(&["B", "A", "Old"]));
    assert_eq!(
        s.library.hltb("a"),
        Some(json!({ "main": 10, "rules": 5, "updatedAt": iso(now) }))
    );
    assert_eq!(
        s.library.hltb("old-miss"),
        Some(json!({ "missedAt": iso(now), "rules": 5 }))
    );
    assert!(s
        .library
        .writes
        .lock()
        .iter()
        .all(|w| w.quiet == Some(true)));
    let progress = s.progress.lock().clone();
    assert_eq!(progress[0], sort_progress(0, 3, None));
    assert!(progress.contains(&sort_progress(2, 3, Some("Old"))));
    assert_eq!(progress.last(), Some(&sort_progress(0, 0, None)));
}

#[tokio::test]
async fn announces_the_games_given_times_in_batches_not_one_event_per_game() {
    let s = setup(
        vec![
            game("a", json!({})),
            game("b", json!({})),
            game("c", json!({})),
        ],
        Overrides::default(),
    );
    s.service.refresh().await;
    // One batch at the end of the run (the 60 s window never elapsed).
    assert_eq!(*s.changed.lock(), vec![strings(&["a", "b", "c"])]);
}

#[tokio::test]
async fn runs_one_pass_at_a_time_a_call_during_a_run_gets_that_run() {
    let (release, gate) = watch::channel(false);
    let asked: Asked = Arc::new(Mutex::new(Vec::new()));
    let lookup: HltbTimesLookup = {
        let asked = asked.clone();
        Arc::new(move |title, _year, _consoles| {
            asked.lock().push(title);
            let mut gate = gate.clone();
            async move {
                let _ = gate.wait_for(|open| *open).await;
                outcome(Some(json!({ "main": 1 })), false)
            }
            .boxed()
        })
    };
    let s = setup_with(
        vec![game("a", json!({})), game("b", json!({}))],
        asked.clone(),
        Overrides {
            lookup: Some(lookup),
            ..Overrides::default()
        },
    );
    let first = s.service.refresh();
    let second = s.service.refresh();
    assert!(second.ptr_eq(&first));
    assert!(s.service.running().is_some_and(|run| run.ptr_eq(&first)));
    release.send(true).expect("the gate is still awaited");
    first.await;
    assert_eq!(*asked.lock(), strings(&["a", "b"]));
    assert!(s.service.running().is_none());
}

#[tokio::test]
async fn stops_when_hltb_pauses_its_lookups_and_does_not_start_while_paused() {
    let paused = Arc::new(Mutex::new(false));
    let asked: Asked = Arc::new(Mutex::new(Vec::new()));
    let lookup: HltbTimesLookup = {
        let asked = asked.clone();
        let paused = paused.clone();
        Arc::new(move |title, _year, _consoles| {
            asked.lock().push(title);
            *paused.lock() = true;
            async { outcome(None, true) }.boxed()
        })
    };
    let s = setup_with(
        vec![
            game("a", json!({})),
            game("b", json!({})),
            game("c", json!({})),
        ],
        asked.clone(),
        Overrides {
            paused: Some({
                let paused = paused.clone();
                Arc::new(move || *paused.lock())
            }),
            lookup: Some(lookup),
            ..Overrides::default()
        },
    );
    s.service.refresh().await;
    assert_eq!(*asked.lock(), strings(&["a"]));
    assert_eq!(s.progress.lock().last(), Some(&sort_progress(0, 0, None)));
    s.service.refresh().await;
    assert_eq!(*asked.lock(), strings(&["a"]));
}

#[tokio::test]
async fn stops_after_repeated_failures_without_recording_them_as_misses() {
    let asked: Asked = Arc::new(Mutex::new(Vec::new()));
    let lookup: HltbTimesLookup = {
        let asked = asked.clone();
        Arc::new(move |title, _year, _consoles| {
            asked.lock().push(title);
            async { outcome(None, true) }.boxed()
        })
    };
    let s = setup_with(
        vec![
            game("a", json!({})),
            game("b", json!({})),
            game("c", json!({})),
        ],
        asked.clone(),
        Overrides {
            max_failures: Some(2),
            lookup: Some(lookup),
            ..Overrides::default()
        },
    );
    s.service.refresh().await;
    assert_eq!(*asked.lock(), strings(&["a", "b"]));
    assert_eq!(*s.library.writes.lock(), Vec::<Write>::new());
}

/// Not in the original suite: its `finally`.
#[tokio::test]
async fn reports_the_end_of_a_run_that_broke_off() {
    let lookup: HltbTimesLookup = Arc::new(
        |_title, _year, _consoles| -> BoxFuture<'static, anyhow::Result<HltbTimesOutcome>> {
            panic!("broken lookup")
        },
    );
    let s = setup(
        vec![game("a", json!({}))],
        Overrides {
            lookup: Some(lookup),
            ..Overrides::default()
        },
    );
    s.service.refresh().await;
    assert_eq!(s.progress.lock().last(), Some(&sort_progress(0, 0, None)));
    assert!(s.service.running().is_none());
}

#[tokio::test]
async fn does_nothing_with_howlongtobeat_turned_off() {
    let s = setup(
        vec![game("a", json!({}))],
        Overrides {
            enabled: Some(Arc::new(|| false)),
            ..Overrides::default()
        },
    );
    s.service.refresh().await;
    assert_eq!(*s.asked.lock(), Vec::<String>::new());
    assert_eq!(*s.progress.lock(), Vec::<HltbProgress>::new());
}

/// A pass that is through once `finish` is sent (`busy: () => other`).
fn other_pass() -> (
    watch::Sender<bool>,
    Arc<dyn Fn() -> Option<BoxFuture<'static, ()>> + Send + Sync>,
) {
    let (finish, other) = watch::channel(false);
    let busy: Arc<dyn Fn() -> Option<BoxFuture<'static, ()>> + Send + Sync> = Arc::new(move || {
        let mut other = other.clone();
        Some(
            async move {
                let _ = other.wait_for(|done| *done).await;
            }
            .boxed(),
        )
    });
    (finish, busy)
}

#[tokio::test]
async fn waits_for_another_hltb_pass_first_then_skips_what_it_gave_times() {
    let (finish, busy) = other_pass();
    let s = setup(
        vec![game("a", json!({})), game("b", json!({}))],
        Overrides {
            busy: Some(busy),
            ..Overrides::default()
        },
    );
    let run = s.service.refresh();
    tokio::task::yield_now().await;
    assert_eq!(*s.asked.lock(), Vec::<String>::new());
    s.library.apply_metadata(
        "a",
        HltbTimesMetadataUpdate {
            metadata: Some(
                serde_json::from_value(json!({ "hltb": { "main": 2 } })).expect("valid metadata"),
            ),
        },
        HltbTimesApplyOptions::default(),
    );
    finish.send(true).expect("the pass is still awaited");
    run.await;
    assert_eq!(*s.asked.lock(), strings(&["b"]));
}

// --- what counts as a time (shared with the H.L.T.B. sort) ---

#[test]
fn looks_up_a_game_matched_with_only_extra_or_completionist_times_once_its_answer_is_a_month_old() {
    let now = now_ms();
    let extra_only = |updated_at: Option<String>| -> Game {
        let mut hltb = json!({ "extra": 12, "completionist": 30, "rules": 5 });
        if let Some(at) = updated_at {
            hltb["updatedAt"] = json!(at);
        }
        game("x", json!({ "metadata": { "hltb": hltb } }))
    };
    // The sort shows it under "No time yet" (the UI's hltb hours: Main Story, else Solo)...
    assert_eq!(
        hltb_time_hours(extra_only(Some(iso(now))).metadata.hltb.as_ref()),
        None
    );
    // ...so the core looks it up again, respecting HLTB's answer like a miss.
    assert!(!hltb_times_due(
        &extra_only(Some(iso(now - 2 * DAY))),
        now,
        RETRY
    ));
    assert!(hltb_times_due(
        &extra_only(Some(iso(now - 31 * DAY))),
        now,
        RETRY
    ));
    assert!(hltb_times_due(&extra_only(None), now, RETRY));
    // A zero Main Story with a Solo time has no time either (main ?? solo is 0).
    let zero = game(
        "z",
        json!({ "metadata": { "hltb": { "main": 0, "solo": 5, "updatedAt": iso(now - 40 * DAY) } } }),
    );
    assert_eq!(hltb_time_hours(zero.metadata.hltb.as_ref()), None);
    assert!(hltb_times_due(&zero, now, RETRY));
}

#[tokio::test]
async fn records_an_extra_only_answer_and_does_not_ask_about_it_again_within_the_month() {
    let now = now_ms();
    let asked: Asked = Arc::new(Mutex::new(Vec::new()));
    let lookup: HltbTimesLookup = {
        let asked = asked.clone();
        Arc::new(move |title, _year, _consoles| {
            asked.lock().push(title);
            async { outcome(Some(json!({ "extra": 7 })), false) }.boxed()
        })
    };
    let s = setup_with(
        vec![game("a", json!({ "title": "A" }))],
        asked.clone(),
        Overrides {
            lookup: Some(lookup),
            ..Overrides::default()
        },
    );
    s.service.refresh().await;
    assert_eq!(
        s.library.hltb("a"),
        Some(json!({ "extra": 7, "rules": 5, "updatedAt": iso(now) }))
    );
    s.service.refresh().await;
    assert_eq!(*asked.lock(), strings(&["A"]));
}

// --- stop ---

/// A lookup that records the title and waits for its own gate (pushed to `gates`).
fn gated_lookup(asked: &Asked, gates: &Arc<Mutex<Vec<oneshot::Sender<()>>>>) -> HltbTimesLookup {
    let asked = asked.clone();
    let gates = gates.clone();
    Arc::new(move |title, _year, _consoles| {
        asked.lock().push(title);
        let (release, gate) = oneshot::channel::<()>();
        gates.lock().push(release);
        async move {
            let _ = gate.await;
            outcome(Some(json!({ "main": 3 })), false)
        }
        .boxed()
    })
}

fn release_first(gates: &Arc<Mutex<Vec<oneshot::Sender<()>>>>) {
    let first = {
        let mut gates = gates.lock();
        if gates.is_empty() {
            None
        } else {
            Some(gates.remove(0))
        }
    };
    if let Some(release) = first {
        let _ = release.send(());
    }
}

#[tokio::test]
async fn stops_the_run_after_the_lookup_in_progress_writes_its_answer_flushes_and_reports_total_0()
{
    let asked: Asked = Arc::new(Mutex::new(Vec::new()));
    let gates = Arc::new(Mutex::new(Vec::new()));
    let s = setup_with(
        vec![
            game("a", json!({})),
            game("b", json!({})),
            game("c", json!({})),
        ],
        asked.clone(),
        Overrides {
            lookup: Some(gated_lookup(&asked, &gates)),
            ..Overrides::default()
        },
    );
    let run = s.service.refresh();
    wait_for(|| *asked.lock() == strings(&["a"])).await;
    s.service.stop();
    release_first(&gates);
    run.await;
    assert_eq!(*asked.lock(), strings(&["a"]));
    assert_eq!(
        s.library
            .get_game("a")
            .and_then(|g| g.metadata.hltb)
            .and_then(|h| h.main),
        Some(3.0)
    );
    assert!(s
        .library
        .get_game("b")
        .is_some_and(|g| g.metadata.hltb.is_none()));
    assert_eq!(*s.changed.lock(), vec![strings(&["a"])]);
    assert_eq!(s.progress.lock().last(), Some(&sort_progress(0, 0, None)));
    assert!(s.service.running().is_none());
}

#[tokio::test]
async fn a_refresh_after_a_stop_starts_a_new_run_once_the_stopped_one_is_through() {
    let asked: Asked = Arc::new(Mutex::new(Vec::new()));
    let gates = Arc::new(Mutex::new(Vec::new()));
    let s = setup_with(
        vec![game("a", json!({})), game("b", json!({}))],
        asked.clone(),
        Overrides {
            lookup: Some(gated_lookup(&asked, &gates)),
            ..Overrides::default()
        },
    );
    let first = s.service.refresh();
    wait_for(|| *asked.lock() == strings(&["a"])).await;
    s.service.stop();
    let second = s.service.refresh();
    assert!(!second.ptr_eq(&first));
    assert!(s.service.running().is_some_and(|run| run.ptr_eq(&second)));
    release_first(&gates);
    first.await;
    wait_for(|| *asked.lock() == strings(&["a", "b"])).await;
    release_first(&gates);
    second.await;
    assert!(s.service.running().is_none());
}

#[tokio::test]
async fn a_stop_before_the_run_starts_its_lookups_means_none_are_made() {
    let (finish, busy) = other_pass();
    let s = setup(
        vec![game("a", json!({}))],
        Overrides {
            busy: Some(busy),
            ..Overrides::default()
        },
    );
    let run = s.service.refresh();
    s.service.stop();
    finish.send(true).expect("the pass is still awaited");
    run.await;
    assert_eq!(*s.asked.lock(), Vec::<String>::new());
}
