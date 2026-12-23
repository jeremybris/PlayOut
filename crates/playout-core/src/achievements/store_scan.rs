// The background achievements scan of a store PlayOut reads achievements of with the store's own account (GOG, Epic):
// scheduled like the Steam scan (scan_scheduler.rs). Each of the store's games is read once when it joins the library
// and again only after it was played since its last read; nothing is read while PlayOut is not signed in to the store,
// and nothing while a game runs. A failed read waits out a growing pause (that game only, unless the store is out of
// reach or asks everyone to wait); an account refused for two different games in a row stops the scan until the next
// sign-in or owned import. Installed games are read first.

use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::recomp_play::RECOMP_ACHIEVEMENTS_SOURCE;
use playout_shared::store_achievements::STORE_ACHIEVEMENTS_NONE;
use playout_shared::types::{AchievementsInfo, Game, GameMetadata, PlaySession};
use serde::{Deserialize, Serialize};

use super::scan_scheduler::{
    asked_wait, create_scan_record, create_scan_runner, date_parse_ms, fail_entries,
    last_session_times, now_ms, played_after, read_entry, scan_due, shared_failure, unpark,
    CreateScanRecordOptions, ScanEntry, ScanRecord, ScanRunner, ScanRunnerOptions, ScanTable,
    ScanWrite,
};
use crate::logger::Logger;
use crate::scrapers::steam_store::describe_error;
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};

/// What the store says about one game's achievements with the signed-in account.
#[derive(Debug, Clone, PartialEq)]
pub enum StoreRead {
    /// `kind: 'list'`.
    List { info: AchievementsInfo },
    /// `kind: 'none'`: the store has no achievements for the game (checked against a second, public source).
    None,
    /// `kind: 'unknown'`: the store answered, but could not tell (no list yet): read again once played.
    Unknown,
    /// `kind: 'signed-out'`: not signed in to the store in PlayOut: the game waits for a sign-in.
    SignedOut,
}

impl StoreRead {
    /// The TS `kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            StoreRead::List { .. } => "list",
            StoreRead::None => "none",
            StoreRead::Unknown => "unknown",
            StoreRead::SignedOut => "signed-out",
        }
    }
}

/// Who asks for a game's achievements: an open game page (`'page'`, ahead of the scan's queued requests) or the scan
/// (`'scan'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoreReadPriority {
    Page,
    Scan,
}

impl StoreReadPriority {
    pub fn as_str(&self) -> &'static str {
        match self {
            StoreReadPriority::Page => "page",
            StoreReadPriority::Scan => "scan",
        }
    }
}

#[async_trait]
pub trait StoreAchievementsProvider: Send + Sync {
    /// The store, for logs and the record's file name ('gog' -> gog-scans.json).
    fn id(&self) -> &str;
    /// The `metadata.sources` key of the store's id or "none" mark.
    fn source(&self) -> &str;
    /// The store's id the game is read by (GOG's product id); None: not a game this provider reads.
    fn key_of(&self, game: &Game) -> Option<String>;
    /// One game's achievements. Fails when the store could not be asked; `is_auth_error` tells a refused account. A
    /// page open's read (`priority` Page) goes before the scan's queued requests.
    async fn read(
        &self,
        game: &Game,
        key: &str,
        priority: StoreReadPriority,
    ) -> anyhow::Result<StoreRead>;
    fn is_auth_error(&self, err: &anyhow::Error) -> bool;
    /// Run at the start of every pass, before the due games are picked (tidying the cards the store's reads take
    /// over).
    fn before_pass(&self) {}
}

