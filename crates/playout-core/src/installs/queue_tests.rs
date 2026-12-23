// Port of src/main/installs/queue.test.ts.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{
    InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntrySource, InstallQueueEntryState,
    PlayOutEvent, PlayOutEventName,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::queue::{
    create_install_queue, InstallQueue, InstallQueueAddResult, InstallQueueDeps, InstallQueueItem,
    InstallQueueOutcome, InstallQueuePauseMode, InstallQueueRunner, InstallQueueStart,
    InstallQueueStartOptions, InstallQueueStop, InstallQueueStopReason, PauseActiveOptions,
    MAX_QUEUE_ENTRIES,
};
use crate::events::EventBus;
use crate::logger::Logger;

/// One start that returned a download: its own end and whether its own stop ran.
struct FakeRun {
    signal: CancellationToken,
    stopped: AtomicBool,
    ended: AtomicBool,
}

type EndSender = Arc<Mutex<Option<oneshot::Sender<Option<InstallQueueOutcome>>>>>;
type PauseActiveFn = Arc<dyn Fn(&InstallQueueEntry, bool) -> InstallQueuePauseMode + Send + Sync>;

#[derive(Default)]
struct FakeState {
    started: Vec<(String, bool)>,
    runs: Vec<Arc<FakeRun>>,
    /// The signal of each start, in order.
    signals: Vec<CancellationToken>,
    stopped: Vec<String>,
    /// The reason each stop got, in order.
    stop_reasons: Vec<Option<InstallQueueStopReason>>,
    reported: Vec<(String, String)>,
    /// Runs of these games are not ended by their stop (past their transfer: they finish by themselves).
    linger_on_stop: HashSet<String>,
    /// The `handed_off` option of each start, in order.
    handed_off: Vec<bool>,
    /// Each start's `mark_handed_off`, by game.
    marks: HashMap<String, Arc<dyn Fn() + Send + Sync>>,
    /// Games `ready` holds back.
    not_ready: HashSet<String>,
    /// The next start of this game fails with this message.
    fail_next: HashMap<String, String>,
    skip_ids: HashSet<String>,
    /// Starts of these games wait until released.
    hold: HashMap<String, oneshot::Sender<()>>,
    hold_ids: HashSet<String>,
    ends: HashMap<String, EndSender>,
    /// `waiting_for` names the host of a game `ready` holds back.
    waiting_reason: bool,
    pause_active: Option<PauseActiveFn>,
}

/// A runner whose downloads end when the test says so.
#[derive(Default)]
struct FakeRunner {
    s: Arc<Mutex<FakeState>>,
}

impl FakeRunner {
    fn started(&self) -> Vec<(String, bool)> {
        self.s.lock().started.clone()
    }

    fn started_ids(&self) -> Vec<String> {
        self.s
            .lock()
            .started
            .iter()
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn stopped(&self) -> Vec<String> {
        self.s.lock().stopped.clone()
    }

    fn stop_reasons(&self) -> Vec<Option<InstallQueueStopReason>> {
        self.s.lock().stop_reasons.clone()
    }

    fn reported(&self) -> Vec<(String, String)> {
        self.s.lock().reported.clone()
    }

    fn handed_off(&self) -> Vec<bool> {
        self.s.lock().handed_off.clone()
    }

    fn signal(&self, index: usize) -> CancellationToken {
        self.s.lock().signals[index].clone()
    }

    fn runs(&self) -> Vec<Arc<FakeRun>> {
        self.s.lock().runs.clone()
    }

    /// `[stopped, ended]` of every run.
    fn run_flags(&self) -> Vec<[bool; 2]> {
        self.runs()
            .iter()
            .map(|run| {
                [
                    run.stopped.load(Ordering::SeqCst),
                    run.ended.load(Ordering::SeqCst),
                ]
            })
            .collect()
    }

    /// End the download of this game (`Retry`: its source could not be reached).
    fn finish(&self, game_id: &str, outcome: Option<InstallQueueOutcome>) {
        let end = self.s.lock().ends.get(game_id).cloned();
        if let Some(sender) = end.and_then(|end| end.lock().take()) {
            let _ = sender.send(outcome);
        }
    }

    /// The release of the held start of this game (TS `hold.get(id)`).
    fn take_hold(&self, game_id: &str) -> oneshot::Sender<()> {
        self.s.lock().hold.remove(game_id).expect("a held start")
    }

    fn release(&self, game_id: &str) {
        let _ = self.take_hold(game_id).send(());
    }

    fn mark(&self, game_id: &str) {
        let mark = self.s.lock().marks.get(game_id).cloned().expect("a mark");
        mark();
    }

    fn fail_next(&self, game_id: &str, message: &str) {
        self.s
            .lock()
            .fail_next
            .insert(game_id.to_string(), message.to_string());
    }

    fn skip(&self, game_id: &str) {
        self.s.lock().skip_ids.insert(game_id.to_string());
    }

    fn hold(&self, game_id: &str) {
        self.s.lock().hold_ids.insert(game_id.to_string());
    }

    fn unhold(&self, game_id: &str) {
        self.s.lock().hold_ids.remove(game_id);
    }

    fn not_ready(&self, game_id: &str) {
        self.s.lock().not_ready.insert(game_id.to_string());
    }

    fn all_ready(&self) {
        self.s.lock().not_ready.clear();
    }

    fn linger_on_stop(&self, game_id: &str) {
        self.s.lock().linger_on_stop.insert(game_id.to_string());
    }
}

#[async_trait]
impl InstallQueueRunner for FakeRunner {
    async fn start(
        &self,
        entry: InstallQueueEntry,
        options: InstallQueueStartOptions,
    ) -> anyhow::Result<InstallQueueStart> {
        let game_id = entry.game_id.clone();
        let held = {
            let mut s = self.s.lock();
            s.started.push((game_id.clone(), options.resumed));
            s.handed_off.push(options.handed_off);
            s.marks
                .insert(game_id.clone(), options.mark_handed_off.clone());
            s.signals.push(options.signal.clone());
            if s.hold_ids.contains(&game_id) {
                let (release, released) = oneshot::channel();
                s.hold.insert(game_id.clone(), release);
                Some(released)
            } else {
                None
            }
        };
        if let Some(released) = held {
            let _ = released.await;
        }
        let (run, end, ended) = {
            let mut s = self.s.lock();
            if let Some(error) = s.fail_next.remove(&game_id) {
                return Ok(InstallQueueStart {
                    error: Some(error),
                    ..Default::default()
                });
            }
            let run = Arc::new(FakeRun {
                signal: options.signal.clone(),
                stopped: AtomicBool::new(false),
                ended: AtomicBool::new(false),
            });
            s.runs.push(run.clone());
            let (sender, ended) = oneshot::channel();
            let end: EndSender = Arc::new(Mutex::new(Some(sender)));
            s.ends.insert(game_id.clone(), end.clone());
            (run, end, ended)
        };
        let done = {
            let run = run.clone();
            async move {
                let outcome = ended.await.ok().flatten();
                run.ended.store(true, Ordering::SeqCst);
                outcome
            }
            .boxed()
        };
        let state = self.s.clone();
        // Like the real runners: stops exactly this run's download.
        let stop: InstallQueueStop = Arc::new(move |reason| {
            if run.stopped.swap(true, Ordering::SeqCst) {
                return;
            }
            let linger = {
                let mut s = state.lock();
                s.stopped.push(game_id.clone());
                s.stop_reasons.push(reason);
                s.linger_on_stop.contains(&game_id)
            };
            // A run past its transfer (linger_on_stop) is not ended by the stop: it finishes by itself (finish()).
            if !linger {
                if let Some(sender) = end.lock().take() {
                    let _ = sender.send(None);
                }
            }
        });
        Ok(InstallQueueStart {
            error: None,
            done: Some(done),
            stop: Some(stop),
        })
    }

