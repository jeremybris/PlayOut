// Port of src/main/installs/tracker.test.ts. The fake timers are tokio's paused clock: `advance` sleeps on it, which
// runs every timer due in between in order, and the tracker's clock (`now`) reads the same clock.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{
    Game, InstallProgress, InstallState, PlayOutEvent, PlayOutEventName, SourceId, StoreSourceId,
};
use serde_json::json;

use super::tracker::{
    blind_message, cancelled_message, create_install_tracker, held_timeout_message,
    stalled_message, timeout_message, unconfirmed_message, InstallProbe, InstallTracker,
    PartialTrackerTiming, ProbeResult, TrackerDeps, TrackerLibrary, TrackerNow, TrackerScan,
    TrackerScanOptions, TrackerTiming, WatchOptions,
};
use crate::events::EventBus;
use crate::logger::Logger;

fn make_game(id: &str, installed: bool) -> Game {
    serde_json::from_value(json!({
        "id": id,
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": installed,
        "owned": true,
        "launch": { "kind": "uri", "uri": "steam://install/620" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a valid game")
}

const TIMING: TrackerTiming = TrackerTiming {
    probe_ms: 1_000,
    state_only_probe_ms: 5_000,
    scan_ms: 10_000,
    timeout_ms: 60_000,
    unconfirmed_ms: 20_000,
    held_timeout_ms: 3_600_000,
    emit_min_ms: 1_000,
};

/// 2026-01-01T00:00:00.000Z.
const BASE_MS: i64 = 1_767_225_600_000;

/// The fake clock: the paused tokio clock, as epoch milliseconds.
fn clock() -> TrackerNow {
    let start = tokio::time::Instant::now();
    Arc::new(move || BASE_MS + start.elapsed().as_millis() as i64)
}

/// `vi.advanceTimersByTimeAsync(ms)`.
async fn advance(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    // A timer due at this very instant runs its tick before the test goes on.
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

struct FakeLibrary {
    installed: Arc<AtomicBool>,
}

impl TrackerLibrary for FakeLibrary {
    fn get_game(&self, _id: &str) -> Option<Game> {
        Some(make_game(
            "steam:620",
            self.installed.load(Ordering::SeqCst),
        ))
    }
}

#[derive(Default)]
struct FakeScan {
    scans: AtomicUsize,
    options: Mutex<Vec<TrackerScanOptions>>,
}

#[async_trait]
impl TrackerScan for FakeScan {
    async fn run(&self, _ids: &[SourceId], options: TrackerScanOptions) -> anyhow::Result<()> {
        self.scans.fetch_add(1, Ordering::SeqCst);
        self.options.lock().push(options);
        Ok(())
    }
}

struct Harness {
    tracker: InstallTracker,
    events: Arc<Mutex<Vec<InstallProgress>>>,
    probe_result: Arc<Mutex<Option<ProbeResult>>>,
    installed: Arc<AtomicBool>,
    scan: Arc<FakeScan>,
}

impl Harness {
    fn scans(&self) -> usize {
        self.scan.scans.load(Ordering::SeqCst)
    }

    fn events(&self) -> Vec<InstallProgress> {
        self.events.lock().clone()
    }

    fn last(&self) -> InstallProgress {
        self.events.lock().last().cloned().expect("an event")
    }

    fn set_probe(&self, result: ProbeResult) {
        *self.probe_result.lock() = Some(result);
    }

    fn set_installed(&self, installed: bool) {
        self.installed.store(installed, Ordering::SeqCst);
    }

    /// A probe that answers with whatever the test set last.
    fn probe(&self) -> InstallProbe {
        let current = self.probe_result.clone();
        Arc::new(move || {
            let result = current.lock().clone();
            async move { result }.boxed()
        })
    }
}

fn harness() -> Harness {
    let events: Arc<Mutex<Vec<InstallProgress>>> = Arc::default();
    let bus = EventBus::default();
    {
        let events = events.clone();
        // The bus outlives the subscription: nothing unsubscribes.
        drop(bus.on(PlayOutEventName::InstallProgress, move |event| {
            if let PlayOutEvent::InstallProgress(p) = event {
                events.lock().push(p.clone());
            }
        }));
    }
    let installed = Arc::new(AtomicBool::new(false));
    let scan = Arc::new(FakeScan::default());
    let tracker = create_install_tracker(TrackerDeps {
        library: Arc::new(FakeLibrary {
            installed: installed.clone(),
        }),
        scan: scan.clone(),
        events: bus,
        log: Logger::silent(),
        timing: Some(TIMING.into()),
        now: Some(clock()),
    });
    Harness {
        tracker,
        events,
        probe_result: Arc::default(),
        installed,
        scan,
    }
}

fn options(game_id: &str, confirm_message: &str, probe: Option<InstallProbe>) -> WatchOptions {
    WatchOptions {
        game: make_game(game_id, false),
        source: StoreSourceId::Steam,
        store_name: "Steam".to_string(),
        confirm_message: confirm_message.to_string(),
        probe,
        measured: true,
        scan_ms: None,
        hold_when_stalled: None,
        expect_store_start: None,
        on_end: None,
    }
}

fn start_measured(h: &Harness, measured: bool) -> InstallProgress {
    let mut o = options("steam:620", "Confirm the install in Steam", Some(h.probe()));
    o.measured = measured;
    h.tracker.start(o).progress
}

fn start(h: &Harness) -> InstallProgress {
    start_measured(h, true)
}

fn probe_of(state: InstallState, percent: f64, fingerprint: &str) -> ProbeResult {
    ProbeResult {
        state: Some(state),
        percent: Some(percent),
        fingerprint: fingerprint.to_string(),
        ..Default::default()
    }
}

fn fingerprint_only(fingerprint: &str) -> ProbeResult {
    ProbeResult {
        fingerprint: fingerprint.to_string(),
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn goes_starting_downloading_done_on_the_confirming_scan() {
    let h = harness();
    let initial = start(&h);
    assert_eq!(initial.state, InstallState::Starting);
    assert_eq!(
        initial.message.as_deref(),
        Some("Confirm the install in Steam")
    );
    assert_eq!(initial.percent, None);
    assert_eq!(h.events().len(), 1);

    h.set_probe(ProbeResult {
        state: Some(InstallState::Downloading),
        percent: Some(25.0),
        bytes_done: Some(25),
        bytes_total: Some(100),
        fingerprint: "a".to_string(),
        ..Default::default()
    });
    advance(1_000).await;
    let last = h.last();
    assert_eq!(last.state, InstallState::Downloading);
    assert_eq!(last.percent, Some(25.0));
    assert_eq!(last.message.as_deref(), Some("Installing through Steam…"));
    assert_eq!(h.tracker.list().len(), 1);

    h.set_probe(probe_of(InstallState::Downloading, 60.0, "b"));
    advance(1_000).await;
    assert_eq!(h.last().percent, Some(60.0));
    assert_eq!(h.scans(), 0);

    // The 10 s confirming scan reports installed: the watch ends with done and one final event.
    h.set_installed(true);
    advance(8_000).await;
    assert_eq!(h.scans(), 1);
    let last = h.last();
    assert_eq!(last.state, InstallState::Done);
    assert_eq!(last.percent, Some(100.0));
    assert!(h.tracker.list().is_empty());
    assert!(!h.tracker.has("steam:620"));
}

#[tokio::test(start_paused = true)]
async fn does_not_end_on_the_confirming_scan_while_the_probe_says_the_install_is_in_flight() {
    let h = harness();
    start(&h);
    // Steam wrote bit 4 early: the scan marks the game installed while the download is at 1 %.
    h.set_probe(ProbeResult {
        in_flight: Some(true),
        ..probe_of(InstallState::Downloading, 1.0, "a")
    });
    h.set_installed(true);
    advance(10_000).await;
    assert!(h.scans() >= 1);
    assert_eq!(h.last().state, InstallState::Downloading);
    assert!(h.tracker.has("steam:620"));
    // The store finishes: the next scan ends the watch.
    h.set_probe(ProbeResult {
        complete: Some(true),
        ..probe_of(InstallState::Installing, 100.0, "b")
    });
    advance(1_000).await;
    assert_eq!(h.last().state, InstallState::Done);
}

#[tokio::test(start_paused = true)]
async fn runs_its_confirming_scans_as_reason_confirm() {
    let h = harness();
    start(&h);
    advance(10_000).await;
    let options = h.scan.options.lock().clone();
    assert_eq!(
        serde_json::to_value(&options).unwrap(),
        json!([{ "reason": "confirm" }])
    );
}

#[tokio::test(start_paused = true)]
async fn runs_the_confirming_scan_right_away_when_the_store_says_the_install_completed() {
    let h = harness();
    start(&h);
    h.set_probe(ProbeResult {
        complete: Some(true),
        ..probe_of(InstallState::Installing, 100.0, "done")
    });
    h.set_installed(true);
    advance(1_000).await;
    assert_eq!(h.scans(), 1);
    assert_eq!(h.last().state, InstallState::Done);
}

#[tokio::test(start_paused = true)]
async fn fails_after_the_no_change_timeout_and_a_change_resets_the_clock() {
    let h = harness();
    start(&h);
    advance(50_000).await;
    h.set_probe(probe_of(InstallState::Downloading, 10.0, "x"));
    advance(1_000).await;
    assert_eq!(h.tracker.list().len(), 1);
    // Same fingerprint from here on: 60 s later the watch times out.
    advance(59_000).await;
    assert_eq!(h.tracker.list().len(), 1);
    advance(2_000).await;
    let last = h.last();
    assert_eq!(last.state, InstallState::Failed);
    assert_eq!(last.message, Some(timeout_message("Steam")));
    assert!(h.tracker.list().is_empty());
}

#[tokio::test(start_paused = true)]
async fn reports_a_cancelled_install_and_keeps_scanning_without_a_probe() {
    let h = harness();
    start(&h);
    h.set_probe(ProbeResult {
        cancelled: Some(true),
        ..fingerprint_only("gone")
    });
    advance(1_000).await;
    let last = h.last();
    assert_eq!(last.state, InstallState::Failed);
    assert_eq!(last.message, Some(cancelled_message("Steam")));

    let h2 = harness();
    let mut o = options("steam:620", "c", None);
    o.measured = false;
    h2.tracker.start(o);
    advance(10_000).await;
    assert_eq!(h2.scans(), 1);
    assert_eq!(h2.last().state, InstallState::Starting);
}

#[tokio::test(start_paused = true)]
async fn cancel_ends_the_watch_silently_and_a_second_start_keeps_the_existing_watch() {
    let h = harness();
    start(&h);
    h.set_probe(probe_of(InstallState::Downloading, 5.0, "a"));
    advance(1_000).await;
    let again = start(&h);
    assert_eq!(again.percent, Some(5.0));
    let before = h.events().len();
    assert!(h.tracker.cancel("steam:620"));
    assert!(!h.tracker.cancel("steam:620"));
    advance(5_000).await;
    assert_eq!(h.events().len(), before);
    assert!(h.tracker.list().is_empty());
}

#[tokio::test(start_paused = true)]
async fn pauses_on_suspend_without_crediting_the_gap_to_the_timeout() {
    let h = harness();
    start(&h);
    advance(30_000).await;
    h.tracker.pause();
    advance(120_000).await;
    assert_eq!(h.tracker.list().len(), 1);
    h.tracker.resume();
    advance(25_000).await;
    assert_eq!(h.tracker.list().len(), 1);
    advance(6_000).await;
    assert_eq!(h.last().state, InstallState::Failed);
}

#[tokio::test(start_paused = true)]
async fn throttles_events_to_one_per_second_unless_the_state_changes() {
    let h = harness();
    start(&h);
    // TS `{ emit: vi.fn() }`: a bus of its own whose emits are counted.
    let bus = EventBus::default();
    let emits = Arc::new(AtomicUsize::new(0));
    {
        let emits = emits.clone();
        drop(bus.on_any(Arc::new(move |_event: &PlayOutEvent| {
            emits.fetch_add(1, Ordering::SeqCst);
        })));
    }
    let fast = create_install_tracker(TrackerDeps {
        library: Arc::new(FakeLibrary {
            installed: Arc::new(AtomicBool::new(false)),
        }),
        scan: Arc::new(FakeScan::default()),
        events: bus,
        log: Logger::silent(),
        timing: Some(PartialTrackerTiming {
            probe_ms: Some(200),
            emit_min_ms: Some(1_000),
            ..TIMING.into()
        }),
        now: Some(clock()),
    });
    let n = Arc::new(AtomicUsize::new(0));
    let probe: InstallProbe = Arc::new(move || {
        let n = n.fetch_add(1, Ordering::SeqCst) + 1;
        async move {
            Some(probe_of(
                InstallState::Downloading,
                n as f64,
                &n.to_string(),
            ))
        }
        .boxed()
    });
    fast.start(options("steam:620", "c", Some(probe)));
    advance(1_000).await;
    // start + the state change at 200 ms + at most one more within the second
    assert!(emits.load(Ordering::SeqCst) <= 3);
    fast.dispose();
    assert!(fast.list().is_empty());
}

#[tokio::test(start_paused = true)]
async fn calls_on_end_when_a_watch_ends_or_is_cancelled_never_on_dispose() {
    let h = harness();
    let ended: Arc<Mutex<Vec<String>>> = Arc::default();
    let watch = |id: &str| {
        let ended = ended.clone();
        let tag = id.to_string();
        let mut o = options(id, "Confirm the install in Steam", None);
        o.on_end = Some(Arc::new(move || ended.lock().push(tag.clone())));
        h.tracker.start(o);
    };
    watch("steam:1");
    watch("steam:2");
    watch("steam:3");
    h.tracker.cancel("steam:1");
    assert_eq!(*ended.lock(), vec!["steam:1".to_string()]);
    h.set_installed(true);
    advance(10_000).await;
    let mut sorted = ended.lock().clone();
    sorted.sort();
    assert_eq!(sorted, vec!["steam:1", "steam:2", "steam:3"]);
    watch("steam:4");
    h.tracker.dispose();
    assert_eq!(ended.lock().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_starts_own_cancel_ends_only_the_watch_it_made_never_a_later_watch_of_the_same_game() {
    let h = harness();
    let ended: Arc<Mutex<Vec<String>>> = Arc::default();
    let tagged = |tag: &str| -> WatchOptions {
        let ended = ended.clone();
        let tag = tag.to_string();
        let mut o = options("steam:1", "c", None);
        o.on_end = Some(Arc::new(move || ended.lock().push(tag.clone())));
        o
    };
    let first = h.tracker.start(tagged("first"));
    assert!(first.created);
    // A second start finds the watch: it does not own it, but hears when it ends.
    let joined = h.tracker.start(tagged("joined"));
    assert!(!joined.created);
    assert!(!joined.cancel());
    assert!(h.tracker.has("steam:1"));

    assert!(first.cancel());
    assert_eq!(*ended.lock(), vec!["first", "joined"]);
    let second = h.tracker.start(tagged("second"));
    assert!(second.created);
    // The first start's cancel, called late, leaves the new watch alone.
    assert!(!first.cancel());
    assert!(h.tracker.has("steam:1"));
    assert_eq!(*ended.lock(), vec!["first", "joined"]);
    assert!(second.cancel());
    assert_eq!(*ended.lock(), vec!["first", "joined", "second"]);
}

// describe('a watch the install queue holds')

/// Start a held watch; the counter it returns says how often its `on_end` ran.
fn start_held(h: &Harness, change: impl FnOnce(&mut WatchOptions)) -> Arc<AtomicUsize> {
    let ends = Arc::new(AtomicUsize::new(0));
    let mut o = options("steam:620", "Confirm the install in Steam", Some(h.probe()));
    o.hold_when_stalled = Some(true);
    {
        let ends = ends.clone();
        o.on_end = Some(Arc::new(move || {
            ends.fetch_add(1, Ordering::SeqCst);
        }));
    }
    change(&mut o);
    h.tracker.start(o);
    ends
}

fn count(ends: &Arc<AtomicUsize>) -> usize {
    ends.load(Ordering::SeqCst)
}

#[tokio::test(start_paused = true)]
async fn held_ends_as_failed_when_a_store_expected_to_show_a_fresh_install_never_did_so_the_queue_moves_on(
) {
    let h = harness();
    let ends = start_held(&h, |o| o.expect_store_start = Some(true));
    // The probe sees something, but not the install (still starting).
    h.set_probe(fingerprint_only("nothing yet"));
    advance(19_000).await;
    assert!(h.tracker.has("steam:620"));
    advance(2_000).await;
    let last = h.last();
    assert_eq!(last.state, InstallState::Failed);
    assert_eq!(last.message, Some(unconfirmed_message("Steam")));
    assert_eq!(
        unconfirmed_message("Steam"),
        "Steam did not start the install. Press Install to try again."
    );
    assert_eq!(count(&ends), 1);
    assert!(!h.tracker.has("steam:620"));
}

#[tokio::test(start_paused = true)]
async fn held_never_ends_a_held_watch_by_a_timer_when_the_store_is_not_expected_to_show_it() {
    let h = harness();
    let ends = start_held(&h, |_| {});
    h.set_probe(fingerprint_only("nothing yet"));
    // Long past both limits: still held, the confirming scan still runs, only the line says PlayOut cannot see it.
    advance(59_000).await;
    assert_eq!(h.tracker.list()[0].state, InstallState::Starting);
    advance(300_000).await;
    assert!(h.tracker.has("steam:620"));
    assert_eq!(count(&ends), 0);
    assert_eq!(
        blind_message("Steam"),
        "PlayOut cannot see Steam's progress. Remove it from the queue once Steam finished or cancelled it."
    );
    let last = h.last();
    assert_eq!(last.state, InstallState::Starting);
    assert_eq!(last.message, Some(blind_message("Steam")));
    assert_eq!(
        h.events()
            .iter()
            .filter(|e| e.message == Some(blind_message("Steam")))
            .count(),
        1
    );
    let scans = h.scans();
    advance(30_000).await;
    assert!(h.scans() > scans);
    // The confirming scan is what ends it.
    h.set_installed(true);
    advance(10_000).await;
    assert_eq!(h.last().state, InstallState::Done);
    assert_eq!(count(&ends), 1);
}

#[tokio::test(start_paused = true)]
async fn held_ends_a_held_watch_as_failed_after_the_long_last_resort_timeout_without_any_change() {
    let h = harness();
    let ends = start_held(&h, |_| {});
    // A store PlayOut cannot follow, cancelled there: the probe never sees anything new.
    h.set_probe(fingerprint_only("nothing yet"));
    advance(3_590_000).await;
    assert!(h.tracker.has("steam:620"));
    assert_eq!(count(&ends), 0);
    advance(20_000).await;
    assert_eq!(
        held_timeout_message("Steam", 3_600_000),
        "No progress from Steam for 1 hour, so PlayOut stopped waiting for it. Press Install to try again."
    );
    let last = h.last();
    assert_eq!(last.state, InstallState::Failed);
    assert_eq!(last.message, Some(held_timeout_message("Steam", 3_600_000)));
    assert_eq!(count(&ends), 1);
    assert!(!h.tracker.has("steam:620"));
}

#[tokio::test(start_paused = true)]
async fn held_never_ends_a_held_watch_whose_download_still_moves_nor_credits_a_suspend_to_the_long_timeout(
) {
    let h = harness();
    let ends = start_held(&h, |_| {});
    // One more byte every 50 minutes, for five hours: each change starts the long timeout again.
    for i in 0..6 {
        h.set_probe(ProbeResult {
            state: Some(InstallState::Downloading),
            bytes_done: Some(i),
            fingerprint: format!("bytes:{i}"),
            ..Default::default()
        });
        advance(3_000_000).await;
    }
    assert!(h.tracker.has("steam:620"));
    assert_eq!(count(&ends), 0);
    // The PC sleeps for two hours: the gap is not counted.
    h.tracker.pause();
    advance(7_200_000).await;
    h.tracker.resume();
    advance(10_000).await;
    assert!(h.tracker.has("steam:620"));
    assert_eq!(count(&ends), 0);
}

#[tokio::test(start_paused = true)]
async fn held_ends_a_held_watch_when_the_store_says_it_was_cancelled() {
    let h = harness();
    let ends = start_held(&h, |_| {});
    h.set_probe(probe_of(InstallState::Downloading, 5.0, "a"));
    advance(1_000).await;
    h.set_probe(ProbeResult {
        cancelled: Some(true),
        ..fingerprint_only("gone")
    });
    advance(1_000).await;
    let last = h.last();
    assert_eq!(last.state, InstallState::Failed);
    assert_eq!(last.message, Some(cancelled_message("Steam")));
    assert_eq!(count(&ends), 1);
}

#[tokio::test(start_paused = true)]
async fn held_keeps_watching_a_stalled_install_the_store_showed_and_only_says_so() {
    let h = harness();
    let ends = start_held(&h, |_| {});
    h.set_probe(probe_of(InstallState::Downloading, 40.0, "same"));
    advance(1_000).await;
    let last = h.last();
    assert_eq!(last.state, InstallState::Downloading);
    assert_eq!(last.percent, Some(40.0));
    // Long past both limits without a change: still watched, same state, the message says it may be paused.
    advance(120_000).await;
    assert!(h.tracker.has("steam:620"));
    assert_eq!(count(&ends), 0);
    let stalled = stalled_message("Steam", 60_000);
    assert_eq!(
        stalled,
        "No progress from Steam for 1 minute; it may be paused there"
    );
    let last = h.last();
    assert_eq!(last.state, InstallState::Downloading);
    assert_eq!(last.percent, Some(40.0));
    assert_eq!(last.message, Some(stalled.clone()));
    assert_eq!(h.tracker.list()[0].message, Some(stalled));
    // The line does not flicker: one stalled event, not one per probe.
    let events = h.events().len();
    advance(10_000).await;
    assert_eq!(h.events().len(), events);
    // The confirming scan keeps running.
    assert!(h.scans() > 5);
    // Progress again: the usual line comes back.
    h.set_probe(probe_of(InstallState::Downloading, 41.0, "moved"));
    advance(1_000).await;
    let last = h.last();
    assert_eq!(last.percent, Some(41.0));
    assert_eq!(last.message.as_deref(), Some("Installing through Steam…"));
    // And it still ends with done.
    h.set_installed(true);
    advance(10_000).await;
    assert_eq!(h.last().state, InstallState::Done);
    assert_eq!(count(&ends), 1);
}

#[tokio::test(start_paused = true)]
async fn held_keeps_the_stores_own_message_paused_in_steam_over_the_stall_line() {
    let h = harness();
    start_held(&h, |_| {});
    h.set_probe(ProbeResult {
        state: Some(InstallState::Queued),
        message: Some("Paused in Steam".to_string()),
        fingerprint: "paused".to_string(),
        ..Default::default()
    });
    advance(90_000).await;
    let first = h.tracker.list().remove(0);
    assert_eq!(first.state, InstallState::Queued);
    assert_eq!(first.message.as_deref(), Some("Paused in Steam"));
}

#[tokio::test(start_paused = true)]
async fn held_without_a_probe_holds_on_even_with_expect_store_start_and_says_playout_cannot_see_it()
{
    let h = harness();
    let ends = start_held(&h, |o| {
        o.probe = None;
        o.expect_store_start = Some(true);
    });
    advance(300_000).await;
    assert!(h.tracker.has("steam:620"));
    assert_eq!(count(&ends), 0);
    assert_eq!(h.tracker.list()[0].message, Some(blind_message("Steam")));
    assert!(!h
        .events()
        .iter()
        .any(|e| e.message == Some(timeout_message("Steam"))));
    h.set_installed(true);
    advance(10_000).await;
    assert_eq!(h.last().state, InstallState::Done);
}

#[tokio::test(start_paused = true)]
async fn held_does_not_count_a_suspend_against_the_unconfirmed_limit() {
    let h = harness();
    start_held(&h, |o| o.expect_store_start = Some(true));
    advance(10_000).await;
    h.tracker.pause();
    advance(60_000).await;
    h.tracker.resume();
    advance(5_000).await;
    assert!(h.tracker.has("steam:620"));
    advance(10_000).await;
    assert!(!h.tracker.has("steam:620"));
}

// Not in tracker.test.ts: a probe or scan that fails by panicking, and a resume told on a thread of the host.

struct PanickingScan;

#[async_trait]
impl TrackerScan for PanickingScan {
    async fn run(&self, _ids: &[SourceId], _options: TrackerScanOptions) -> anyhow::Result<()> {
        panic!("scan failed")
    }
}

#[tokio::test(start_paused = true)]
async fn a_probe_and_a_scan_that_panic_do_not_end_the_watch() {
    let installed = Arc::new(AtomicBool::new(false));
    let tracker = create_install_tracker(TrackerDeps {
        library: Arc::new(FakeLibrary {
            installed: installed.clone(),
        }),
        scan: Arc::new(PanickingScan),
        events: EventBus::default(),
        log: Logger::silent(),
        timing: Some(TIMING.into()),
        now: Some(clock()),
    });
    let probes = Arc::new(AtomicUsize::new(0));
    let probe: InstallProbe = {
        let probes = probes.clone();
        Arc::new(move || -> BoxFuture<'static, Option<ProbeResult>> {
            probes.fetch_add(1, Ordering::SeqCst);
            panic!("probe failed")
        })
    };
    tracker.start(options("steam:620", "c", Some(probe)));
    advance(15_000).await;
    assert!(tracker.has("steam:620"));
    assert!(probes.load(Ordering::SeqCst) >= 14);
    // The next confirming scan (it fails too, but the library knows the game) ends it.
    installed.store(true, Ordering::SeqCst);
    advance(10_000).await;
    assert!(!tracker.has("steam:620"));
}

#[tokio::test(start_paused = true)]
async fn a_resume_from_a_thread_without_a_runtime_arms_the_watches_again() {
    let h = harness();
    start(&h);
    h.tracker.pause();
    let tracker = h.tracker.clone();
    std::thread::spawn(move || tracker.resume())
        .join()
        .expect("the resume returns");
    h.set_probe(probe_of(InstallState::Downloading, 5.0, "a"));
    advance(1_000).await;
    assert_eq!(h.last().percent, Some(5.0));
}