/// What the scan uses of the library (TS: `Pick<LibraryService, 'games' | 'getGame' | 'applyMetadata' |
/// 'clearAchievements' | 'getSessions' | 'allSessions'>`); LibraryService is one.
pub trait StoreScanLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    /// The one way the scan uses applyMetadata:
    /// `applyMetadata(id, { metadata: { sources: { [source]: value } } }, { overwrite: true, quiet: true })`.
    fn apply_metadata_source(&self, id: &str, source: &str, value: &str);
    fn clear_achievements(&self, ids: &[String], source_key: Option<&str>) -> Vec<String>;
    fn get_sessions(&self, game_id: &str) -> Vec<PlaySession>;
    fn all_sessions(&self) -> Vec<PlaySession>;
}

impl StoreScanLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn apply_metadata_source(&self, id: &str, source: &str, value: &str) {
        let mut sources = IndexMap::new();
        sources.insert(source.to_string(), value.to_string());
        let _ = LibraryService::apply_metadata(
            self,
            id,
            ApplyMetadataUpdate {
                metadata: Some(GameMetadata {
                    sources: Some(sources),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ApplyMetadataOptions {
                overwrite: Some(true),
                quiet: Some(true),
                ..Default::default()
            },
        );
    }

    fn clear_achievements(&self, ids: &[String], source_key: Option<&str>) -> Vec<String> {
        LibraryService::clear_achievements(self, ids, source_key)
    }

    fn get_sessions(&self, game_id: &str) -> Vec<PlaySession> {
        LibraryService::get_sessions(self, game_id)
    }

    fn all_sessions(&self) -> Vec<PlaySession> {
        LibraryService::all_sessions(self).to_vec()
    }
}

/// The counts `StoreScanDeps::write_counts` puts on a card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreScanCounts {
    pub unlocked: i64,
    pub total: i64,
}

/// What goes on the card with the counts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoreScanCountsExtra {
    pub sources: Option<IndexMap<String, String>>,
}

#[derive(Clone)]
pub struct StoreScanDeps {
    pub library: Arc<dyn StoreScanLibrary>,
    pub log: Logger,
    pub cache_dir: PathBuf,
    pub write: ScanWrite,
    /// Counts on the card (false: unchanged).
    pub write_counts:
        Arc<dyn Fn(&str, StoreScanCounts, StoreScanCountsExtra) -> bool + Send + Sync>,
    pub announce: Arc<dyn Fn(Vec<String>) + Send + Sync>,
    pub game_running: Arc<dyn Fn() -> bool + Send + Sync>,
    pub start_delay_ms: i64,
    pub kick_delay_ms: i64,
    pub gap_ms: i64,
    pub backoff_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct StoreScanEntry {
    #[serde(flatten)]
    scan: ScanEntry,
    /// The store id it was read by (another one since = read again).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    none: Option<bool>,
}

impl AsRef<ScanEntry> for StoreScanEntry {
    fn as_ref(&self) -> &ScanEntry {
        &self.scan
    }
}

impl AsMut<ScanEntry> for StoreScanEntry {
    fn as_mut(&mut self) -> &mut ScanEntry {
        &mut self.scan
    }
}

struct StoreScanState {
    disposed: bool,
    /// Bumped by a sign-out: work that started before it writes nothing.
    generation: u64,
    /// The account was refused, or nobody is signed in: nothing is read until a sign-in or owned import.
    waiting: bool,
    deferred: bool,
    unpark_pending: bool,
}

struct StoreScanInner {
    provider: Arc<dyn StoreAchievementsProvider>,
    deps: StoreScanDeps,
    state: Mutex<StoreScanState>,
    record: ScanRecord<StoreScanEntry>,
    runner: ScanRunner,
}

/// A game due for a read, with the store id it is read by.
struct DueGame {
    game: Game,
    key: String,
}

/// The value of `metadata.sources[key]`.
fn source_of<'a>(game: &'a Game, key: &str) -> Option<&'a str> {
    game.metadata
        .sources
        .as_ref()
        .and_then(|sources| sources.get(key))
        .map(String::as_str)
}

impl StoreScanInner {
    fn key_of(&self, game: &Game) -> Option<String> {
        if game.remote.is_some() {
            None
        } else {
            self.provider.key_of(game)
        }
    }