    fn report_error(&self, entry: &InstallQueueEntry, message: &str) {
        self.s
            .lock()
            .reported
            .push((entry.game_id.clone(), message.to_string()));
    }

    fn skip(&self, entry: &InstallQueueEntry) -> bool {
        self.s.lock().skip_ids.contains(&entry.game_id)
    }

    fn ready(&self, entry: &InstallQueueEntry) -> bool {
        !self.s.lock().not_ready.contains(&entry.game_id)
    }

    fn waiting_for(&self, entry: &InstallQueueEntry) -> Option<String> {
        let s = self.s.lock();
        (s.waiting_reason && s.not_ready.contains(&entry.game_id))
            .then(|| format!("Waiting for {} to come back online", entry.from))
    }

    fn pause_active(
        &self,
        entry: &InstallQueueEntry,
        options: PauseActiveOptions,
    ) -> InstallQueuePauseMode {
        let pause_active = self.s.lock().pause_active.clone();
        match pause_active {
            Some(pause_active) => pause_active(entry, options.resumed),
            None => InstallQueuePauseMode::Stop,
        }
    }
}

fn fake_runner() -> Arc<FakeRunner> {
    Arc::new(FakeRunner::default())
}

fn item(game_id: &str) -> InstallQueueItem {
    InstallQueueItem {
        game_id: game_id.to_string(),
        title: game_id.to_string(),
        kind: InstallQueueEntryKind::Store,
        source: InstallQueueEntrySource::Steam,
        from: "Steam".to_string(),
    }
}

fn rom_item(game_id: &str) -> InstallQueueItem {
    InstallQueueItem {
        game_id: game_id.to_string(),
        title: game_id.to_string(),
        kind: InstallQueueEntryKind::HostRom,
        source: InstallQueueEntrySource::Host,
        from: "DESKTOP".to_string(),
    }
}

/// An entry as queue.json holds it (TS `{ ...item(id), state, addedAt }`).
fn stored(item: &InstallQueueItem, state: &str, added_at: &str) -> Value {
    json!({
        "gameId": item.game_id,
        "title": item.title,
        "kind": item.kind.as_str(),
        "source": item.source.as_str(),
        "from": item.from,
        "state": state,
        "addedAt": added_at,
    })
}

fn at(position: i64) -> InstallQueueAddResult {
    InstallQueueAddResult {
        position,
        error: None,
    }
}

/// TS `new Promise((r) => setTimeout(r, 0))`: everything that is ready to run runs.
async fn tick() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

/// What `beforeEach` set up and `afterEach` took down.
struct Ctx {
    dir: tempfile::TempDir,
    bus: EventBus,
    emitted: Arc<Mutex<Vec<Vec<InstallQueueEntry>>>>,
    queues: Mutex<Vec<InstallQueue>>,
}

impl Ctx {
    fn new() -> Ctx {
        let dir = tempfile::Builder::new()
            .prefix("playout-queue-")
            .tempdir()
            .expect("a temp dir");
        let bus = EventBus::default();
        let emitted: Arc<Mutex<Vec<Vec<InstallQueueEntry>>>> = Arc::default();
        {
            let emitted = emitted.clone();
            drop(bus.on(PlayOutEventName::InstallsQueue, move |event| {
                if let PlayOutEvent::InstallsQueue(list) = event {
                    emitted.lock().push(list.clone());
                }
            }));
        }
        Ctx {
            dir,
            bus,
            emitted,
            queues: Mutex::new(Vec::new()),
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.path().join("queue.json")
    }

    fn queue_at(&self, state_file: PathBuf, settle_wait_ms: Option<u64>) -> InstallQueue {
        let q = create_install_queue(InstallQueueDeps {
            state_file,
            events: self.bus.clone(),
            log: Logger::silent(),
            now: None,
            settle_wait_ms,
        });
        self.queues.lock().push(q.clone());
        q
    }

    fn make_queue(&self) -> InstallQueue {
        self.queue_at(self.file(), None)
    }

    fn emitted_len(&self) -> usize {
        self.emitted.lock().len()
    }

    fn last_emitted(&self) -> Vec<InstallQueueEntry> {
        self.emitted.lock().last().cloned().expect("an event")
    }

    async fn write(&self, entries: Value) {
        tokio::fs::write(
            self.file(),
            serde_json::to_string(&json!({ "version": 1, "entries": entries })).unwrap(),
        )
        .await
        .unwrap();
    }

    async fn saved(&self) -> Value {
        serde_json::from_str(&tokio::fs::read_to_string(self.file()).await.unwrap()).unwrap()
    }

    /// `afterEach`.
    async fn close(self) {
        let queues: Vec<InstallQueue> = std::mem::take(&mut *self.queues.lock());
        for q in queues {
            q.dispose().await;
        }
    }
}

fn state_name(state: InstallQueueEntryState) -> &'static str {
    state.as_str()
}

fn ids(q: &InstallQueue) -> Vec<String> {
    q.list()
        .iter()
        .map(|e| format!("{}:{}", e.game_id, state_name(e.state)))
        .collect()
}

fn game_ids(list: &[InstallQueueEntry]) -> Vec<String> {
    list.iter().map(|e| e.game_id.clone()).collect()
}

fn saved_ids(saved: &Value) -> Vec<String> {
    saved["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            format!(
                "{}:{}",
                e["gameId"].as_str().unwrap(),
                e["state"].as_str().unwrap()
            )
        })
        .collect()
}

