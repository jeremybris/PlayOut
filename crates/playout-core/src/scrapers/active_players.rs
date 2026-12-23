// The Library's Active Players sort: the players online now of every Steam game in the library, from SteamCharts
// (steamcharts.rs, one chart-data.json read per app id). Live data, not metadata: it is read only while the user has
// that sort chosen (the UI asks through the refreshActivePlayers API call when the sort is shown, then hourly),
// never in the background otherwise. The game page keeps reading Steam's own count (metadata_service refreshLive);
// the newer of the two is what a game shows and sorts by.
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::{Game, GameMetadata, GameMetadataCurrentPlayers};
use tokio::task::JoinHandle;

use super::steam_store::steam_app_id_of;
use super::steamcharts::{steam_charts_players, ChartAnswer, ChartPlayers};
use crate::achievements::gog::js::js_date_parse;
use crate::logger::Logger;
use crate::main_process::catch_panic_async;
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};

/// A game whose count is younger than this is not asked about again (SteamCharts records one point an hour).
pub const ACTIVE_PLAYERS_TTL_MS: i64 = 6 * 60 * 60 * 1000;
/// A game SteamCharts said it does not track (or has no recent count for) is not asked about again for this long.
pub const ACTIVE_PLAYERS_UNTRACKED_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// A SteamCharts history whose last point is older than this (a game it stopped polling, a delisted one) has no count
/// now: that point is not written as the players online now, and the game is not asked about again within the day.
pub const ACTIVE_PLAYERS_STALE_MS: i64 = 48 * 60 * 60 * 1000;
/// How often the games written in a run are announced (one `library:changed` for all of them).
pub const ACTIVE_PLAYERS_BATCH_MS: u64 = 3_000;
/// A run stops after this many unanswered reads in a row (offline, the site down); the next request tries again.
pub const ACTIVE_PLAYERS_MAX_FAILURES: u32 = 3;

/// `applyMetadata`'s update, as the Active Players refresh writes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivePlayersUpdate {
    /// Only the fields to write are set.
    pub metadata: Option<GameMetadata>,
}

/// `applyMetadata`'s options, as the Active Players refresh passes them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActivePlayersApplyOptions {
    pub overwrite: Option<bool>,
    pub quiet: Option<bool>,
}

/// The part of the library the Active Players refresh uses (`ActivePlayersDeps.library`).
pub trait ActivePlayersLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    fn apply_metadata(
        &self,
        id: &str,
        update: ActivePlayersUpdate,
        options: ActivePlayersApplyOptions,
    );
}

impl ActivePlayersLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn apply_metadata(
        &self,
        id: &str,
        update: ActivePlayersUpdate,
        options: ActivePlayersApplyOptions,
    ) {
        // The result (the game as written) is not used; a game that left the library meanwhile has nothing to write to.
        let _ = LibraryService::apply_metadata(
            self,
            id,
            ApplyMetadataUpdate {
                metadata: update.metadata,
                ..Default::default()
            },
            ApplyMetadataOptions {
                overwrite: options.overwrite,
                quiet: options.quiet,
                ..Default::default()
            },
        );
    }
}

/// One SteamCharts read: the answer, or None when it could not be read.
pub type FetchChart = Arc<dyn Fn(i64) -> BoxFuture<'static, Option<ChartAnswer>> + Send + Sync>;

pub struct ActivePlayersDeps {
    pub library: Arc<dyn ActivePlayersLibrary>,
    /// The games written since the last call (written quietly): announced as one `library:changed`.
    pub on_changed: Arc<dyn Fn(Vec<String>) + Send + Sync>,
    pub log: Logger,
    /// Tests; defaults to steamcharts.rs's read (one request at a time, a second apart).
    pub fetch_chart: Option<FetchChart>,
    /// Milliseconds since the epoch (tests); defaults to the system clock.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub batch_interval_ms: Option<u64>,
    pub max_failures: Option<u32>,
}

fn time_of(iso: Option<&str>) -> i64 {
    iso.and_then(js_date_parse)
        .map_or(0, |at| at.timestamp_millis())
}

