// Background install tracker (docs/ARCHITECTURE.md §4.8 "InstallService and the tracker"): one watch per game, the
// session-tracker skeleton (a one-shot timer re-armed after every tick, never an interval). A store probe runs every
// 2 s (measured stores) or 10 s (state-only stores); every 10 s the watch also runs the installed scan of that single
// source, and `done` always comes from the library saying `installed: true`. A suspend (the host's power monitor)
// pauses every watch without crediting the gap to the timeouts.
//
// When a watch gives up: a plain watch ends `failed` after thirty minutes without any observable change. A watch the
// install queue holds (`hold_when_stalled`) is never ended by a timer once the store was asked: the store may be
// downloading where PlayOut cannot see it, and ending the watch would start a second download next to it. It ends
// only when the confirming scan says installed, when the store's own data says cancelled, or when the user removes
// the game from the queue. One exception (`expect_store_start`): a fresh hand-off to a store whose probe reliably
// sees a fresh install start (Steam, GOG, Battle.net, Epic) ends `failed` when the store's data never showed the
// install within `unconfirmed_ms` (the user did not confirm it there; the queue moves on). Thirty minutes without a
// change only change a held watch's message: "it may be paused there" once the store showed the install, else
// "PlayOut cannot see <Store>'s progress" (no probe, a resumed watch, or a store whose probe cannot be relied on).
// The last resort (`held_timeout_ms`, a day): a held watch with no observable change at all for that long ends
// `failed` so the one-at-a-time queue is not blocked for ever by an install the store cancelled where PlayOut could
// not see it. Any change the probe sees (bytes, a state line) starts the day again, so a slow download that still
// moves is never ended; the store's own download, if there is one, is not touched (only the watch ends).
//
// PORT-NOTE: the tracker's state sits behind one lock that is never held while a probe, a scan, an event listener or
// an end listener runs: what a step decides to log, emit or call is collected and done once the lock is released.

use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, InstallProgress, InstallState, PlayOutEvent, SourceId, StoreSourceId,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::events::EventBus;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::main_process::{catch_panic, catch_panic_async};

/// What one probe of the store's own install data found out; `None` (of the probe) when it found nothing yet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeResult {
    /// Never `Done` or `Failed`: those come from the tracker itself.
    pub state: Option<InstallState>,
    /// 0-100 when measurable.
    pub percent: Option<f64>,
    pub bytes_done: Option<i64>,
    pub bytes_total: Option<i64>,
    /// User-facing override of the default line for the state ('Paused in Steam').
    pub message: Option<String>,
    /// The store's own data says the install finished: the confirming scan runs right away.
    pub complete: Option<bool>,
    /// The store's own data says the install was cancelled or its manifest removed.
    pub cancelled: Option<bool>,
    /// The store's own data says the install is still in flight: the confirming scan's `installed: true` does not
    /// end the watch while this is set (Steam marks a manifest FullyInstalled before the download finished).
    pub in_flight: Option<bool>,
    /// Opaque fingerprint of what was seen; a change resets the no-change timeout.
    pub fingerprint: String,
}

/// TS `() => Promise<ProbeResult | null>`. A probe that fails (TS: throws; here: panics) is logged and tried again
/// next time.
pub type InstallProbe = Arc<dyn Fn() -> BoxFuture<'static, Option<ProbeResult>> + Send + Sync>;

/// All in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackerTiming {
    /// Probe interval for measured stores (Steam ACF, GOG log, Battle.net product.db, EA log).
    pub probe_ms: i64,
    /// Probe interval for state-only stores (Epic, Xbox, Ubisoft).
    pub state_only_probe_ms: i64,
    /// Confirming installed-scan interval.
    pub scan_ms: i64,
    /// No observable change for this long ends the watch as failed (a held watch only says so:
    /// `hold_when_stalled`).
    pub timeout_ms: i64,
    /// A held `expect_store_start` watch whose store never showed the install for this long ends as failed.
    pub unconfirmed_ms: i64,
    /// A held watch with no observable change for this long ends as failed and releases the install queue (far
    /// longer than `timeout_ms`, which only changes a held watch's message).
    pub held_timeout_ms: i64,
    /// Minimum gap between two progress events of one game (state changes are never delayed).
    pub emit_min_ms: i64,
}

