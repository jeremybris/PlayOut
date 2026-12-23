// "Refresh missing" (Settings › Metadata) and its automatic twin, a newly saved art key: every game whose metadata
// never finished, plus every matched game missing art (cover, hero, logo, icon), whose missing art only is looked
// for (EnqueueOptions.missing_art). A paired host's game is never queued (its art is the host's).
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexSet;
use parking_lot::Mutex;
use playout_shared::art_sources::{missing_art_kinds, MissingArtKind};
use playout_shared::types::{Game, GameMetadataStatus, Settings};
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use super::metadata_service::cover_missing_recently;
use super::types::{EnqueueOptions, MetadataService, Scraper};
use crate::game_database::files::date_parse_ms;
use crate::logger::Logger;
use crate::services::library_service::LibraryService;
use crate::store::settings_store::SettingsStore;

/// The part of the library read here (TS `{ games(): Game[] }`): the library service, or a test's own.
pub trait MissingArtLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
}

impl MissingArtLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }
}

impl<T: MissingArtLibrary + ?Sized> MissingArtLibrary for Arc<T> {
    fn games(&self) -> Vec<Game> {
        (**self).games()
    }
}

/// The part of the metadata service used here (TS `Pick<MetadataService, 'enqueue'>`).
pub trait MissingArtMetadata: Send + Sync {
    /// Queue games for scraping; how many were accepted now.
    fn enqueue(&self, game_ids: &[String], options: EnqueueOptions) -> usize;
}

impl MissingArtMetadata for MetadataService {
    fn enqueue(&self, game_ids: &[String], options: EnqueueOptions) -> usize {
        MetadataService::enqueue(self, game_ids, Some(options))
    }
}

impl<T: MissingArtMetadata + ?Sized> MissingArtMetadata for Arc<T> {
    fn enqueue(&self, game_ids: &[String], options: EnqueueOptions) -> usize {
        (**self).enqueue(game_ids, options)
    }
}

/// The settings as the art source checks read them (TS `{ get(); onChange(listener) }`): the settings store, or a
/// test's own. A listener is never removed.
pub trait MissingArtSettings: Send + Sync {
    fn get(&self) -> Settings;
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>);
}

impl MissingArtSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) {
        // Dropping the unsubscriber keeps the subscription.
        drop(SettingsStore::on_change(
            self,
            move |settings: &Settings| listener(settings),
        ));
    }
}

/// The ids "Refresh missing" names: unfinished metadata, or a matched game missing some art. With `tried_since` (ms),
/// a matched game whose cover look already ran at or after that time (its `cover_missing.at`) is left out.
pub fn missing_targets(games: &[Game], tried_since: Option<i64>) -> Vec<String> {
    games
        .iter()
        .filter(|g| {
            g.remote.is_none()
                && (g.metadata_status != GameMetadataStatus::Done
                    || !missing_art_kinds(g).is_empty())
        })
        .filter(|g| tried_since.is_none_or(|since| !tried_at_or_after(g, since)))
        .map(|g| g.id.clone())
        .collect()
}