fn pair(game_id: &str, flag: bool) -> (String, bool) {
    (game_id.to_string(), flag)
}

/// `q.add(item)` going on by itself.
fn adding(q: &InstallQueue, item: InstallQueueItem) -> JoinHandle<InstallQueueAddResult> {
    let q = q.clone();
    tokio::spawn(async move { q.add(item).await })
}

// describe('install queue')

#[tokio::test]
async fn runs_one_download_at_a_time_whatever_the_kind_in_the_order_they_were_added() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    let rom = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.register(InstallQueueEntryKind::HostRom, rom.clone());
    q.begin().await;

    assert_eq!(q.add(item("steam:1")).await, at(0));
    assert_eq!(q.add(rom_item("remote:h:rom:a")).await, at(1));
    assert_eq!(q.add(item("gog:2")).await, at(2));
    // Already queued: its place, no second entry.
    assert_eq!(q.add(item("gog:2")).await, at(2));
    assert_eq!(
        ids(&q),
        ["steam:1:active", "remote:h:rom:a:waiting", "gog:2:waiting"]
    );
    assert_eq!(store.started(), [pair("steam:1", false)]);
    assert!(rom.started().is_empty());
    assert_eq!(q.active_id().as_deref(), Some("steam:1"));
    assert_eq!(
        game_ids(&ctx.last_emitted()),
        ["steam:1", "remote:h:rom:a", "gog:2"]
    );

    store.finish("steam:1", None);
    tick().await;
    assert_eq!(rom.started(), [pair("remote:h:rom:a", false)]);
    assert_eq!(ids(&q), ["remote:h:rom:a:active", "gog:2:waiting"]);

    rom.finish("remote:h:rom:a", None);
    tick().await;
    assert_eq!(store.started_ids(), ["steam:1", "gog:2"]);
    store.finish("gog:2", None);
    tick().await;
    assert!(q.list().is_empty());
    assert!(ctx.last_emitted().is_empty());
    ctx.close().await;
}

#[tokio::test]
async fn returns_an_immediate_start_error_to_the_caller_and_reports_one_that_comes_at_a_later_turn()
{
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.begin().await;

    store.fail_next("steam:1", "Steam is not installed");
    assert_eq!(
        q.add(item("steam:1")).await,
        InstallQueueAddResult {
            position: 0,
            error: Some("Steam is not installed".to_string()),
        }
    );
    assert!(store.reported().is_empty());
    assert!(q.list().is_empty());

    q.add(item("steam:2")).await;
    q.add(item("steam:3")).await;
    q.add(item("steam:4")).await;
    store.fail_next("steam:3", "no install form");
    store.finish("steam:2", None);
    tick().await;
    // steam:3 failed in its turn: reported, dropped, and steam:4 started.
    assert_eq!(
        store.reported(),
        [("steam:3".to_string(), "no install form".to_string())]
    );
    assert_eq!(ids(&q), ["steam:4:active"]);
    ctx.close().await;
}

#[tokio::test]
async fn skips_a_game_whose_turn_comes_when_it_no_longer_needs_installing() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.begin().await;
    q.add(item("steam:1")).await;
    q.add(item("steam:2")).await;
    q.add(item("steam:3")).await;
    store.skip("steam:2");
    store.finish("steam:1", None);
    tick().await;
    assert_eq!(store.started_ids(), ["steam:1", "steam:3"]);
    assert!(store.reported().is_empty());
    ctx.close().await;
}

#[tokio::test]
async fn removes_a_waiting_game_or_stops_the_active_one_and_starts_the_next() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.begin().await;
    q.add(item("steam:1")).await;
    q.add(item("steam:2")).await;
    q.add(item("steam:3")).await;

    q.remove("steam:2");
    assert!(store.stopped().is_empty());
    assert_eq!(ids(&q), ["steam:1:active", "steam:3:waiting"]);

    q.remove("steam:1");
    assert_eq!(store.stopped(), ["steam:1"]);
    tick().await;
    assert_eq!(ids(&q), ["steam:3:active"]);
    assert_eq!(store.started_ids(), ["steam:1", "steam:3"]);
    q.remove("nope");
    assert_eq!(ids(&q), ["steam:3:active"]);
    ctx.close().await;
}

#[tokio::test]
async fn stops_a_game_removed_while_its_start_still_runs_once_the_start_returns() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.begin().await;
    store.hold("steam:1");
    let first = adding(&q, item("steam:1"));
    tick().await;
    q.add(item("steam:2")).await;
    q.remove("steam:1");
    assert!(store.stopped().is_empty());
    tick().await;
    // The next one does not wait for the slow start.
    assert_eq!(store.started_ids(), ["steam:1", "steam:2"]);
    store.release("steam:1");
    assert_eq!(first.await.unwrap(), at(0));
    assert_eq!(store.stopped(), ["steam:1"]);
    assert_eq!(ids(&q), ["steam:2:active"]);
    ctx.close().await;
}

#[tokio::test]
async fn a_game_removed_and_added_again_during_its_start_the_old_run_never_stops_the_new_one_and_never_overlaps_it(
) {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.begin().await;
    store.hold("steam:1");
    let first = adding(&q, item("steam:1"));
    tick().await;
    q.remove("steam:1");
    assert!(store.signal(0).is_cancelled());
    let second = adding(&q, item("steam:1"));
    tick().await;
    // The new run waits for the old start to settle: no second start of the game yet.
    assert_eq!(store.started().len(), 1);
    assert_eq!(ids(&q), ["steam:1:active"]);

    store.unhold("steam:1");
    store.release("steam:1");
    assert_eq!(first.await.unwrap(), at(0));
    assert_eq!(second.await.unwrap(), at(0));
    // The old start's own download was stopped; the new run's is untouched and still the active one.
    assert_eq!(store.started().len(), 2);
    assert_eq!(store.run_flags(), [[true, true], [false, false]]);
    assert!(!store.signal(1).is_cancelled());
    // Still one download at a time: the next game waits behind it.
    assert_eq!(q.add(item("steam:2")).await, at(1));
    assert_eq!(store.started_ids(), ["steam:1", "steam:1"]);
    store.finish("steam:1", None);
    tick().await;
    assert_eq!(store.started_ids(), ["steam:1", "steam:1", "steam:2"]);
    ctx.close().await;
}