    /// The key a game is read by: an empty one reads nothing (JS: `if (!key)`), though `handles` counts it.
    fn read_key(&self, game: &Game) -> Option<String> {
        self.key_of(game).filter(|key| !key.is_empty())
    }

    fn mark_none(&self, game_id: &str, changed: &mut Vec<String>) {
        let library = &self.deps.library;
        let source = self.provider.source();
        let Some(game) = library.get_game(game_id) else {
            return;
        };
        if source_of(&game, source) == Some(STORE_ACHIEVEMENTS_NONE) {
            return;
        }
        if source_of(&game, RECOMP_ACHIEVEMENTS_SOURCE).is_none_or(str::is_empty) {
            library.clear_achievements(&[game_id.to_string()], Some(source));
        }
        library.apply_metadata_source(game_id, source, STORE_ACHIEVEMENTS_NONE);
        changed.push(game_id.to_string());
    }

    fn write_list(
        &self,
        game_id: &str,
        key: &str,
        info: &AchievementsInfo,
        changed: &mut Vec<String>,
    ) {
        if info.total <= 0 {
            return;
        }
        let library = &self.deps.library;
        let source = self.provider.source();
        let marked = library
            .get_game(game_id)
            .is_some_and(|game| source_of(&game, source) == Some(STORE_ACHIEVEMENTS_NONE));
        if marked {
            library.clear_achievements(&[game_id.to_string()], Some(source));
        }
        let mut sources = IndexMap::new();
        sources.insert(source.to_string(), key.to_string());
        let written = (self.deps.write_counts)(
            game_id,
            StoreScanCounts {
                unlocked: info.unlocked,
                total: info.total,
            },
            StoreScanCountsExtra {
                sources: Some(sources),
            },
        );
        if written || marked {
            changed.push(game_id.to_string());
        }
    }

    /// Write what the store said; false when the game must wait for a sign-in.
    fn apply(
        &self,
        table: &ScanTable<StoreScanEntry>,
        game: &Game,
        key: &str,
        read: &StoreRead,
        at: i64,
        changed: &mut Vec<String>,
    ) -> bool {
        match read {
            StoreRead::SignedOut => return false,
            StoreRead::List { info } => self.write_list(&game.id, key, info, changed),
            StoreRead::None => self.mark_none(&game.id, changed),
            StoreRead::Unknown => {}
        }
        let mut entries = table.lock();
        let scan = read_entry(game, entries.get(&game.id).map(|entry| &entry.scan), at);
        entries.insert(
            game.id.clone(),
            StoreScanEntry {
                scan,
                key: Some(key.to_string()),
                none: matches!(read, StoreRead::None).then_some(true),
            },
        );
        true
    }