pub const DEFAULT_TRACKER_TIMING: TrackerTiming = TrackerTiming {
    probe_ms: 2_000,
    state_only_probe_ms: 10_000,
    scan_ms: 10_000,
    timeout_ms: 30 * 60_000,
    unconfirmed_ms: 10 * 60_000,
    held_timeout_ms: 24 * 60 * 60_000,
    emit_min_ms: 1_000,
};

impl Default for TrackerTiming {
    fn default() -> Self {
        DEFAULT_TRACKER_TIMING
    }
}

/// TS `Partial<TrackerTiming>`: the values given replace the defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PartialTrackerTiming {
    pub probe_ms: Option<i64>,
    pub state_only_probe_ms: Option<i64>,
    pub scan_ms: Option<i64>,
    pub timeout_ms: Option<i64>,
    pub unconfirmed_ms: Option<i64>,
    pub held_timeout_ms: Option<i64>,
    pub emit_min_ms: Option<i64>,
}

impl PartialTrackerTiming {
    /// `{ ...base, ...self }`.
    pub fn over(&self, base: TrackerTiming) -> TrackerTiming {
        TrackerTiming {
            probe_ms: self.probe_ms.unwrap_or(base.probe_ms),
            state_only_probe_ms: self.state_only_probe_ms.unwrap_or(base.state_only_probe_ms),
            scan_ms: self.scan_ms.unwrap_or(base.scan_ms),
            timeout_ms: self.timeout_ms.unwrap_or(base.timeout_ms),
            unconfirmed_ms: self.unconfirmed_ms.unwrap_or(base.unconfirmed_ms),
            held_timeout_ms: self.held_timeout_ms.unwrap_or(base.held_timeout_ms),
            emit_min_ms: self.emit_min_ms.unwrap_or(base.emit_min_ms),
        }
    }
}

impl From<TrackerTiming> for PartialTrackerTiming {
    fn from(timing: TrackerTiming) -> Self {
        PartialTrackerTiming {
            probe_ms: Some(timing.probe_ms),
            state_only_probe_ms: Some(timing.state_only_probe_ms),
            scan_ms: Some(timing.scan_ms),
            timeout_ms: Some(timing.timeout_ms),
            unconfirmed_ms: Some(timing.unconfirmed_ms),
            held_timeout_ms: Some(timing.held_timeout_ms),
            emit_min_ms: Some(timing.emit_min_ms),
        }
    }
}

/// TS `TrackerDeps.library` (`{ getGame(id) }`): the part of the library the tracker reads.
pub trait TrackerLibrary: Send + Sync {
    fn get_game(&self, id: &str) -> Option<Game>;
}

/// Why the tracker runs a scan: always to confirm an install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrackerScanReason {
    #[serde(rename = "confirm")]
    Confirm,
}

/// The options of the tracker's scans (TS `{ reason: 'confirm' }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerScanOptions {
    pub reason: TrackerScanReason,
}

/// TS `TrackerDeps.scan` (`{ run(ids, options) }`): the confirming scans run as `reason: 'confirm'` (cached client
/// detection, no progress events, no import).
#[async_trait]
pub trait TrackerScan: Send + Sync {
    async fn run(&self, ids: &[SourceId], options: TrackerScanOptions) -> anyhow::Result<()>;
}

/// The clock: epoch milliseconds.
pub type TrackerNow = Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct TrackerDeps {
    pub library: Arc<dyn TrackerLibrary>,
    pub scan: Arc<dyn TrackerScan>,
    pub events: EventBus,
    pub log: Logger,
    pub timing: Option<PartialTrackerTiming>,
    pub now: Option<TrackerNow>,
}