#[tokio::test]
async fn a_start_that_never_settles_holds_the_next_run_of_the_game_only_so_long_and_its_late_stop_is_its_own(
) {
    let ctx = Ctx::new();
    let q = ctx.queue_at(ctx.file(), Some(20));
    let store = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.begin().await;
    store.hold("steam:1");
    let _first = adding(&q, item("steam:1"));
    tick().await;
    let old_hold = store.take_hold("steam:1");
    q.remove("steam:1");
    store.unhold("steam:1");
    q.add(item("steam:1")).await;
    assert_eq!(store.started().len(), 2);
    assert_eq!(store.runs().len(), 1);
    // The old start returns late: only what it made is stopped.
    let _ = old_hold.send(());
    tick().await;
    let stopped: Vec<bool> = store.run_flags().iter().map(|flags| flags[0]).collect();
    assert_eq!(stopped, [false, true]);
    assert!(!store.runs()[0].signal.is_cancelled());
    assert_eq!(ids(&q), ["steam:1:active"]);
    ctx.close().await;
}

#[tokio::test]
async fn moves_waiting_games_never_past_the_active_one() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    q.register(InstallQueueEntryKind::Store, fake_runner());
    q.begin().await;
    for id in ["steam:1", "steam:2", "steam:3", "steam:4"] {
        q.add(item(id)).await;
    }

    q.move_("steam:4", -1);
    assert_eq!(
        ids(&q),
        [
            "steam:1:active",
            "steam:2:waiting",
            "steam:4:waiting",
            "steam:3:waiting"
        ]
    );
    q.move_("steam:2", -1);
    q.move_("steam:1", 1);
    q.move_("steam:3", 1);
    assert_eq!(
        ids(&q),
        [
            "steam:1:active",
            "steam:2:waiting",
            "steam:4:waiting",
            "steam:3:waiting"
        ]
    );
    q.move_("steam:2", 1);
    assert_eq!(
        ids(&q),
        [
            "steam:1:active",
            "steam:4:waiting",
            "steam:2:waiting",
            "steam:3:waiting"
        ]
    );
    ctx.close().await;
}

#[tokio::test]
async fn keeps_the_line_on_disk_and_resumes_the_active_download_after_a_restart() {
    let ctx = Ctx::new();
    let first = ctx.make_queue();
    let store = fake_runner();
    first.register(InstallQueueEntryKind::Store, store.clone());
    first.begin().await;
    first.add(item("steam:1")).await;
    first.add(rom_item("remote:h:rom:a")).await;
    first.add(item("steam:2")).await;
    // PlayOut quits: the watch ending on the way out does not move the line on.
    first.dispose().await;
    store.finish("steam:1", None);
    tick().await;
    assert_eq!(
        game_ids(&first.list()),
        ["steam:1", "remote:h:rom:a", "steam:2"]
    );
    assert_eq!(
        saved_ids(&ctx.saved().await),
        [
            "steam:1:active",
            "remote:h:rom:a:waiting",
            "steam:2:waiting"
        ]
    );

    let second = ctx.make_queue();
    let store2 = fake_runner();
    let rom2 = fake_runner();
    second.register(InstallQueueEntryKind::Store, store2.clone());
    second.register(InstallQueueEntryKind::HostRom, rom2.clone());
    // Added before begin: waits behind the saved line.
    assert_eq!(second.add(item("steam:9")).await, at(3));
    assert!(store2.started().is_empty());
    second.begin().await;
    second.begin().await;
    assert_eq!(store2.started(), [pair("steam:1", true)]);
    store2.finish("steam:1", None);
    tick().await;
    assert_eq!(rom2.started(), [pair("remote:h:rom:a", false)]);
    assert_eq!(
        ids(&second),
        [
            "remote:h:rom:a:active",
            "steam:2:waiting",
            "steam:9:waiting"
        ]
    );
    ctx.close().await;
}

#[tokio::test]
async fn drops_a_saved_active_entry_that_no_longer_needs_installing_and_starts_at_once_when_idle_before_begin(
) {
    let ctx = Ctx::new();
    ctx.write(json!([
        stored(&item("steam:2"), "waiting", "2026-01-01T00:00:00.000Z"),
        stored(&item("steam:1"), "active", "2026-01-01T00:00:00.000Z"),
    ]))
    .await;
    let q = ctx.make_queue();
    let store = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    store.skip("steam:1");
    // The saved active one goes first, whatever its place in the file.
    assert_eq!(q.add(item("steam:3")).await, at(2));
    q.begin().await;
    assert_eq!(store.started(), [pair("steam:2", false)]);

    let empty = ctx.queue_at(ctx.dir.path().join("other.json"), None);
    let runner = fake_runner();
    empty.register(InstallQueueEntryKind::Store, runner.clone());
    assert_eq!(empty.add(item("steam:5")).await, at(0));
    assert_eq!(runner.started(), [pair("steam:5", false)]);
    ctx.close().await;
}

