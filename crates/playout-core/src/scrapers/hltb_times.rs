// The Library's H.L.T.B. sort: the HowLongToBeat times of the library's games that have none yet, looked up while the
// user has that sort chosen (the UI asks through the refreshHltbTimes API call when the sort is shown, then every
// 30 minutes), never in the background otherwise. Only times: no text or art is scraped again. A game is asked about
// when it has no time and was never looked up, or HLTB had no match for it over HLTB_MISS_RETRY_MS ago (a recorded
// miss is respected); never a game with times, a host's game, or one whose import is still pending (the import looks
// it up itself). The lookups go through hltb.rs (its one-a-second limiter and its pause after repeated failures).

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use indexmap::IndexSet;
use parking_lot::Mutex;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataHltb, HltbProgress, HltbProgressSource,
};
use tokio::task::JoinHandle;

use super::hltb::HltbTimes;
use crate::convert::god::locale_compare;
use crate::logger::Logger;
use crate::main_process::catch_panic_async;

// The rules live in the shared hltb_time module (the mock API goes by them too).
pub use playout_shared::hltb_time::{has_hltb_times, hltb_times_due};

/// How often the games given times in a run are announced (one `library:changed` for all of them).
pub const HLTB_TIMES_BATCH_MS: u64 = 3_000;
/// 'hltb:progress' at most this often (plus the first and last report of a run).
pub const HLTB_TIMES_PROGRESS_MS: i64 = 500;
/// A run stops after this many failed lookups in a row (HLTB unreachable); the next request tries again.
pub const HLTB_TIMES_MAX_FAILURES: i64 = 5;

/// `applyMetadata`'s update, as far as this module writes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HltbTimesMetadataUpdate {
    pub metadata: Option<GameMetadata>,
}

/// `applyMetadata`'s options, as far as this module sets them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HltbTimesApplyOptions {
    pub overwrite: Option<bool>,
    pub quiet: Option<bool>,
}

/// The part of the library this module uses (`HltbTimesDeps.library`).
pub trait HltbTimesLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    fn apply_metadata(
        &self,
        id: &str,
        update: HltbTimesMetadataUpdate,
        options: HltbTimesApplyOptions,
    );
}

/// What `lookup` answers: times, or None for "no match"; `failed` when HLTB did not answer.
#[derive(Debug, Clone, PartialEq)]
pub struct HltbTimesOutcome {
    pub times: Option<HltbTimes>,
    pub failed: bool,
}

/// What a game is looked up by (`queryOf`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HltbTimesQuery {
    pub title: String,
    pub year: Option<i64>,
    pub consoles: Option<Vec<String>>,
}

/// `lookup(title, year, consoles)`.
pub type HltbTimesLookup = Arc<
    dyn Fn(
            String,
            Option<i64>,
            Option<Vec<String>>,
        ) -> BoxFuture<'static, anyhow::Result<HltbTimesOutcome>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct HltbTimesDeps {
    pub library: Arc<dyn HltbTimesLibrary>,
    /// Settings > Metadata's HowLongToBeat switch, read before every lookup.
    pub enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    /// hltb.rs hltb_lookup_outcome: an answer (times, or None for "no match") or a failure.
    pub lookup: HltbTimesLookup,
    /// hltb.rs hltb_paused: lookups are paused after repeated failures (the run stops).
    pub paused: Arc<dyn Fn() -> bool + Send + Sync>,
    /// What a game is looked up by: its title (the user's override first), release year and console names.
    pub query_of: Arc<dyn Fn(&Game) -> HltbTimesQuery + Send + Sync>,
    /// metadata_service.rs HLTB_MATCH_RULES, recorded with what is written.
    pub match_rules: i64,
    /// A miss is asked about again after this long (metadata_service.rs HLTB_MISS_RETRY_MS).
    pub miss_retry_ms: i64,
    /// Another HLTB pass running (the start-up backfill): a run waits for it, so two passes never interleave.
    pub busy: Option<Arc<dyn Fn() -> Option<BoxFuture<'static, ()>> + Send + Sync>>,
    /// The games given times since the last call (written quietly): announced as one `library:changed`.
    pub on_changed: Arc<dyn Fn(Vec<String>) + Send + Sync>,
    /// 'hltb:progress': games looked at of the run's total; total 0 when the run ends, however it ends.
    pub on_progress: Arc<dyn Fn(HltbProgress) + Send + Sync>,
    pub log: Logger,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub batch_interval_ms: Option<u64>,
    pub progress_interval_ms: Option<i64>,
    pub max_failures: Option<i64>,
}

/// A run of the service: resolves when the run is through (it never fails). Clones are the same run
/// (`Shared::ptr_eq`).
pub type HltbTimesRun = Shared<BoxFuture<'static, ()>>;

struct State {
    changed: IndexSet<String>,
    flush_timer: Option<JoinHandle<()>>,
    /// The run in progress, with the number that tells it from a later one.
    current: Option<(u64, HltbTimesRun)>,
    next_run: u64,
    disposed: bool,
    /// Bumped by stop(): a run started under an older generation stops before its next lookup.
    generation: i64,
    current_generation: i64,
}