/// Called once when a watch ends.
pub type WatchEndListener = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct WatchOptions {
    pub game: Game,
    pub source: StoreSourceId,
    /// Store name for the messages ('Steam').
    pub store_name: String,
    /// The `starting` line ('Confirm the install in Steam').
    pub confirm_message: String,
    pub probe: Option<InstallProbe>,
    /// True for stores whose probe gives numbers (2 s cadence).
    pub measured: bool,
    /// Confirming-scan interval for this watch when the store's scan is expensive (PowerShell); default `scan_ms`.
    pub scan_ms: Option<i64>,
    /// The install queue holds this watch: the stall timeout does not end it (a stall only changes its message); it
    /// ends when installed, cancelled in the store, or cancelled by the user. The exceptions are
    /// `expect_store_start` and the last resort, `TrackerTiming::held_timeout_ms` without any observable change.
    pub hold_when_stalled: Option<bool>,
    /// With `hold_when_stalled` and a probe: the probe reliably sees a fresh install of this game start, so the
    /// store not showing the install within `unconfirmed_ms` means the user did not confirm it there, and the watch
    /// ends `failed`. Only for a fresh hand-off (never a resumed watch) of a store in STORE_START_VISIBLE_SOURCES
    /// (installs/mod.rs).
    pub expect_store_start: Option<bool>,
    /// The watch ended (done, failed or cancelled): the install queue starts the next game. Not called by
    /// `dispose`, so a quitting PlayOut keeps the game at the front of the queue. Also called for a start that found
    /// the game watched already (that watch ending).
    pub on_end: Option<WatchEndListener>,
}

/// What `start` gives back: the current progress, and whether this call made the watch it can cancel.
#[derive(Clone)]
pub struct WatchHandle {
    pub progress: InstallProgress,
    /// False when the game was watched already: the existing watch is kept and `cancel` does nothing.
    pub created: bool,
    /// The watch this call made: the tracker, the game and the watch's own number.
    target: Option<(Weak<Inner>, String, u64)>,
}

impl WatchHandle {
    /// End exactly the watch this call made (silently, like `cancel`), never a later watch of the same game.
    pub fn cancel(&self) -> bool {
        let Some((inner, game_id, id)) = &self.target else {
            return false;
        };
        let Some(inner) = inner.upgrade() else {
            return false;
        };
        inner.cancel_watch(game_id, Some(*id))
    }
}

impl std::fmt::Debug for WatchHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchHandle")
            .field("progress", &self.progress)
            .field("created", &self.created)
            .finish()
    }
}

struct Watch {
    /// This watch's own number: a later watch of the same game has another.
    id: u64,
    options: WatchOptions,
    /// Called once when the watch ends or is cancelled: its own on_end and those of starts that found it.
    listeners: Vec<WatchEndListener>,
    progress: InstallProgress,
    /// Cancels the pending timer (TS `clearTimeout`); a tick that already runs is not touched.
    timer: Option<CancellationToken>,
    /// When the watch started (moved on by a suspend, like the other clocks).
    started_at_ms: i64,
    /// The store's data showed the install (a state beyond `starting`) at least once.
    confirmed: bool,
    /// The last probe gave its own message ('Paused in Steam'), which wins over the stall line.
    store_message: bool,
    /// This stall was logged (once per stall).
    stall_logged: bool,
    last_change_at: i64,
    last_scan_at: i64,
    last_emit_at: i64,
    last_emitted_state: Option<InstallState>,
    fingerprint: Option<String>,
    /// The last probe said the install is still in flight (ProbeResult.in_flight).
    in_flight: bool,
    scan_due: bool,
    ticking: bool,
}

impl Watch {
    fn clear_timer(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.cancel();
        }
    }
}

pub fn timeout_message(store_name: &str) -> String {
    t_main(
        "mainInstalls.timeout",
        Some(&translate_vars! { "store" => store_name }),
    )
}

/// A held watch whose store never showed the install: it ends `failed`, and the queue moves on.
pub fn unconfirmed_message(store_name: &str) -> String {
    t_main(
        "mainInstalls.unconfirmed",
        Some(&translate_vars! { "store" => store_name }),
    )
}

/// A held watch PlayOut cannot follow (no probe, or a probe that never showed the install), with no change for the
/// timeout: it goes on, only its message says so.
pub fn blind_message(store_name: &str) -> String {
    t_main(
        "mainInstalls.blind",
        Some(&translate_vars! { "store" => store_name }),
    )
}

/// `Math.max(1, Math.round(ms / unit))` for a duration.
fn rounded_units(ms: i64, unit: f64) -> i64 {
    let rounded = (ms as f64 / unit + 0.5).floor();
    if rounded.is_nan() {
        return 1;
    }
    (rounded as i64).max(1)
}

/// A held watch the store showed, with no change for the timeout: it goes on, only its message says so. The progress
/// also carries `stalled: true`, which is what the UI goes by (state/installs install_stalled), so this line can be
/// in any language.
pub fn stalled_message(store_name: &str, timeout_ms: i64) -> String {
    let minutes = rounded_units(timeout_ms, 60_000.0);
    t_main(
        "mainInstalls.stalled",
        Some(&translate_vars! { "store" => store_name, "count" => minutes }),
    )
}