fn tried_at_or_after(game: &Game, since: i64) -> bool {
    if game.metadata_status != GameMetadataStatus::Done {
        return false;
    }
    game.metadata
        .cover_missing
        .as_ref()
        .and_then(|missing| date_parse_ms(&missing.at))
        .is_some_and(|at| at >= since)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueMissingOptions {
    /// Leaves out the matched games whose missing art was already looked for at or after this time (ms): the start-up
    /// pass after a new art source passes the process start, so a game the metadata resume pass just retried (its
    /// `cover_missing` written moments ago) is not asked for a second time.
    pub skip_tried_since: Option<i64>,
}

/// Queue the "Refresh missing" pass; logs one line (also when nothing is queued) and returns how many were queued.
pub fn queue_missing(
    library: &(impl MissingArtLibrary + ?Sized),
    metadata: &(impl MissingArtMetadata + ?Sized),
    log: &Logger,
    why: &str,
    opts: QueueMissingOptions,
) -> usize {
    let targets = missing_targets(&library.games(), opts.skip_tried_since);
    // The user asked (or just saved a key): games that failed a moment ago and the back-offs of cover-less games are
    // not waited out.
    let queued = if targets.is_empty() {
        0
    } else {
        metadata.enqueue(
            &targets,
            EnqueueOptions {
                retry_failed: Some(true),
                missing_art: Some(true),
                ..Default::default()
            },
        )
    };
    log.info(format!(
        "{why}: {queued} of {} game(s) without finished metadata or with missing art queued",
        targets.len()
    ));
    queued
}

/// The ids of the scrapers that can find art by a game's name or hash (the sign-in sources) that are set up.
fn configured_ids(scrapers: &[Arc<dyn Scraper>], settings: &Settings) -> IndexSet<String> {
    scrapers
        .iter()
        .filter(|s| {
            // A scraper whose check panics counts as not set up.
            crate::main_process::catch_panic(|| s.is_configured(settings)).unwrap_or(false)
        })
        .map(|s| s.id().as_str().to_string())
        .collect()
}

/// Whether any scraper that can find art by a game's name or hash (the sign-in sources) is set up.
pub fn art_source_configured(scrapers: &[Arc<dyn Scraper>], settings: &Settings) -> bool {
    !configured_ids(scrapers, settings).is_empty()
}

pub struct ArtKeyWatchDeps {
    pub settings: Arc<dyn MissingArtSettings>,
    /// SteamGridDB, ScreenScraper, IGDB, TheGamesDB: their own `is_configured` decides.
    pub scrapers: Vec<Arc<dyn Scraper>>,
    /// The missing-art pass (`queue_missing`).
    pub run: Arc<dyn Fn() + Send + Sync>,
    pub log: Logger,
    /// Quiet time after the last change before the pass runs (typing a key saves on every keystroke). Default 3 s.
    pub delay_ms: Option<u64>,
    /// Remembers the set-up sources across runs (`save_art_sources`): called with the ids whenever they change, a
    /// source still waiting for its pass left out (a quit before the pass then runs it at the next start), and after
    /// each pass.
    pub save: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
}

pub const ART_KEY_DEBOUNCE_MS: u64 = 3000;

#[derive(Default)]
struct WatchState {
    configured: IndexSet<String>,
    /// The sources set up since the last pass, waiting out the delay.
    added: IndexSet<String>,
    /// The last list given to `save` (sorted, joined), so an unchanged list is not written again.
    saved_key: Option<String>,
    timer: Option<AbortHandle>,
    /// Bumped whenever the timer is cancelled or set again: a timer that already fired then does nothing.
    generation: u64,
    disposed: bool,
}

impl WatchState {
    fn cancel(&mut self) {
        self.generation += 1;
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
    }
}

struct Watch {
    deps: ArtKeyWatchDeps,
    /// The runtime the watch was made in: a settings change can come from a thread outside it.
    runtime: Option<Handle>,
    state: Mutex<WatchState>,
}

impl Watch {
    // No lock is held while a callback of the deps runs.
    fn save(&self) {
        let Some(save) = &self.deps.save else { return };
        let ids = {
            let mut state = self.state.lock();
            let mut ids: Vec<String> = state
                .configured
                .iter()
                .filter(|id| !state.added.contains(*id))
                .cloned()
                .collect();
            ids.sort();
            let key = ids.join(",");
            if state.saved_key.as_deref() == Some(key.as_str()) {
                return;
            }
            state.saved_key = Some(key);
            ids
        };
        save(ids);
    }

    fn changed(self: &Arc<Self>, next: &Settings) {
        if self.state.lock().disposed {
            return;
        }
        let now = configured_ids(&self.deps.scrapers, next);
        {
            let mut guard = self.state.lock();
            let state = &mut *guard;
            for id in &now {
                if !state.configured.contains(id) {
                    state.added.insert(id.clone());
                }
            }
            // A newly set-up source cleared again before the delay is over is no longer waited for.
            state.added.retain(|id| now.contains(id));
            state.configured = now;
        }
        self.save();
        let mut state = self.state.lock();
        // Added (or edited again while waiting): wait for the typing to settle.
        state.cancel();
        if state.added.is_empty() || state.disposed {
            return;
        }
        let Some(runtime) = Handle::try_current().ok().or_else(|| self.runtime.clone()) else {
            self.deps
                .log
                .warn("no runtime to wait in: the new art source is looked at at the next start");
            return;
        };
        let generation = state.generation;
        let delay = Duration::from_millis(self.deps.delay_ms.unwrap_or(ART_KEY_DEBOUNCE_MS));
        let sleep = {
            let _context = runtime.enter();
            tokio::time::sleep(delay)
        };
        let watch = Arc::clone(self);
        let task = runtime.spawn(async move {
            sleep.await;
            watch.settled(generation);
        });
        state.timer = Some(task.abort_handle());
    }

    fn settled(&self, generation: u64) {
        let ids = {
            let mut state = self.state.lock();
            if state.disposed || state.generation != generation {
                return;
            }
            state.timer = None;
            std::mem::take(&mut state.added)
                .into_iter()
                .collect::<Vec<_>>()
                .join(", ")
        };
        self.deps.log.info(format!(
            "an art source was set up ({ids}): looking for missing art"
        ));
        (self.deps.run)();
        self.save();
    }
}

/// What [`watch_art_keys`] returns. Dropping it without [`ArtKeyWatch::dispose`] keeps the watch.
pub struct ArtKeyWatch {
    watch: Arc<Watch>,
}

impl ArtKeyWatch {
    pub fn dispose(&self) {
        let mut state = self.watch.state.lock();
        state.disposed = true;
        state.cancel();
    }
}

/// Runs the missing-art pass once when an art source goes from not set up to set up (a key or developer login saved
/// in Settings › Metadata), also when another one was set up already (ScreenScraper's login beside a SteamGridDB
/// key), after `delay_ms` without further changes. Not at start-up (the state at creation is the baseline), not for
/// other settings, not when the newly set-up sources are cleared again before the delay is over.
pub fn watch_art_keys(deps: ArtKeyWatchDeps) -> ArtKeyWatch {
    let configured = configured_ids(&deps.scrapers, &deps.settings.get());
    let watch = Arc::new(Watch {
        deps,
        runtime: Handle::try_current().ok(),
        state: Mutex::new(WatchState {
            configured,
            ..Default::default()
        }),
    });
    let listener = Arc::clone(&watch);
    watch
        .deps
        .settings
        .on_change(Arc::new(move |next: &Settings| listener.changed(next)));
    ArtKeyWatch { watch }
}

// ---------------------------------------------------------------------------
// The art sources remembered across runs (userData/missing-art.json): a key saved before an update to a version that
// watches for it, or saved just before a quit, still gets its missing-art pass at the next start.
// ---------------------------------------------------------------------------

pub const ART_SOURCES_FILE: &str = "missing-art.json";
/// The start-up check runs a little after the metadata service's resume pass (10 s).
pub const ART_STARTUP_CHECK_MS: u64 = 12_000;

/// The ids of the art sources set up at the last run; `None` when there is no file or it cannot be read.
pub async fn read_saved_art_sources(file: &Path) -> Option<Vec<String>> {
    let bytes = tokio::fs::read(file).await.ok()?;
    let parsed: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()?;
    let sources = parsed.get("sources")?.as_array()?;
    Some(
        sources
            .iter()
            .filter_map(|id| id.as_str().map(str::to_string))
            .collect(),
    )
}

/// Writes the set-up art sources' ids (never a key or a password). Atomic: written to one fixed sibling
/// (`missing-art.json.tmp`, overwritten each time) and renamed over the file, so a crash mid-write never leaves a
/// truncated list (which would run an unneeded pass at the next start); the sibling is removed when that fails.
pub async fn save_art_sources(file: &Path, ids: &[String]) -> anyhow::Result<()> {
    if let Some(dir) = file.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut tmp = file.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut sorted = ids.to_vec();
    sorted.sort();
    let text = serde_json::to_string_pretty(&json!({ "sources": sorted }))?;
    let written = match tokio::fs::write(&tmp, text).await {
        Ok(()) => tokio::fs::rename(&tmp, file).await,
        Err(err) => Err(err),
    };
    if let Err(err) = written {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(err.into());
    }
    Ok(())
}

/// What [`coverless_counts`] returns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoverlessCounts {
    pub due: usize,
    pub waiting: usize,
}