    async fn pass(&self) -> anyhow::Result<()> {
        let deps = &self.deps;
        let table = self.record.load().await;
        {
            let mut state = self.state.lock();
            if state.disposed {
                return Ok(());
            }
            if state.unpark_pending {
                state.unpark_pending = false;
                for entry in table.lock().values_mut() {
                    unpark(&mut entry.scan);
                }
            }
        }
        self.provider.before_pass();
        if self.state.lock().waiting {
            return Ok(());
        }
        if (deps.game_running)() {
            self.state.lock().deferred = true;
            return Ok(());
        }
        self.state.lock().deferred = false;
        let paused = self.runner.paused_for();
        if paused > 0 {
            self.runner.schedule(paused);
            return Ok(());
        }
        let now = now_ms();
        let sessions = last_session_times(&deps.library.all_sessions());
        let games = deps.library.games();
        let mut due: Vec<DueGame> = Vec::new();
        let mut next_retry: Option<i64> = None;
        {
            let entries = table.lock();
            for game in games {
                let Some(key) = self.read_key(&game) else {
                    continue;
                };
                let entry = entries.get(&game.id);
                let is_due = entry
                    .and_then(|entry| entry.key.as_deref())
                    .is_some_and(|read_by| read_by != key)
                    || scan_due(entry.map(|entry| &entry.scan), now, |since| {
                        // scan_due asks only about a game that has a line.
                        entry.is_some_and(|entry| {
                            played_after(&game, &entry.scan, since, sessions.get(&game.id).copied())
                        })
                    });
                if is_due {
                    due.push(DueGame { game, key });
                } else if let Some(retry_at) = entry
                    .and_then(|entry| entry.scan.retry_at)
                    .filter(|retry_at| *retry_at > now)
                {
                    next_retry = Some(next_retry.map_or(retry_at, |next| next.min(retry_at)));
                }
            }
        }
        // The games on this PC first: an owned game that is not installed matters less.
        due.sort_by_key(|due| !due.game.installed);
        if !due.is_empty() {
            // PORT-NOTE: a deliberate improvement. TypeScript set the timer for a failed game's next try at once, and
            // the one for the whole scan's pause before the record was saved: on a slow disk it ran out during the
            // save, and the next pass started right on the end of this one. Both are set once the record is written.
            let mut retry_at: Option<i64> = None;
            let whole = self.read_due(&table, &due, &mut retry_at).await;
            if let Some(retry_at) = retry_at {
                self.runner.schedule(retry_at - now_ms());
            }
            if !whole {
                return Ok(());
            }
        }
        if let Some(next_retry) = next_retry {
            self.runner.schedule(next_retry - now_ms());
        }
        Ok(())
    }

    async fn flush(&self, changed: &mut Vec<String>) {
        (self.deps.announce)(std::mem::take(changed));
        self.record.save().await;
    }

    /// Read the due games one at a time; false when the pass stopped. `retry_at`: when the first of the games whose
    /// read failed may be read again (for the caller to set the timer, after the last save).
    async fn read_due(
        &self,
        table: &ScanTable<StoreScanEntry>,
        due: &[DueGame],
        retry_at: &mut Option<i64>,
    ) -> bool {
        let deps = &self.deps;
        let log = &deps.log;
        let provider = &self.provider;
        let id = provider.id();
        let started = self.state.lock().generation;
        let current = || {
            let state = self.state.lock();
            !state.disposed && started == state.generation
        };
        let mut changed: Vec<String> = Vec::new();
        let mut counted = 0;
        let mut none = 0;
        // The game the account was last refused for, with no list read since (a second game refused stops the pass).
        let mut refused_for: Option<String> = None;
        if due.len() >= 20 {
            log.info(format!(
                "{id}: reading the achievements of {} game(s) in the background, one at a time",
                due.len()
            ));
        }
        for (i, DueGame { game, key }) in due.iter().enumerate() {
            if i > 0 && deps.gap_ms > 0 {
                tokio::time::sleep(Duration::from_millis(deps.gap_ms as u64)).await;
            }
            if !current() {
                return false;
            }
            if (deps.game_running)() {
                self.state.lock().deferred = true;
                self.flush(&mut changed).await;
                return false;
            }
            let at = now_ms();
            let read = match provider.read(game, key, StoreReadPriority::Scan).await {
                Ok(read) => read,
                Err(err) => {
                    if !current() {
                        return false;
                    }
                    let refused = provider.is_auth_error(&err);
                    // The account refused for one game may be that game's trouble only: a second game refused in a
                    // row (no list read between them) stops the scan; the first just waits like any failed read.
                    if refused
                        && refused_for
                            .as_deref()
                            .is_some_and(|before| before != game.id)
                    {
                        self.state.lock().waiting = true;
                        log.warn(format!(
                            "{id}: achievements scan stopped ({}); it goes on after the next sign-in",
                            describe_error(&err)
                        ));
                        self.flush(&mut changed).await;
                        return false;
                    }
                    if refused {
                        refused_for = Some(game.id.clone());
                    }
                    let retry = fail_entries(
                        &mut table.lock(),
                        std::slice::from_ref(&game.id),
                        deps.backoff_ms,
                        &err,
                        None,
                    );
                    if shared_failure(&err) {
                        // Saved first, then the pause and its timer (see the note in `pass`).
                        self.flush(&mut changed).await;
                        // Signed out during the save: the next account does not wait for this one's failure.
                        if !current() {
                            log.warn(format!(
                                "{id}: achievements scan failed ({})",
                                describe_error(&err)
                            ));
                            return false;
                        }
                        let wait = self.runner.pause(Some(asked_wait(&err)));
                        log.warn(format!(
                            "{id}: achievements scan failed ({}); next try in {} s",
                            describe_error(&err),
                            (wait as f64 / 1000.0).round()
                        ));
                        return false;
                    }
                    log.warn(format!(
                        "{id}: achievements of {} could not be read: {}",
                        game.id,
                        describe_error(&err)
                    ));
                    if retry.is_finite() {
                        let retry = retry as i64;
                        *retry_at = Some(retry_at.map_or(retry, |first| first.min(retry)));
                    }
                    continue;
                }
            };
            if !current() {
                return false;
            }
            if !self.apply(table, game, key, &read, at, &mut changed) {
                self.state.lock().waiting = true;
                log.debug(format!(
                    "{id}: {} game(s) wait for a sign-in to read achievements",
                    due.len() - i
                ));
                self.flush(&mut changed).await;
                return false;
            }
            if matches!(read, StoreRead::List { .. }) {
                counted += 1;
                refused_for = None;
            }
            if matches!(read, StoreRead::None) {
                none += 1;
            }
            if changed.len() >= 25 {
                self.flush(&mut changed).await;
            }
        }
        self.flush(&mut changed).await;
        self.runner.passed();
        log.info(format!(
            "{id}: achievements scan read {} game(s): {counted} with achievements, {none} without",
            due.len()
        ));
        true
    }
}