#[tokio::test]
async fn keeps_an_entry_whose_source_cannot_be_reached_at_its_place_starts_the_others_and_retries_it_on_poke(
) {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    let rom = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.register(InstallQueueEntryKind::HostRom, rom.clone());
    q.begin().await;
    q.add(rom_item("remote:h:rom:a")).await;
    q.add(rom_item("remote:h:rom:b")).await;
    q.add(item("steam:1")).await;
    // The host is offline: the runner holds its games back and the run asks for a retry.
    rom.not_ready("remote:h:rom:a");
    rom.not_ready("remote:h:rom:b");
    rom.finish("remote:h:rom:a", Some(InstallQueueOutcome::Retry));
    tick().await;
    // Kept (waiting, still first of the waiting ones), the host's other game not started, the store one runs.
    assert_eq!(rom.started_ids(), ["remote:h:rom:a"]);
    assert_eq!(store.started_ids(), ["steam:1"]);
    assert_eq!(
        ids(&q),
        [
            "steam:1:active",
            "remote:h:rom:a:waiting",
            "remote:h:rom:b:waiting"
        ]
    );
    store.finish("steam:1", None);
    tick().await;
    // Nothing ready: idle, no loop.
    assert_eq!(
        ids(&q),
        ["remote:h:rom:a:waiting", "remote:h:rom:b:waiting"]
    );
    assert_eq!(rom.started().len(), 1);
    q.poke();
    tick().await;
    assert_eq!(rom.started().len(), 1);
    // A new game that is ready starts at once, though held entries wait before it.
    assert_eq!(q.add(item("steam:2")).await, at(0));
    assert_eq!(
        ids(&q),
        [
            "steam:2:active",
            "remote:h:rom:a:waiting",
            "remote:h:rom:b:waiting"
        ]
    );
    store.finish("steam:2", None);
    tick().await;
    // The host is back: the line goes on in its order.
    rom.all_ready();
    q.poke();
    tick().await;
    assert_eq!(rom.started_ids(), ["remote:h:rom:a", "remote:h:rom:a"]);
    assert_eq!(ids(&q), ["remote:h:rom:a:active", "remote:h:rom:b:waiting"]);
    // A held entry can still be removed.
    rom.not_ready("remote:h:rom:b");
    q.remove("remote:h:rom:b");
    assert_eq!(ids(&q), ["remote:h:rom:a:active"]);
    ctx.close().await;
}

#[tokio::test]
async fn lists_a_held_entrys_waiting_reason_from_its_runner_and_sends_the_list_again_on_poke() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    let rom = fake_runner();
    rom.s.lock().waiting_reason = true;
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.register(InstallQueueEntryKind::HostRom, rom.clone());
    q.begin().await;
    q.add(item("steam:1")).await;
    q.add(rom_item("remote:h:rom:a")).await;
    rom.not_ready("remote:h:rom:a");
    let list = q.list();
    assert_eq!(list[1].game_id, "remote:h:rom:a");
    assert_eq!(
        list[1].waiting_for.as_deref(),
        Some("Waiting for DESKTOP to come back online")
    );
    // The active entry and a game simply waiting its turn have none.
    assert_eq!(list[0].waiting_for, None);
    // Back online: poke sends the list again without the reason.
    rom.all_ready();
    let before = ctx.emitted_len();
    q.poke();
    assert_eq!(ctx.emitted_len(), before + 1);
    assert_eq!(ctx.last_emitted()[1].waiting_for, None);
    // Never saved with the entry.
    q.dispose().await;
    rom.not_ready("remote:h:rom:a");
    let saved = ctx.saved().await;
    assert!(saved["entries"][1].get("waitingFor").is_none());
    ctx.close().await;
}

#[tokio::test]
async fn never_restarts_a_retried_entry_before_a_poke_even_if_its_runner_says_it_is_ready() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let rom = fake_runner();
    q.register(InstallQueueEntryKind::HostRom, rom.clone());
    q.begin().await;
    q.add(rom_item("remote:h:rom:a")).await;
    rom.finish("remote:h:rom:a", Some(InstallQueueOutcome::Retry));
    tick().await;
    tick().await;
    assert_eq!(rom.started().len(), 1);
    assert_eq!(ids(&q), ["remote:h:rom:a:waiting"]);
    q.poke();
    tick().await;
    assert_eq!(rom.started().len(), 2);
    ctx.close().await;
}

#[tokio::test]
async fn saves_the_hand_off_with_the_entry_only_in_the_file_and_resumes_without_it_as_a_full_start()
{
    let ctx = Ctx::new();
    let first = ctx.make_queue();
    let store = fake_runner();
    first.register(InstallQueueEntryKind::Store, store.clone());
    first.begin().await;
    first.add(item("steam:1")).await;
    first.add(item("steam:2")).await;
    assert_eq!(store.handed_off(), [false]);
    store.mark("steam:1");
    first.dispose().await;
    let saved = ctx.saved().await;
    assert_eq!(saved["entries"][0]["handedOff"], json!(true));
    assert!(saved["entries"][1].get("handedOff").is_none());
    // Not part of the public entry.
    assert!(serde_json::to_value(&first.list()[0])
        .unwrap()
        .get("handedOff")
        .is_none());
    assert!(!ctx
        .emitted
        .lock()
        .iter()
        .flatten()
        .any(|e| serde_json::to_value(e).unwrap().get("handedOff").is_some()));

    let second = ctx.make_queue();
    let store2 = fake_runner();
    second.register(InstallQueueEntryKind::Store, store2.clone());
    second.begin().await;
    assert_eq!(store2.started(), [pair("steam:1", true)]);
    assert_eq!(store2.handed_off(), [true]);
    second.dispose().await;

    // PlayOut quit before the hand-off was marked (or the file predates the flag): not handed off.
    let mut raw = ctx.saved().await;
    raw["entries"][0]
        .as_object_mut()
        .unwrap()
        .remove("handedOff");
    tokio::fs::write(ctx.file(), serde_json::to_string(&raw).unwrap())
        .await
        .unwrap();
    let third = ctx.make_queue();
    let store3 = fake_runner();
    third.register(InstallQueueEntryKind::Store, store3.clone());
    third.begin().await;
    assert_eq!(store3.started(), [pair("steam:1", true)]);
    assert_eq!(store3.handed_off(), [false]);
    ctx.close().await;
}

#[tokio::test]
async fn caps_titles_origins_and_the_number_of_entries() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.begin().await;
    q.add(InstallQueueItem {
        title: "x".repeat(2000),
        from: "y".repeat(2000),
        ..item("steam:1")
    })
    .await;
    assert_eq!(q.list()[0].title.encode_utf16().count(), 500);
    assert_eq!(q.list()[0].from.encode_utf16().count(), 200);
    for i in 2..=MAX_QUEUE_ENTRIES {
        q.add(item(&format!("steam:{i}"))).await;
    }
    assert_eq!(q.list().len(), MAX_QUEUE_ENTRIES);
    let over = q.add(item("steam:extra")).await;
    assert!(over.error.as_deref().is_some_and(|e| e.contains("full")));
    assert!(!q.has("steam:extra"));
    // A game already queued still answers with its place.
    assert_eq!(q.add(item("steam:2")).await, at(1));
    ctx.close().await;
}