/// A held watch with no observable change for `held_timeout_ms`: it ends `failed`, and the queue moves on.
pub fn held_timeout_message(store_name: &str, held_timeout_ms: i64) -> String {
    let hours = rounded_units(held_timeout_ms, 3_600_000.0);
    t_main(
        "mainInstalls.heldTimeout",
        Some(&translate_vars! { "store" => store_name, "count" => hours }),
    )
}

pub fn cancelled_message(store_name: &str) -> String {
    t_main(
        "mainInstalls.cancelled",
        Some(&translate_vars! { "store" => store_name }),
    )
}

fn default_message(state: InstallState, store_name: &str, confirm_message: &str) -> String {
    match state {
        InstallState::Starting => confirm_message.to_string(),
        InstallState::Queued => t_main(
            "mainInstalls.queuedIn",
            Some(&translate_vars! { "store" => store_name }),
        ),
        InstallState::Done => t_main("mainInstalls.installed", None),
        InstallState::Failed => timeout_message(store_name),
        _ => t_main(
            "mainInstalls.installingThrough",
            Some(&translate_vars! { "store" => store_name }),
        ),
    }
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `JSON.stringify(progress)`: what `apply` compares to tell whether anything changed.
fn progress_json(progress: &InstallProgress) -> String {
    serde_json::to_string(progress).unwrap_or_default()
}

/// `Math.max(0, Math.min(100, Math.round(percent)))` (NaN stays NaN).
fn rounded_percent(percent: f64) -> f64 {
    if percent.is_nan() {
        return f64::NAN;
    }
    (percent + 0.5).floor().clamp(0.0, 100.0)
}

/// What a panic carried, as text (the `err.message` of the TS `catch`).
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// What a step decided to do once the lock is released, in order.
enum Effect {
    Emit(InstallProgress),
    Info(String),
    /// The watch ended: its listeners are called, each once.
    Ended {
        title: String,
        listeners: Vec<WatchEndListener>,
    },
}

#[derive(Default)]
struct State {
    /// By game id, in the order the watches started.
    watches: IndexMap<String, Watch>,
    paused: bool,
    paused_at: i64,
    disposed: bool,
    next_id: u64,
}

impl State {
    /// The watch `id` of the game, while it is still the game's watch (TS `!w.ended`).
    fn watch_mut(&mut self, game_id: &str, id: u64) -> Option<&mut Watch> {
        self.watches.get_mut(game_id).filter(|w| w.id == id)
    }
}

struct Inner {
    library: Arc<dyn TrackerLibrary>,
    scan: Arc<dyn TrackerScan>,
    events: EventBus,
    log: Logger,
    timing: TrackerTiming,
    now: TrackerNow,
    /// The runtime the tracker was made on, for a timer armed from a thread that has none (the host tells of a resume
    /// on its own thread).
    runtime: Option<tokio::runtime::Handle>,
    state: Mutex<State>,
}

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    fn run_effects(&self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Emit(progress) => self.events.emit(PlayOutEvent::InstallProgress(progress)),
                Effect::Info(line) => self.log.info(line),
                Effect::Ended { title, listeners } => {
                    for listener in listeners {
                        if let Err(panic) = catch_panic(|| listener()) {
                            self.log.warn(format!(
                                "{title}: install end listener failed: {}",
                                panic_text(panic.as_ref())
                            ));
                        }
                    }
                }
            }
        }
    }

    fn emit(&self, w: &mut Watch, force: bool, effects: &mut Vec<Effect>) {
        let t = self.now();
        let state_changed = Some(w.progress.state) != w.last_emitted_state;
        if !force && !state_changed && t - w.last_emit_at < self.timing.emit_min_ms {
            return;
        }
        w.last_emit_at = t;
        w.last_emitted_state = Some(w.progress.state);
        effects.push(Effect::Emit(w.progress.clone()));
    }

    /// Arm the watch's timer: one tick after the probe interval.
    fn arm(self: &Arc<Self>, state: &mut State, game_id: &str, id: u64) {
        if state.paused || state.disposed {
            return;
        }
        let Some(w) = state.watch_mut(game_id, id) else {
            return;
        };
        w.clear_timer();
        // PORT-NOTE: the timer is a task, so it needs a runtime; without one the watch simply never ticks.
        let Some(runtime) = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone())
        else {
            return;
        };
        let timer = CancellationToken::new();
        w.timer = Some(timer.clone());
        let ms = if w.options.measured {
            self.timing.probe_ms
        } else {
            self.timing.state_only_probe_ms
        };
        let delay = Duration::from_millis(ms.max(0) as u64);
        // The timer does not keep the tracker alive.
        let weak = Arc::downgrade(self);
        let game_id = game_id.to_string();
        runtime.spawn(async move {
            tokio::select! {
                biased;
                _ = timer.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            if let Some(inner) = weak.upgrade() {
                inner.tick(&game_id, id).await;
            }
        });
    }

    /// End the watch `id` of the game with a final event.
    fn end(
        &self,
        state: &mut State,
        game_id: &str,
        id: u64,
        end_state: InstallState,
        message: String,
        effects: &mut Vec<Effect>,
    ) {
        if state.watch_mut(game_id, id).is_none() {
            return;
        }
        let Some(mut w) = state.watches.shift_remove(game_id) else {
            return;
        };
        w.clear_timer();
        // An ended install is no longer stalled, whatever its last line said.
        w.progress.stalled = None;
        w.progress.state = end_state;
        w.progress.message = Some(message.clone());
        w.progress.updated_at = iso(self.now());
        if end_state == InstallState::Done {
            w.progress.percent = Some(100.0);
        }
        effects.push(Effect::Info(format!(
            "{}: install tracking ended ({}: {message})",
            w.options.game.title,
            end_state.as_str()
        )));
        self.emit(&mut w, true, effects);
        effects.push(Effect::Ended {
            title: w.options.game.title.clone(),
            listeners: std::mem::take(&mut w.listeners),
        });
    }

    /// End a watch silently: the game's watch `id`, or whichever watch the game has (`None`).
    fn cancel_watch(&self, game_id: &str, id: Option<u64>) -> bool {
        let mut effects = Vec::new();
        let cancelled = {
            let mut state = self.state.lock();
            let found = state
                .watches
                .get(game_id)
                .is_some_and(|w| id.is_none_or(|id| w.id == id));
            let removed = if found {
                state.watches.shift_remove(game_id)
            } else {
                None
            };
            match removed {
                Some(mut w) => {
                    w.clear_timer();
                    effects.push(Effect::Info(format!(
                        "{}: install tracking cancelled",
                        w.options.game.title
                    )));
                    effects.push(Effect::Ended {
                        title: w.options.game.title.clone(),
                        listeners: std::mem::take(&mut w.listeners),
                    });
                    true
                }
                None => false,
            }
        };
        self.run_effects(effects);
        cancelled
    }

    /// No observable change for the timeout.
    fn stalled(&self, w: &Watch) -> bool {
        self.now() - w.last_change_at >= self.timing.timeout_ms
    }

    /// A held watch, stalled: its line says so until something changes.
    fn holds_stalled(&self, w: &Watch) -> bool {
        w.options.hold_when_stalled == Some(true) && self.stalled(w)
    }

    /// Whether a stalled held watch is paused in the store (it showed the install) rather than PlayOut being blind.
    fn paused_in_store(&self, w: &Watch) -> bool {
        w.options.probe.is_some() && w.confirmed
    }

    /// The line of a stalled held watch: paused in the store when it showed the install, else PlayOut is blind.
    fn held_stall_text(&self, w: &Watch) -> String {
        if self.paused_in_store(w) {
            stalled_message(&w.options.store_name, self.timing.timeout_ms)
        } else {
            blind_message(&w.options.store_name)
        }
    }

    fn apply(&self, w: &mut Watch, r: &ProbeResult) -> bool {
        let before = progress_json(&w.progress);
        let current = w.progress.state;
        let state = r.state.unwrap_or(
            if r.percent.is_some() && current == InstallState::Starting {
                InstallState::Downloading
            } else {
                current
            },
        );
        if state != InstallState::Starting {
            w.confirmed = true;
        }
        let mut next = w.progress.clone();
        next.state = state;
        next.message = Some(match &r.message {
            Some(message) => message.clone(),
            None if self.holds_stalled(w) => self.held_stall_text(w),
            None => default_message(state, &w.options.store_name, &w.options.confirm_message),
        });
        // The flag the UI reads, set exactly when the line above is stalled_message's.
        // JS `!r.message`: an empty message is none here.
        let own_message = r.message.as_deref().is_some_and(|m| !m.is_empty());
        next.stalled =
            (!own_message && self.holds_stalled(w) && self.paused_in_store(w)).then_some(true);
        next.percent = r.percent.map(rounded_percent);
        next.bytes_done = r.bytes_done;
        next.bytes_total = r.bytes_total;
        let changed = progress_json(&next) != before;
        if changed {
            next.updated_at = iso(self.now());
        }
        w.progress = next;
        changed
    }

    /// The end of a tick: what a watch that neither finished nor was cancelled does about a stall. `Some`: the watch
    /// ends `failed` with this message.
    fn check_stall(
        &self,
        w: &mut Watch,
        changed: &mut bool,
        effects: &mut Vec<Effect>,
    ) -> Option<String> {
        if w.options.hold_when_stalled == Some(true) {
            // A fresh hand-off the store reliably shows never showed up there: the user did not confirm it in the
            // store.
            if w.options.expect_store_start == Some(true)
                && w.options.probe.is_some()
                && !w.confirmed
                && self.now() - w.started_at_ms >= self.timing.unconfirmed_ms
            {
                return Some(unconfirmed_message(&w.options.store_name));
            }
            // The last resort: nothing observable changed for a day (the store cancelled it where PlayOut cannot
            // see that, or never started it). The queue must not wait for ever; a download that still moves never
            // gets here.
            if self.now() - w.last_change_at >= self.timing.held_timeout_ms {
                return Some(held_timeout_message(
                    &w.options.store_name,
                    self.timing.held_timeout_ms,
                ));
            }
            // No change for the timeout (paused or queued there, or the store downloads where PlayOut cannot see
            // it): the watch goes on, the line says so.
            if self.holds_stalled(w) {
                let text = self.held_stall_text(w);
                if !w.store_message && w.progress.message.as_deref() != Some(text.as_str()) {
                    w.progress.message = Some(text.clone());
                    if self.paused_in_store(w) {
                        w.progress.stalled = Some(true);
                    }
                    w.progress.updated_at = iso(self.now());
                    *changed = true;
                }
                if !w.stall_logged {
                    w.stall_logged = true;
                    effects.push(Effect::Info(format!("{}: {text}", w.options.game.title)));
                    // Not throttled away: nothing else changes during a stall, so a dropped event would never be
                    // followed.
                    self.emit(w, true, effects);
                    *changed = false;
                }
            } else {
                w.stall_logged = false;
            }
        } else if self.stalled(w) {
            return Some(timeout_message(&w.options.store_name));
        }
        None
    }

    async fn tick(self: &Arc<Self>, game_id: &str, id: u64) {
        let (probe, title) = {
            let mut state = self.state.lock();
            if state.paused || state.disposed {
                return;
            }
            let Some(w) = state.watch_mut(game_id, id) else {
                return;
            };
            if w.ticking {
                return;
            }
            w.ticking = true;
            (w.options.probe.clone(), w.options.game.title.clone())
        };
        self.tick_steps(game_id, id, probe, &title).await;
        // TS `finally`.
        let mut state = self.state.lock();
        if let Some(w) = state.watch_mut(game_id, id) {
            w.ticking = false;
        }
        self.arm(&mut state, game_id, id);
    }

    /// The probe's part of a tick. True when the watch is over (ended here, or gone meanwhile).
    fn after_probe(
        &self,
        game_id: &str,
        id: u64,
        result: Option<ProbeResult>,
        changed: &mut bool,
    ) -> bool {
        let mut effects = Vec::new();
        let over = {
            let mut state = self.state.lock();
            let Some(w) = state.watch_mut(game_id, id) else {
                return true;
            };
            let mut cancelled = None;
            if let Some(result) = &result {
                w.store_message = result.message.is_some();
                if result.cancelled == Some(true) {
                    cancelled = Some(cancelled_message(&w.options.store_name));
                } else {
                    if Some(&result.fingerprint) != w.fingerprint.as_ref() {
                        w.fingerprint = Some(result.fingerprint.clone());
                        w.last_change_at = self.now();
                    }
                    w.in_flight = result.in_flight == Some(true);
                    if result.complete == Some(true) {
                        w.scan_due = true;
                    }
                    *changed = self.apply(w, result) || *changed;
                }
            }
            match cancelled {
                Some(message) => {
                    self.end(
                        &mut state,
                        game_id,
                        id,
                        InstallState::Failed,
                        message,
                        &mut effects,
                    );
                    true
                }
                None => false,
            }
        };
        self.run_effects(effects);
        over
    }

    /// Whether the confirming scan is due now; it is then marked as run. `None`: the watch is gone.
    fn scan_due(&self, game_id: &str, id: u64) -> Option<Option<SourceId>> {
        let t = self.now();
        let mut state = self.state.lock();
        let w = state.watch_mut(game_id, id)?;
        let scan_ms = w.options.scan_ms.unwrap_or(self.timing.scan_ms);
        if w.scan_due || t - w.last_scan_at >= scan_ms {
            w.scan_due = false;
            w.last_scan_at = t;
            Some(Some(SourceId::from(w.options.source)))
        } else {
            Some(None)
        }
    }

    /// What the confirming scan found. True when the watch is over (ended as done here, or gone meanwhile).
    fn after_scan(&self, game_id: &str, id: u64) -> bool {
        if self.state.lock().watch_mut(game_id, id).is_none() {
            return true;
        }
        // Read outside the lock: the library is not the tracker's.
        let installed = self.library.get_game(game_id).is_some_and(|g| g.installed);
        let mut effects = Vec::new();
        let over = {
            let mut state = self.state.lock();
            let Some(w) = state.watch_mut(game_id, id) else {
                return true;
            };
            // The probe's word wins over the scan while the store still reports the install in flight.
            if installed && !w.in_flight {
                let message = t_main(
                    "mainInstalls.isInstalled",
                    Some(&translate_vars! { "title" => &w.options.game.title }),
                );
                self.end(
                    &mut state,
                    game_id,
                    id,
                    InstallState::Done,
                    message,
                    &mut effects,
                );
                true
            } else {
                false
            }
        };
        self.run_effects(effects);
        over
    }

    /// The last part of a tick: the stall rules, then the progress event when something changed.
    fn after_checks(&self, game_id: &str, id: u64, mut changed: bool) {
        let mut effects = Vec::new();
        {
            let mut state = self.state.lock();
            let Some(w) = state.watch_mut(game_id, id) else {
                return;
            };
            match self.check_stall(w, &mut changed, &mut effects) {
                Some(message) => self.end(
                    &mut state,
                    game_id,
                    id,
                    InstallState::Failed,
                    message,
                    &mut effects,
                ),
                None => {
                    if changed {
                        if let Some(w) = state.watch_mut(game_id, id) {
                            self.emit(w, false, &mut effects);
                        }
                    }
                }
            }
        }
        self.run_effects(effects);
    }

    async fn tick_steps(
        self: &Arc<Self>,
        game_id: &str,
        id: u64,
        probe: Option<InstallProbe>,
        title: &str,
    ) {
        let mut changed = false;
        if let Some(probe) = probe {
            // TS `try { result = await w.probe() } catch`: a probe that panics, when called or while it runs.
            let outcome = catch_panic_async(async move { probe().await }).await;
            let result = match outcome {
                Ok(result) => result,
                Err(panic) => {
                    self.log.warn(format!(
                        "{title}: install probe failed: {}",
                        panic_text(panic.as_ref())
                    ));
                    None
                }
            };
            if self.after_probe(game_id, id, result, &mut changed) {
                return;
            }
        }

        let Some(scan_source) = self.scan_due(game_id, id) else {
            return;
        };
        if let Some(source) = scan_source {
            let options = TrackerScanOptions {
                reason: TrackerScanReason::Confirm,
            };
            // A scan that panics is a failed scan as well: the watch must go on and be armed again.
            let failed = match catch_panic_async(self.scan.run(&[source], options)).await {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(err.to_string()),
                Err(panic) => Some(panic_text(panic.as_ref())),
            };
            if let Some(err) = failed {
                self.log
                    .warn(format!("{title}: confirming scan failed: {err}"));
            }
            if self.after_scan(game_id, id) {
                return;
            }
        }

        self.after_checks(game_id, id, changed);
    }
}