/// A store's background achievements scan.
///
/// PORT-NOTE: made inside a tokio runtime (its runner's timers and passes are tokio tasks); used from any thread.
#[derive(Clone)]
pub struct StoreScan {
    inner: Arc<StoreScanInner>,
}

impl StoreScan {
    /// Whether this scan reads the game's achievements.
    pub fn handles(&self, game: &Game) -> bool {
        self.inner.key_of(game).is_some()
    }

    /// A page open: the game's list (its counts and the record follow); None when there is none to show.
    pub async fn load(&self, game: &Game) -> anyhow::Result<Option<AchievementsInfo>> {
        let inner = &self.inner;
        let Some(key) = inner.read_key(game) else {
            return Ok(None);
        };
        let started = inner.state.lock().generation;
        let at = now_ms();
        let read = inner
            .provider
            .read(game, &key, StoreReadPriority::Page)
            .await?;
        {
            let state = inner.state.lock();
            if started != state.generation || state.disposed {
                return Ok(None);
            }
        }
        let table = inner.record.load().await;
        let mut changed: Vec<String> = Vec::new();
        if inner.apply(&table, game, &key, &read, at, &mut changed) {
            (inner.deps.announce)(changed);
            inner.record.save().await;
        }
        Ok(match read {
            StoreRead::List { info } => Some(info),
            _ => None,
        })
    }