#[tokio::test]
async fn drops_only_the_invalid_entries_of_a_damaged_file() {
    let ctx = Ctx::new();
    let mut long_title = stored(&item("steam:2"), "waiting", "x");
    long_title["title"] = json!("z".repeat(501));
    ctx.write(json!([
        stored(&item("steam:1"), "waiting", "2026-01-01T00:00:00.000Z"),
        { "gameId": "steam:bad", "kind": "nope" },
        42,
        long_title,
        stored(&item("steam:3"), "waiting", "2026-01-01T00:00:00.000Z"),
    ]))
    .await;
    let q = ctx.make_queue();
    q.register(InstallQueueEntryKind::Store, fake_runner());
    q.add(item("steam:9")).await;
    assert_eq!(game_ids(&q.list()), ["steam:1", "steam:3", "steam:9"]);
    ctx.close().await;
}

// Port-only: TS took an entry of any source; here one of a store this version does not know waits in the file.
#[tokio::test]
async fn keeps_the_entries_of_a_store_it_does_not_know_in_the_file() {
    let ctx = Ctx::new();
    let of_itch = |id: &str| {
        let mut entry = stored(&item(id), "waiting", "2026-01-01T00:00:00.000Z");
        entry["source"] = json!("itch");
        entry
    };
    let mut broken = of_itch("itch:3");
    broken["state"] = json!("dancing");
    ctx.write(json!([
        of_itch("itch:1"),
        stored(&item("steam:1"), "waiting", "2026-01-01T00:00:00.000Z"),
        of_itch("steam:9"),
        broken,
    ]))
    .await;
    let q = ctx.make_queue();
    q.register(InstallQueueEntryKind::Store, fake_runner());
    // Its game is in the line again, from a store that is known: the old entry goes.
    q.add(item("steam:9")).await;
    assert_eq!(game_ids(&q.list()), ["steam:1", "steam:9"]);
    q.dispose().await;
    let saved = ctx.saved().await;
    assert_eq!(saved["version"], 1);
    let entries = saved["entries"].as_array().expect("the entries");
    let ids: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["gameId"].as_str())
        .collect();
    assert_eq!(ids, ["steam:1", "steam:9", "itch:1"]);
    assert_eq!(entries[2], of_itch("itch:1"));
    ctx.close().await;
}

// describe('install queue: pause and resume')

/// One call of a runner's `pause_active`: the game and whether it was a resumed entry.
type Asked = Arc<Mutex<Vec<(String, bool)>>>;

/// A store runner that cannot pause (holds) and a ROM runner that stops; `asked` lists its pause_active calls.
fn setup(ctx: &Ctx) -> (InstallQueue, Arc<FakeRunner>, Arc<FakeRunner>, Asked) {
    let q = ctx.make_queue();
    let store = fake_runner();
    let rom = fake_runner();
    let asked: Asked = Arc::default();
    {
        let asked = asked.clone();
        store.s.lock().pause_active =
            Some(Arc::new(move |entry: &InstallQueueEntry, resumed: bool| {
                asked.lock().push((entry.game_id.clone(), resumed));
                InstallQueuePauseMode::Hold
            }));
    }
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.register(InstallQueueEntryKind::HostRom, rom.clone());
    (q, store, rom, asked)
}

fn states(q: &InstallQueue) -> Vec<String> {
    q.list()
        .iter()
        .map(|e| {
            format!(
                "{}:{}{}",
                e.game_id,
                state_name(e.state),
                if e.paused == Some(true) {
                    ":paused"
                } else {
                    ""
                }
            )
        })
        .collect()
}

const PAUSE: Option<InstallQueueStopReason> = Some(InstallQueueStopReason::Pause);

#[tokio::test]
async fn a_paused_waiting_game_keeps_its_place_is_skipped_for_the_next_one_and_goes_in_its_turn_once_resumed(
) {
    let ctx = Ctx::new();
    let (q, store, rom, _asked) = setup(&ctx);
    q.begin().await;
    q.add(item("steam:1")).await;
    q.add(rom_item("remote:h:rom:a")).await;
    q.add(item("steam:2")).await;
    q.pause(Some("remote:h:rom:a"));
    assert_eq!(
        states(&q),
        [
            "steam:1:active",
            "remote:h:rom:a:waiting:paused",
            "steam:2:waiting"
        ]
    );
    assert_eq!(
        ctx.last_emitted()
            .iter()
            .find(|e| e.game_id == "remote:h:rom:a")
            .and_then(|e| e.paused),
        Some(true)
    );
    // Pausing it again changes nothing.
    let before = ctx.emitted_len();
    q.pause(Some("remote:h:rom:a"));
    assert_eq!(ctx.emitted_len(), before);

    store.finish("steam:1", None);
    tick().await;
    assert!(rom.started().is_empty());
    assert_eq!(
        states(&q),
        ["steam:2:active", "remote:h:rom:a:waiting:paused"]
    );
    // Resumed while another downloads: it waits its turn.
    q.resume(Some("remote:h:rom:a"));
    assert_eq!(states(&q), ["steam:2:active", "remote:h:rom:a:waiting"]);
    assert_eq!(q.list()[1].paused, None);
    store.finish("steam:2", None);
    tick().await;
    assert_eq!(rom.started_ids(), ["remote:h:rom:a"]);
    ctx.close().await;
}

#[tokio::test]
async fn resuming_a_paused_game_while_nothing_downloads_starts_it_at_once() {
    let ctx = Ctx::new();
    let (q, _store, rom, _asked) = setup(&ctx);
    q.begin().await;
    q.add(rom_item("remote:h:rom:a")).await;
    q.pause(Some("remote:h:rom:a"));
    tick().await;
    assert_eq!(states(&q), ["remote:h:rom:a:waiting:paused"]);
    q.resume(Some("remote:h:rom:a"));
    tick().await;
    assert_eq!(states(&q), ["remote:h:rom:a:active"]);
    let resumed: Vec<bool> = rom.started().iter().map(|(_, resumed)| *resumed).collect();
    assert_eq!(resumed, [false, false]);
    ctx.close().await;
}