struct Inner {
    deps: HltbTimesDeps,
    batch_interval_ms: u64,
    progress_interval_ms: i64,
    max_failures: i64,
    state: Mutex<State>,
}

pub struct HltbTimesService {
    inner: Arc<Inner>,
}

fn time_of(iso: Option<&str>) -> i64 {
    playout_shared::js_date::date_parse_ms(iso.unwrap_or("")).unwrap_or(0)
}

/// `new Date(ms).toISOString()`.
fn to_iso_string(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown error".to_string()
    }
}

impl Inner {
    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => Utc::now().timestamp_millis(),
        }
    }

    fn flush(&self) {
        let ids: Vec<String> = {
            let mut state = self.state.lock();
            if let Some(timer) = state.flush_timer.take() {
                timer.abort();
            }
            if state.changed.is_empty() {
                return;
            }
            state.changed.drain(..).collect()
        };
        (self.deps.on_changed)(ids);
    }

    fn note_changed(self: &Arc<Self>, id: &str) {
        let mut state = self.state.lock();
        state.changed.insert(id.to_string());
        if state.flush_timer.is_some() || state.disposed {
            return;
        }
        let inner = Arc::clone(self);
        let wait = Duration::from_millis(self.batch_interval_ms);
        state.flush_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            // The timer fired: it is no longer one to clear.
            inner.state.lock().flush_timer = None;
            inner.flush();
        }));
    }

    fn due(&self, game: &Game) -> bool {
        hltb_times_due(game, self.now(), self.deps.miss_retry_ms)
    }

    /// The games to look up: most recently played first, then installed ones, then A to Z.
    fn due_games(&self) -> Vec<String> {
        let mut games: Vec<Game> = self
            .deps
            .library
            .games()
            .into_iter()
            .filter(|game| self.due(game))
            .collect();
        // A stable sort, as Array.prototype.sort.
        games.sort_by(|a, b| {
            let played = time_of(b.last_played.as_deref()).cmp(&time_of(a.last_played.as_deref()));
            if played != Ordering::Equal {
                return played;
            }
            let installed = b.installed.cmp(&a.installed);
            if installed != Ordering::Equal {
                return installed;
            }
            locale_compare(&a.title, &b.title)
        });
        games.into_iter().map(|game| game.id).collect()
    }

    fn stopped(&self, gen: i64) -> bool {
        let state = self.state.lock();
        state.disposed || gen != state.generation
    }

    fn disposed(&self) -> bool {
        self.state.lock().disposed
    }

    async fn run(self: &Arc<Self>, gen: i64) {
        let deps = &self.deps;
        let log = &deps.log;
        let other = deps.busy.as_ref().and_then(|busy| busy());
        if let Some(other) = other {
            other.await;
        }
        if self.stopped(gen) || !(deps.enabled)() || (deps.paused)() {
            return;
        }
        let ids = self.due_games();
        if ids.is_empty() {
            return;
        }
        let total = ids.len() as i64;
        log.info(format!(
            "hltb: looking up {} game(s) without times for the H.L.T.B. sort",
            ids.len()
        ));
        let mut last_report: i64 = 0;
        let mut report = |done: i64, title: Option<&str>, force: bool| {
            let at = self.now();
            if !force && at - last_report < self.progress_interval_ms {
                return;
            }
            last_report = at;
            if !self.disposed() {
                (deps.on_progress)(HltbProgress {
                    done: done.min(total),
                    total,
                    current: title.filter(|t| !t.is_empty()).map(str::to_string),
                    source: Some(HltbProgressSource::Sort),
                });
            }
        };
        let mut found: i64 = 0;
        let mut failed_in_row: i64 = 0;
        report(0, None, true);
        // try: whatever stops the lookups, the run's end is reported below.
        let lookups = async {
            for (index, id) in ids.iter().enumerate() {
                if self.stopped(gen) {
                    log.info("hltb: the H.L.T.B. sort is no longer shown; its lookups stop");
                    break;
                }
                if !(deps.enabled)() {
                    break;
                }
                if (deps.paused)() {
                    log.info("hltb: lookups are paused; the H.L.T.B. sort asks again later");
                    break;
                }
                // Given times meanwhile (a refresh, the import), or gone.
                let Some(game) = deps.library.get_game(id).filter(|game| self.due(game)) else {
                    continue;
                };
                let query = (deps.query_of)(&game);
                report(index as i64, Some(&query.title), index == 0);
                let outcome =
                    (deps.lookup)(query.title.clone(), query.year, query.consoles.clone())
                        .await
                        .unwrap_or(HltbTimesOutcome {
                            times: None,
                            failed: true,
                        });
                if self.disposed() {
                    break;
                }
                if outcome.failed {
                    failed_in_row += 1;
                    if failed_in_row >= self.max_failures {
                        log.info(
                            "hltb: lookups are not answering; the H.L.T.B. sort asks again later",
                        );
                        break;
                    }
                    continue;
                }
                failed_in_row = 0;
                let has_times = match deps.library.get_game(id) {
                    None => continue,
                    Some(latest) => has_hltb_times(&latest),
                };
                if has_times {
                    continue;
                }
                let at = to_iso_string(self.now());
                let options = HltbTimesApplyOptions {
                    overwrite: Some(true),
                    quiet: Some(true),
                };
                if let Some(times) = outcome.times {
                    let hltb = GameMetadataHltb {
                        main: times.main,
                        extra: times.extra,
                        completionist: times.completionist,
                        solo: times.solo,
                        combined: times.combined,
                        missed_at: None,
                        rules: Some(deps.match_rules),
                        updated_at: Some(at),
                    };
                    deps.library.apply_metadata(
                        id,
                        HltbTimesMetadataUpdate {
                            metadata: Some(GameMetadata {
                                hltb: Some(hltb),
                                ..GameMetadata::default()
                            }),
                        },
                        options,
                    );
                    self.note_changed(id);
                    found += 1;
                } else {
                    // No match: recorded, so the sort does not ask about it again within HLTB_MISS_RETRY_MS.
                    let hltb = GameMetadataHltb {
                        missed_at: Some(at),
                        rules: Some(deps.match_rules),
                        ..GameMetadataHltb::default()
                    };
                    deps.library.apply_metadata(
                        id,
                        HltbTimesMetadataUpdate {
                            metadata: Some(GameMetadata {
                                hltb: Some(hltb),
                                ..GameMetadata::default()
                            }),
                        },
                        options,
                    );
                }
            }
        };
        let ended = catch_panic_async(lookups).await;
        // finally
        if !self.disposed() {
            (deps.on_progress)(HltbProgress {
                done: 0,
                total: 0,
                current: None,
                source: Some(HltbProgressSource::Sort),
            });
        }
        if let Err(panic) = ended {
            // Logged where the run was started (refresh).
            std::panic::resume_unwind(panic);
        }
        log.info(format!(
            "hltb: {found} of {} game(s) have times for the H.L.T.B. sort",
            ids.len()
        ));
    }
}