    /// A sign-in or an owned import: a refused account and parked games get another try. The pass starts whether or
    /// not the answer is awaited.
    pub fn sync(&self) -> BoxFuture<'static, ()> {
        {
            let mut state = self.inner.state.lock();
            state.waiting = false;
            state.unpark_pending = true;
        }
        self.inner.runner.run()
    }

    /// The library changed: a pass once things settle.
    pub fn kick(&self) {
        if !self.inner.state.lock().disposed {
            self.inner.runner.kick();
        }
    }

    /// A play session of the game ended.
    pub fn played(&self, game_id: &str, ended_at: &str) {
        let inner = &self.inner;
        if inner.state.lock().disposed {
            return;
        }
        let handled = inner
            .deps
            .library
            .get_game(game_id)
            .is_some_and(|game| inner.read_key(&game).is_some());
        if !handled {
            if inner.state.lock().deferred {
                inner.runner.kick();
            }
            return;
        }
        let ended = date_parse_ms(ended_at);
        let game_id = game_id.to_string();
        let inner = self.inner.clone();
        // PORT-NOTE: TS logged "could not note a play session" when this failed; here neither the record's read nor
        // its save can fail (a failed write goes to the record's own onSaveError), so only a panic is logged.
        let Some(runtime) = self.inner.runner.runtime() else {
            return;
        };
        runtime.spawn(crate::main_process::log_panic(
            self.inner.deps.log.clone(),
            async move {
                let table = inner.record.load().await;
                table.lock().entry(game_id).or_default().scan.played_at =
                    Some(ended.unwrap_or_else(now_ms));
                inner.record.save().await;
                inner.runner.kick();
            },
        ));
    }

    /// Signed out: the account's counts leave the cards (the "none" marks stay: they are no account's).
    pub fn signed_out(&self) {
        let inner = &self.inner;
        {
            let mut state = inner.state.lock();
            state.generation += 1;
            state.waiting = false;
        }
        inner.runner.clear_pause();
        let library = &inner.deps.library;
        let source = inner.provider.source();
        let ids: Vec<String> = library
            .games()
            .into_iter()
            .filter(|game| {
                inner.read_key(game).is_some()
                    && source_of(game, source).is_some_and(|from| from != STORE_ACHIEVEMENTS_NONE)
            })
            .map(|game| game.id)
            .collect();
        (inner.deps.announce)(library.clear_achievements(&ids, Some(source)));
        // Read again with the next account; the store's "none" answers stay.
        inner
            .record
            .change(|table| table.retain(|_, entry| entry.none == Some(true)));
    }

    pub fn dispose(&self) {
        self.inner.state.lock().disposed = true;
        self.inner.runner.dispose();
    }
}

pub fn create_store_scan(
    provider: Arc<dyn StoreAchievementsProvider>,
    deps: StoreScanDeps,
) -> StoreScan {
    let inner = Arc::new_cyclic(|weak: &Weak<StoreScanInner>| {
        let id = provider.id().to_string();
        let record = create_scan_record::<StoreScanEntry>(CreateScanRecordOptions {
            file: deps.cache_dir.join(format!("{id}-scans.json")),
            keep: {
                let library = deps.library.clone();
                Arc::new(move |game_id| library.get_game(game_id).is_some())
            },
            write: deps.write.clone(),
            on_save_error: {
                let log = deps.log.clone();
                let id = id.clone();
                Arc::new(move |err| {
                    log.warn(format!(
                        "{id}: could not save the achievements scan record: {}",
                        describe_error(err)
                    ))
                })
            },
        });
        let runner = create_scan_runner(ScanRunnerOptions {
            start_delay_ms: deps.start_delay_ms,
            kick_delay_ms: deps.kick_delay_ms,
            backoff_ms: deps.backoff_ms,
            pass: {
                // The scan owns its runner: the pass must not own the scan back.
                let weak = weak.clone();
                Arc::new(move || {
                    let weak = weak.clone();
                    async move {
                        match weak.upgrade() {
                            Some(inner) => inner.pass().await,
                            None => Ok(()),
                        }
                    }
                    .boxed()
                })
            },
            on_error: {
                let log = deps.log.clone();
                let id = id.clone();
                Arc::new(move |err| {
                    log.warn(format!(
                        "{id}: achievements scan failed: {}",
                        describe_error(err)
                    ))
                })
            },
        });
        StoreScanInner {
            provider: provider.clone(),
            deps: deps.clone(),
            state: Mutex::new(StoreScanState {
                disposed: false,
                generation: 0,
                waiting: false,
                deferred: false,
                unpark_pending: false,
            }),
            record,
            runner,
        }
    });
    StoreScan { inner }
}