#[tokio::test]
async fn pausing_the_active_rom_download_stops_its_run_with_pause_keeps_it_first_and_starts_the_next(
) {
    let ctx = Ctx::new();
    let (q, store, rom, _asked) = setup(&ctx);
    q.begin().await;
    q.add(rom_item("remote:h:rom:a")).await;
    q.add(item("steam:1")).await;
    q.pause(Some("remote:h:rom:a"));
    assert_eq!(rom.stopped(), ["remote:h:rom:a"]);
    assert_eq!(rom.stop_reasons(), [PAUSE]);
    assert!(rom.signal(0).is_cancelled());
    tick().await;
    assert_eq!(store.started_ids(), ["steam:1"]);
    assert_eq!(
        states(&q),
        ["steam:1:active", "remote:h:rom:a:waiting:paused"]
    );
    // Its stopped run ending late does not move the line.
    rom.finish("remote:h:rom:a", None);
    tick().await;
    assert_eq!(
        states(&q),
        ["steam:1:active", "remote:h:rom:a:waiting:paused"]
    );
    // Removing a game still stops it without a reason.
    q.remove("steam:1");
    assert_eq!(store.stop_reasons(), [None::<InstallQueueStopReason>]);
    ctx.close().await;
}

#[tokio::test]
async fn a_rom_download_paused_while_it_was_being_added_past_its_transfer_leaves_the_queue_when_it_finishes(
) {
    let ctx = Ctx::new();
    let (q, store, rom, _asked) = setup(&ctx);
    rom.linger_on_stop("remote:h:rom:a");
    q.begin().await;
    q.add(rom_item("remote:h:rom:a")).await;
    q.add(item("steam:1")).await;
    q.pause(Some("remote:h:rom:a"));
    tick().await;
    assert_eq!(
        states(&q),
        ["steam:1:active", "remote:h:rom:a:waiting:paused"]
    );
    // The scan and import finish anyway: an installed game is not left paused in the queue.
    rom.finish("remote:h:rom:a", Some(InstallQueueOutcome::Finished));
    tick().await;
    assert_eq!(states(&q), ["steam:1:active"]);
    assert!(store.stopped().is_empty());
    ctx.close().await;
}

#[tokio::test]
async fn a_paused_then_resumed_rom_download_is_not_dropped_by_its_old_run_finishing() {
    let ctx = Ctx::new();
    let (q, _store, rom, _asked) = setup(&ctx);
    rom.linger_on_stop("remote:h:rom:a");
    q.begin().await;
    q.add(rom_item("remote:h:rom:a")).await;
    q.add(rom_item("remote:h:rom:b")).await;
    q.pause(Some("remote:h:rom:a"));
    q.resume(Some("remote:h:rom:a"));
    rom.finish("remote:h:rom:a", Some(InstallQueueOutcome::Finished));
    tick().await;
    // Not paused any more: its next run decides, the entry stays.
    assert!(game_ids(&q.list()).contains(&"remote:h:rom:a".to_string()));
    ctx.close().await;
}

#[tokio::test]
async fn pausing_a_rom_download_whose_start_still_runs_stops_what_the_start_made_with_pause() {
    let ctx = Ctx::new();
    let (q, _store, rom, _asked) = setup(&ctx);
    rom.hold("remote:h:rom:a");
    q.begin().await;
    let first = adding(&q, rom_item("remote:h:rom:a"));
    tick().await;
    q.pause(Some("remote:h:rom:a"));
    assert!(rom.signal(0).is_cancelled());
    rom.release("remote:h:rom:a");
    first.await.unwrap();
    assert_eq!(rom.stop_reasons(), [PAUSE]);
    assert_eq!(states(&q), ["remote:h:rom:a:waiting:paused"]);
    ctx.close().await;
}

#[tokio::test]
async fn a_store_download_that_cannot_be_paused_stays_active_and_holds_the_line_resume_only_clears_the_mark(
) {
    let ctx = Ctx::new();
    let (q, store, _rom, asked) = setup(&ctx);
    q.begin().await;
    q.add(item("steam:1")).await;
    q.add(item("steam:2")).await;
    q.pause(Some("steam:1"));
    assert_eq!(*asked.lock(), [pair("steam:1", false)]);
    assert!(store.stopped().is_empty());
    assert!(!store.signal(0).is_cancelled());
    assert_eq!(states(&q), ["steam:1:active:paused", "steam:2:waiting"]);
    tick().await;
    assert_eq!(store.started_ids(), ["steam:1"]);
    // Paused again: the store is not asked twice.
    q.pause(Some("steam:1"));
    assert_eq!(asked.lock().len(), 1);
    q.resume(Some("steam:1"));
    assert_eq!(states(&q), ["steam:1:active", "steam:2:waiting"]);
    assert_eq!(asked.lock().len(), 1);
    // It still ends the usual way.
    store.finish("steam:1", None);
    tick().await;
    assert_eq!(states(&q), ["steam:2:active"]);
    ctx.close().await;
}

#[tokio::test]
async fn a_paused_store_download_that_ends_leaves_the_queue_and_removing_paused_games_works() {
    let ctx = Ctx::new();
    let (q, store, _rom, _asked) = setup(&ctx);
    q.begin().await;
    q.add(item("steam:1")).await;
    q.add(item("steam:2")).await;
    q.add(item("steam:3")).await;
    q.pause(None);
    store.finish("steam:1", None);
    tick().await;
    // Everything left is paused: nothing starts.
    assert_eq!(
        states(&q),
        ["steam:2:waiting:paused", "steam:3:waiting:paused"]
    );
    assert_eq!(store.started_ids(), ["steam:1"]);
    q.remove("steam:2");
    assert_eq!(states(&q), ["steam:3:waiting:paused"]);
    assert_eq!(store.started_ids(), ["steam:1"]);
    ctx.close().await;
}