/// Matched games without a cover: due for an automatic look now, or waiting on their back-off. `now`: ms since the
/// epoch, default the system clock.
pub fn coverless_counts(games: &[Game], now: impl Into<Option<i64>>) -> CoverlessCounts {
    let now = now
        .into()
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let mut counts = CoverlessCounts::default();
    for g in games {
        if g.remote.is_some()
            || g.metadata_status != GameMetadataStatus::Done
            || !missing_art_kinds(g).contains(&MissingArtKind::Cover)
        {
            continue;
        }
        if cover_missing_recently(g, Some(now)) {
            counts.waiting += 1;
        } else {
            counts.due += 1;
        }
    }
    counts
}

pub struct ArtSourcesStartupDeps {
    /// userData/missing-art.json
    pub file: PathBuf,
    pub settings: Arc<dyn MissingArtSettings>,
    /// SteamGridDB, ScreenScraper, IGDB, TheGamesDB: their own `is_configured` decides.
    pub scrapers: Vec<Arc<dyn Scraper>>,
    pub library: Arc<dyn MissingArtLibrary>,
    /// The missing-art pass (`queue_missing`).
    pub run: Arc<dyn Fn() + Send + Sync>,
    pub log: Logger,
}

/// The start-up check: logs the set-up art sources (ids only) and the cover-less games due vs waiting on their
/// back-off; runs the missing-art pass once when a source is set up now that was not at the last run (or, with no
/// remembered list yet, when any is), then remembers the current list. Nothing runs when nothing changed. Returns
/// whether the pass ran.
pub async fn check_art_sources_since_last_run(deps: ArtSourcesStartupDeps) -> anyhow::Result<bool> {
    let mut current: Vec<String> = configured_ids(&deps.scrapers, &deps.settings.get())
        .into_iter()
        .collect();
    current.sort();
    let saved = read_saved_art_sources(&deps.file).await;
    let known: HashSet<&String> = saved.iter().flatten().collect();
    let added: Vec<String> = current
        .iter()
        .filter(|id| !known.contains(id))
        .cloned()
        .collect();
    let CoverlessCounts { due, waiting } = coverless_counts(&deps.library.games(), None);
    deps.log.info(format!(
        "art sources set up: {}; games without a cover: {due} due, {waiting} waiting on their back-off",
        if current.is_empty() {
            "none".to_string()
        } else {
            current.join(", ")
        }
    ));
    if !added.is_empty() {
        deps.log.info(format!(
            "art source set up since last run ({}): looking for missing art",
            added.join(", ")
        ));
        (deps.run)();
    }
    let unchanged = saved.is_some_and(|mut saved| {
        saved.sort();
        saved.join(",") == current.join(",")
    });
    if !unchanged {
        save_art_sources(&deps.file, &current).await?;
    }
    Ok(!added.is_empty())
}