/// PORT-NOTE: a run is a spawned task (a JS promise runs whether or not it is awaited), so the service must be used
/// inside a tokio runtime.
pub fn create_hltb_times(deps: HltbTimesDeps) -> HltbTimesService {
    let batch_interval_ms = deps.batch_interval_ms.unwrap_or(HLTB_TIMES_BATCH_MS);
    let progress_interval_ms = deps.progress_interval_ms.unwrap_or(HLTB_TIMES_PROGRESS_MS);
    let max_failures = deps.max_failures.unwrap_or(HLTB_TIMES_MAX_FAILURES).max(1);
    HltbTimesService {
        inner: Arc::new(Inner {
            deps,
            batch_interval_ms,
            progress_interval_ms,
            max_failures,
            state: Mutex::new(State {
                changed: IndexSet::new(),
                flush_timer: None,
                current: None,
                next_run: 0,
                disposed: false,
                generation: 0,
                current_generation: -1,
            }),
        }),
    }
}

impl HltbTimesService {
    /// Look up the times of every game that needs them (hltb_times_due), one at a time. One run at a time: a call
    /// during a run gets that run.
    pub fn refresh(&self) -> HltbTimesRun {
        let mut state = self.inner.state.lock();
        if state.disposed {
            return futures::future::ready(()).boxed().shared();
        }
        // A run of this generation is going: that run. One stopped meanwhile: a new run once it is through.
        if let Some((_, current)) = &state.current {
            if state.current_generation == state.generation {
                return current.clone();
            }
        }
        let gen = state.generation;
        let previous = state.current.as_ref().map(|(_, run)| run.clone());
        let run_id = state.next_run;
        state.next_run += 1;
        let inner = Arc::clone(&self.inner);
        // The task cannot reach its end before `current` is set below: it needs the lock held here.
        let task = tokio::spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            if let Err(panic) = catch_panic_async(inner.run(gen)).await {
                inner
                    .deps
                    .log
                    .error_with("hltb times refresh failed", panic_message(panic.as_ref()));
            }
            {
                let mut state = inner.state.lock();
                if state.current.as_ref().is_some_and(|(id, _)| *id == run_id) {
                    state.current = None;
                    state.current_generation = -1;
                }
            }
            inner.flush();
        });
        let next: HltbTimesRun = async move {
            let _ = task.await;
        }
        .boxed()
        .shared();
        state.current = Some((run_id, next.clone()));
        state.current_generation = gen;
        next
    }

    /// The H.L.T.B. sort is no longer shown: the run stops after the lookup in progress (its answer is still
    /// written), flushes its batch and reports total 0. A refresh after a stop starts a new run once the stopped one
    /// is through.
    pub fn stop(&self) {
        self.inner.state.lock().generation += 1;
    }

    /// The run in progress (settled, never rejected), or None when none runs.
    pub fn running(&self) -> Option<HltbTimesRun> {
        self.inner
            .state
            .lock()
            .current
            .as_ref()
            .map(|(_, run)| run.clone())
    }

    pub fn dispose(&self) {
        self.inner.state.lock().disposed = true;
        self.inner.flush();
    }
}