/// The tracker (TS `InstallTracker`, made by [`create_install_tracker`]). Cloning gives another handle on the same
/// tracker.
#[derive(Clone)]
pub struct InstallTracker {
    inner: Arc<Inner>,
}

impl InstallTracker {
    /// Start watching a game; an already tracked game keeps its watch (`created: false`).
    pub fn start(&self, options: WatchOptions) -> WatchHandle {
        let inner = &self.inner;
        let mut effects = Vec::new();
        let handle = {
            let mut state = inner.state.lock();
            let game_id = options.game.id.clone();
            if let Some(existing) = state.watches.get_mut(&game_id) {
                if let Some(on_end) = options.on_end {
                    existing.listeners.push(on_end);
                }
                return WatchHandle {
                    progress: existing.progress.clone(),
                    created: false,
                    target: None,
                };
            }
            let t = inner.now();
            let started_at = iso(t);
            state.next_id += 1;
            let id = state.next_id;
            let mut w = Watch {
                id,
                listeners: options.on_end.clone().into_iter().collect(),
                progress: InstallProgress {
                    game_id: game_id.clone(),
                    source: options.source,
                    state: InstallState::Starting,
                    percent: None,
                    bytes_done: None,
                    bytes_total: None,
                    message: Some(options.confirm_message.clone()),
                    stalled: None,
                    started_at: started_at.clone(),
                    updated_at: started_at,
                },
                options,
                timer: None,
                started_at_ms: t,
                confirmed: false,
                store_message: false,
                stall_logged: false,
                last_change_at: t,
                last_scan_at: t,
                last_emit_at: 0,
                last_emitted_state: None,
                fingerprint: None,
                in_flight: false,
                scan_due: false,
                ticking: false,
            };
            effects.push(Effect::Info(format!(
                "{}: tracking the {} install ({}{})",
                w.options.game.title,
                w.options.store_name,
                if w.options.measured {
                    "measured"
                } else {
                    "state-only"
                },
                if w.options.probe.is_some() {
                    ""
                } else {
                    ", scan only"
                }
            )));
            inner.emit(&mut w, true, &mut effects);
            let progress = w.progress.clone();
            state.watches.insert(game_id.clone(), w);
            inner.arm(&mut state, &game_id, id);
            WatchHandle {
                progress,
                created: true,
                target: Some((Arc::downgrade(inner), game_id, id)),
            }
        };
        inner.run_effects(effects);
        handle
    }