#[tokio::test]
async fn pause_all_and_resume_all_apply_to_every_game_a_new_game_still_starts_when_everything_is_paused(
) {
    let ctx = Ctx::new();
    let (q, store, rom, asked) = setup(&ctx);
    q.begin().await;
    q.add(rom_item("remote:h:rom:a")).await;
    q.add(item("steam:1")).await;
    q.add(rom_item("remote:h:rom:b")).await;
    q.pause(None);
    tick().await;
    assert_eq!(rom.stop_reasons(), [PAUSE]);
    assert!(asked.lock().is_empty());
    assert!(store.started().is_empty());
    assert_eq!(
        states(&q),
        [
            "remote:h:rom:a:waiting:paused",
            "steam:1:waiting:paused",
            "remote:h:rom:b:waiting:paused"
        ]
    );
    // Paused games can be moved.
    q.move_("remote:h:rom:b", -1);
    assert_eq!(
        game_ids(&q.list()),
        ["remote:h:rom:a", "remote:h:rom:b", "steam:1"]
    );
    assert_eq!(q.add(item("steam:9")).await, at(0));
    assert_eq!(states(&q)[0], "steam:9:active");
    q.resume(None);
    assert!(!q.list().iter().any(|e| e.paused == Some(true)));
    store.finish("steam:9", None);
    tick().await;
    assert_eq!(states(&q)[0], "remote:h:rom:a:active");
    assert_eq!(rom.started_ids(), ["remote:h:rom:a", "remote:h:rom:a"]);
    ctx.close().await;
}

#[tokio::test]
async fn pause_all_with_a_store_download_active_holds_it_and_pauses_the_rest() {
    let ctx = Ctx::new();
    let (q, store, _rom, asked) = setup(&ctx);
    q.begin().await;
    q.add(item("steam:1")).await;
    q.add(rom_item("remote:h:rom:a")).await;
    q.pause(None);
    let asked_ids: Vec<String> = asked.lock().iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(asked_ids, ["steam:1"]);
    assert_eq!(
        states(&q),
        ["steam:1:active:paused", "remote:h:rom:a:waiting:paused"]
    );
    assert!(store.stopped().is_empty());
    ctx.close().await;
}

#[tokio::test]
async fn a_runner_without_a_pause_of_its_own_or_whose_pause_active_throws_is_stopped() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    store.s.lock().pause_active = Some(Arc::new(
        |_entry: &InstallQueueEntry, _resumed: bool| -> InstallQueuePauseMode { panic!("boom") },
    ));
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.begin().await;
    q.add(item("steam:1")).await;
    q.pause(Some("steam:1"));
    assert_eq!(store.stop_reasons(), [PAUSE]);
    assert_eq!(states(&q), ["steam:1:waiting:paused"]);
    ctx.close().await;
}

#[tokio::test]
async fn keeps_paused_across_a_restart_a_stopped_download_stays_paused_waiting_a_held_store_one_is_watched_again(
) {
    let ctx = Ctx::new();
    let (first, _store, _rom, _asked) = setup(&ctx);
    first.begin().await;
    first.add(item("steam:1")).await;
    first.add(rom_item("remote:h:rom:a")).await;
    first.add(item("steam:2")).await;
    first.pause(Some("steam:1"));
    first.pause(Some("remote:h:rom:a"));
    first.dispose().await;
    let saved = ctx.saved().await;
    let paused: Vec<bool> = saved["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.get("paused").and_then(Value::as_bool).unwrap_or(false))
        .collect();
    assert_eq!(paused, [true, true, false]);

    let (second, store2, rom2, asked2) = setup(&ctx);
    second.begin().await;
    assert_eq!(store2.started(), [pair("steam:1", true)]);
    // Asked how it pauses as a resumed entry (the store page does not open again).
    assert_eq!(*asked2.lock(), [pair("steam:1", true)]);
    assert_eq!(
        states(&second),
        [
            "steam:1:active:paused",
            "remote:h:rom:a:waiting:paused",
            "steam:2:waiting"
        ]
    );
    store2.finish("steam:1", None);
    tick().await;
    assert_eq!(
        states(&second),
        ["steam:2:active", "remote:h:rom:a:waiting:paused"]
    );
    assert!(rom2.started().is_empty());
    ctx.close().await;
}

#[tokio::test]
async fn a_saved_active_rom_download_that_is_paused_stays_paused_and_an_entry_without_the_flag_is_not_paused(
) {
    let ctx = Ctx::new();
    let mut rom_entry = stored(
        &rom_item("remote:h:rom:a"),
        "active",
        "2026-01-01T00:00:00.000Z",
    );
    rom_entry["paused"] = json!(true);
    let mut junk = stored(&item("steam:2"), "waiting", "x");
    junk["paused"] = json!("yes");
    ctx.write(json!([
        rom_entry,
        stored(&item("steam:1"), "waiting", "2026-01-01T00:00:00.000Z"),
        junk,
    ]))
    .await;
    let (q, store, rom, _asked) = setup(&ctx);
    q.begin().await;
    assert!(rom.started().is_empty());
    assert_eq!(store.started_ids(), ["steam:1"]);
    // A junk flag drops only that entry.
    assert_eq!(
        states(&q),
        ["steam:1:active", "remote:h:rom:a:waiting:paused"]
    );
    ctx.close().await;
}

#[tokio::test]
async fn ignores_unknown_games_and_does_nothing_after_dispose() {
    let ctx = Ctx::new();
    let (q, _store, _rom, _asked) = setup(&ctx);
    q.begin().await;
    q.add(item("steam:1")).await;
    let before = ctx.emitted_len();
    q.pause(Some("steam:nope"));
    q.resume(Some("steam:nope"));
    q.resume(Some("steam:1"));
    assert_eq!(ctx.emitted_len(), before);
    q.dispose().await;
    q.pause(None);
    assert_eq!(q.list()[0].paused, None);
    ctx.close().await;
}

// Not in queue.test.ts: what a JavaScript promise gives for free.

#[tokio::test]
async fn a_start_goes_on_when_its_caller_stops_waiting_for_the_answer_of_add() {
    let ctx = Ctx::new();
    let q = ctx.make_queue();
    let store = fake_runner();
    q.register(InstallQueueEntryKind::Store, store.clone());
    q.begin().await;
    store.hold("steam:1");
    let first = adding(&q, item("steam:1"));
    tick().await;
    q.add(item("steam:2")).await;
    // The screen that asked is gone: its call is dropped in the middle of the start.
    first.abort();
    assert!(first.await.is_err());
    store.release("steam:1");
    tick().await;
    assert_eq!(store.runs().len(), 1);
    assert_eq!(ids(&q), ["steam:1:active", "steam:2:waiting"]);
    // The line still moves on when the download ends.
    store.finish("steam:1", None);
    tick().await;
    assert_eq!(ids(&q), ["steam:2:active"]);
    ctx.close().await;
}