/// `new Date(ms).toISOString()`.
fn iso_of(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

struct DueApp {
    app_id: i64,
    game_ids: Vec<String>,
}

struct State {
    /// App id -> when SteamCharts said it does not track it, or had no recent count for it.
    untracked_at: HashMap<i64, i64>,
    /// App id -> when SteamCharts last answered about it (any answer).
    read_at: HashMap<i64, i64>,
    changed: IndexSet<String>,
    flush_timer: Option<JoinHandle<()>>,
    /// Tells a timer that was replaced meanwhile from the one that is set.
    timer_generation: u64,
    running: Option<Shared<BoxFuture<'static, ()>>>,
    disposed: bool,
}

struct Inner {
    library: Arc<dyn ActivePlayersLibrary>,
    on_changed: Arc<dyn Fn(Vec<String>) + Send + Sync>,
    log: Logger,
    fetch_chart: FetchChart,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    batch_interval_ms: u64,
    max_failures: u32,
    state: Mutex<State>,
}

impl Inner {
    fn disposed(&self) -> bool {
        self.state.lock().disposed
    }

    fn flush(&self) {
        let (timer, ids) = {
            let mut state = self.state.lock();
            let timer = state.flush_timer.take();
            let ids: Vec<String> = state.changed.drain(..).collect();
            (timer, ids)
        };
        if let Some(timer) = timer {
            timer.abort();
        }
        if ids.is_empty() {
            return;
        }
        (self.on_changed)(ids);
    }

    fn note_changed(self: &Arc<Self>, id: &str) {
        let mut state = self.state.lock();
        state.changed.insert(id.to_string());
        if state.flush_timer.is_some() || state.disposed {
            return;
        }
        // Outside a tokio runtime there is no timer: the run's end announces the games (refresh's flush).
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        state.timer_generation += 1;
        let generation = state.timer_generation;
        let weak: Weak<Inner> = Arc::downgrade(self);
        let wait = Duration::from_millis(self.batch_interval_ms);
        state.flush_timer = Some(handle.spawn(async move {
            tokio::time::sleep(wait).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            {
                let mut state = inner.state.lock();
                if state.timer_generation != generation || state.flush_timer.is_none() {
                    return;
                }
                // This timer is the one that fired: nothing left to cancel.
                state.flush_timer = None;
            }
            inner.flush();
        }));
    }

    /// The library's Steam games by app id, most recently played (then installed) first.
    fn due_apps(&self) -> Vec<DueApp> {
        let at = (self.now)();
        let mut by_app: IndexMap<i64, Vec<Game>> = IndexMap::new();
        let mut ordered = self.library.games();
        ordered.sort_by(|a, b| {
            time_of(b.last_played.as_deref())
                .cmp(&time_of(a.last_played.as_deref()))
                .then(b.installed.cmp(&a.installed))
        });
        for game in ordered {
            let Some(app_id) = steam_app_id_of(&game).filter(|id| *id != 0) else {
                continue;
            };
            by_app.entry(app_id).or_default().push(game);
        }
        let state = self.state.lock();
        let mut out = Vec::new();
        for (app_id, games) in &by_app {
            if let Some(memo) = state.untracked_at.get(app_id) {
                if at - memo < ACTIVE_PLAYERS_UNTRACKED_TTL_MS {
                    continue;
                }
            }
            if let Some(read) = state.read_at.get(app_id) {
                if at - read < ACTIVE_PLAYERS_TTL_MS {
                    continue;
                }
            }
            let marked_untracked = games.iter().any(|g| {
                g.metadata.current_players.is_none()
                    && g.metadata.peak_players.as_ref().is_some_and(|peak| {
                        peak.count == 0
                            && at - time_of(Some(&peak.updated_at))
                                < ACTIVE_PLAYERS_UNTRACKED_TTL_MS
                    })
            });
            if marked_untracked {
                continue;
            }
            let due = games.iter().any(|g| match &g.metadata.current_players {
                None => true,
                Some(current) => !(at - time_of(Some(&current.updated_at)) < ACTIVE_PLAYERS_TTL_MS),
            });
            if due {
                out.push(DueApp {
                    app_id: *app_id,
                    game_ids: games.iter().map(|g| g.id.clone()).collect(),
                });
            }
        }
        out
    }

    /// Whether an answer has a count for now: a last point with a time no older than ACTIVE_PLAYERS_STALE_MS.
    fn has_current(&self, answer: &ChartPlayers) -> bool {
        answer.current.is_some()
            && answer
                .at
                .as_deref()
                .is_some_and(|at| (self.now)() - time_of(Some(at)) <= ACTIVE_PLAYERS_STALE_MS)
    }

    fn write(self: &Arc<Self>, game_ids: &[String], answer: &ChartAnswer) {
        let now_iso = iso_of((self.now)());
        let current = match answer {
            ChartAnswer::Untracked => false,
            ChartAnswer::Players(players) => self.has_current(players),
        };
        for id in game_ids {
            let Some(game) = self.library.get_game(id) else {
                continue;
            };
            let mut metadata = GameMetadata::default();
            let mut any = false;
            let stored = &game.metadata;
            let stored_peak = stored.peak_players.as_ref().map(|p| p.count).unwrap_or(0);
            match answer {
                ChartAnswer::Untracked => {
                    if stored_peak == 0 {
                        metadata.peak_players = Some(GameMetadataCurrentPlayers {
                            count: 0,
                            updated_at: now_iso.clone(),
                        });
                        any = true;
                    }
                }
                ChartAnswer::Players(players) => {
                    // Steam's own count (the game page) may be newer than SteamCharts' last hourly point: kept then.
                    // A stale last point (has_current) is not a count for now: only the peak is kept.
                    if let (true, Some(count), Some(at)) =
                        (current, players.current, players.at.as_deref())
                    {
                        let newer = match &stored.current_players {
                            None => true,
                            Some(stored_current) => {
                                time_of(Some(at)) > time_of(Some(&stored_current.updated_at))
                            }
                        };
                        if newer {
                            metadata.current_players = Some(GameMetadataCurrentPlayers {
                                count,
                                updated_at: at.to_string(),
                            });
                        }
                    }
                    metadata.peak_players = Some(GameMetadataCurrentPlayers {
                        count: stored_peak.max(players.peak),
                        updated_at: now_iso.clone(),
                    });
                    any = true;
                }
            }
            if !any {
                continue;
            }
            self.library.apply_metadata(
                id,
                ActivePlayersUpdate {
                    metadata: Some(metadata),
                },
                ActivePlayersApplyOptions {
                    overwrite: Some(true),
                    quiet: Some(true),
                },
            );
            self.note_changed(id);
        }
    }

    async fn run(self: &Arc<Self>) {
        let apps = self.due_apps();
        if apps.is_empty() {
            return;
        }
        self.log.info(format!(
            "active players: reading SteamCharts for {} Steam game(s)",
            apps.len()
        ));
        let mut failures = 0_u32;
        let mut read = 0_usize;
        for app in &apps {
            if self.disposed() {
                return;
            }
            let answer = (self.fetch_chart)(app.app_id).await;
            if self.disposed() {
                return;
            }
            let Some(answer) = answer else {
                failures += 1;
                if failures >= self.max_failures {
                    self.log.warn(format!(
                        "active players: SteamCharts did not answer {failures} times in a row; stopped after {read} of {} game(s)",
                        apps.len()
                    ));
                    return;
                }
                continue;
            };
            failures = 0;
            read += 1;
            let at = (self.now)();
            let no_count = match &answer {
                ChartAnswer::Untracked => true,
                ChartAnswer::Players(players) => !self.has_current(players),
            };
            {
                let mut state = self.state.lock();
                state.read_at.insert(app.app_id, at);
                if no_count {
                    state.untracked_at.insert(app.app_id, (self.now)());
                }
            }
            self.write(&app.game_ids, &answer);
        }
        self.log.info(format!(
            "active players: read {read} of {} Steam game(s)",
            apps.len()
        ));
    }

    /// One run to its end, whatever that is: `run().catch(log).finally(() => { running = null; flush() })`.
    async fn run_to_end(self: Arc<Self>) {
        if let Err(panic) = catch_panic_async(self.run()).await {
            let text = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".to_string());
            self.log.error_with("active players refresh failed", text);
        }
        self.state.lock().running = None;
        self.flush();
    }
}

/// Every app id read is remembered in memory for this run of PlayOut: not asked about again for six hours whatever the
/// answer (also when nothing was written, e.g. Steam's own count was newer), and for a day when SteamCharts does not
/// track it or its last point is stale (ACTIVE_PLAYERS_STALE_MS). Untracked games are also remembered on the game as
/// `peakPlayers: { count: 0 }` (the meaning that field already has, which refreshLive writes for a SteamCharts 404 too)
/// when it has no peak recorded, so a restart does not ask about them again within the day; that mark only counts for a
/// game with no players count (a tracked game whose whole history is 0 has one, and keeps its six-hour refresh).
#[derive(Clone)]
pub struct ActivePlayersService {
    inner: Arc<Inner>,
}

impl ActivePlayersService {
    /// Read SteamCharts for every Steam app id of the library whose count is due (none, or older than six hours),
    /// skipping the ones SteamCharts said it does not track within the day. One run at a time: a call during a run
    /// gets that run.
    ///
    /// As in TS, the run starts with the call, not with the first `.await` of what is returned.
    pub fn refresh(&self) -> Shared<BoxFuture<'static, ()>> {
        let mut state = self.inner.state.lock();
        if state.disposed {
            return futures::future::ready(()).boxed().shared();
        }
        if let Some(running) = &state.running {
            return running.clone();
        }
        let work = self.inner.clone().run_to_end();
        let running: Shared<BoxFuture<'static, ()>> = match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let task = handle.spawn(work);
                async move {
                    let _ = task.await;
                }
                .boxed()
                .shared()
            }
            // PORT-NOTE: outside a tokio runtime the run goes with whoever awaits it.
            Err(_) => work.boxed().shared(),
        };
        state.running = Some(running.clone());
        running
    }

    pub fn dispose(&self) {
        self.inner.state.lock().disposed = true;
        self.inner.flush();
    }
}

pub fn create_active_players(deps: ActivePlayersDeps) -> ActivePlayersService {
    let fetch_chart: FetchChart = deps
        .fetch_chart
        .unwrap_or_else(|| Arc::new(|app_id| steam_charts_players(app_id).boxed()));
    let now = deps.now.unwrap_or_else(|| Arc::new(system_now_ms));
    ActivePlayersService {
        inner: Arc::new(Inner {
            library: deps.library,
            on_changed: deps.on_changed,
            log: deps.log,
            fetch_chart,
            now,
            batch_interval_ms: deps.batch_interval_ms.unwrap_or(ACTIVE_PLAYERS_BATCH_MS),
            max_failures: deps
                .max_failures
                .unwrap_or(ACTIVE_PLAYERS_MAX_FAILURES)
                .max(1),
            state: Mutex::new(State {
                untracked_at: HashMap::new(),
                read_at: HashMap::new(),
                changed: IndexSet::new(),
                flush_timer: None,
                timer_generation: 0,
                running: None,
                disposed: false,
            }),
        }),
    }
}