    /// End a watch silently (no final event). False when the game was not tracked.
    pub fn cancel(&self, game_id: &str) -> bool {
        self.inner.cancel_watch(game_id, None)
    }

    pub fn has(&self, game_id: &str) -> bool {
        self.inner.state.lock().watches.contains_key(game_id)
    }

    pub fn list(&self) -> Vec<InstallProgress> {
        let state = self.inner.state.lock();
        state.watches.values().map(|w| w.progress.clone()).collect()
    }

    pub fn pause(&self) {
        let mut state = self.inner.state.lock();
        if state.paused {
            return;
        }
        state.paused = true;
        state.paused_at = self.inner.now();
        for w in state.watches.values_mut() {
            w.clear_timer();
        }
    }

    pub fn resume(&self) {
        let mut state = self.inner.state.lock();
        if !state.paused {
            return;
        }
        state.paused = false;
        let gap = (self.inner.now() - state.paused_at).max(0);
        let watches: Vec<(String, u64)> = state
            .watches
            .iter_mut()
            .map(|(game_id, w)| {
                w.started_at_ms += gap;
                w.last_change_at += gap;
                w.last_scan_at += gap;
                (game_id.clone(), w.id)
            })
            .collect();
        for (game_id, id) in watches {
            self.inner.arm(&mut state, &game_id, id);
        }
    }

    pub fn dispose(&self) {
        let mut state = self.inner.state.lock();
        state.disposed = true;
        for w in state.watches.values_mut() {
            w.clear_timer();
        }
        state.watches.clear();
    }
}

pub fn create_install_tracker(deps: TrackerDeps) -> InstallTracker {
    let timing = deps.timing.unwrap_or_default().over(DEFAULT_TRACKER_TIMING);
    let now = deps
        .now
        .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
    InstallTracker {
        inner: Arc::new(Inner {
            library: deps.library,
            scan: deps.scan,
            events: deps.events,
            log: deps.log,
            timing,
            now,
            runtime: tokio::runtime::Handle::try_current().ok(),
            state: Mutex::new(State::default()),
        }),
    }
}
