//! Compress games automatically (Settings › Convert, `library.autoCompressGames`, off by default): a PC game that has
//! just finished installing is compressed with the game page's Upgrade › Compress game (the upgrades service's
//! 'compress' action: Windows compact.exe, XPRESS8K), one game at a time.
//!
//! What counts as "just finished installing":
//! - the install tracker's end ('install:progress' done: the same signal as the "installed" toast);
//! - a game of the library going from not installed to installed, in a store already scanned in this run (installed
//!   straight in its store), when its install folder was made after PlayOut last saw the game installed (or after
//!   this run started): a reinstall, not a store that briefly lost sight of an old install;
//! - a game new to the library, already installed, found by a later scan of a store that was scanned before in this
//!   run, when its install folder was made after that first scan (not a drive with old games plugged in later).
//!
//! A store's first scan of the run is not an install: a new store account, or the start of PlayOut, brings games that
//! were installed long ago. Games installed while PlayOut was closed are therefore left as they are.
//! A snapshot of every PC game's installed state is kept from the start, whether the setting is on or off, so
//! switching it on never sweeps the games installed before.
//! ROM and emulated games (Trim Games covers them), games of another PC, and what the Compress action itself refuses
//! (a drive or folder it cannot compress, already compressed or partly so) are left as they are, and so are games
//! with anti-cheat (the Upgrade menu warns of a ban risk before compressing those; nothing does it unasked).
//!
//! A game waits (checked again every minute, for at most a day; then it is left as it is) while a game is running,
//! while its store still installs, downloads or updates it, while the Emulation folder moves, while a Convert run or
//! another upgrade runs, and until its folder has stopped changing for a few minutes (stores other than Steam give no
//! reliable "still writing" signal; this also leaves the player time to start the game first). While its compress
//! runs, a game started from PlayOut or Steam writing into the folder stops it; it is tried again later. Games
//! started outside PlayOut are not seen. The queue lives in memory: a game PlayOut closed on before its turn is not
//! compressed later.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{Game, SourceId};
use playout_shared::upgrades::{CompressStateState, UpgradeAction, UpgradeId, UpgradeStatus};
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use super::compress::DEFAULT_COMPRESS_ALGORITHM;
use super::service::{UpgradeStatusOptions, UpgradesService};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::main_process::catch_panic_async;
use crate::services::library_service::LibraryService;

/// How often a waiting game is looked at again.
const RETRY_MS: u64 = 60_000;
/// A game that has waited this long is given up (it stays uncompressed; Upgrade › Compress game is still there).
const MAX_WAIT_MS: i64 = 24 * 60 * 60_000;
/// How often the running compress is checked.
const POLL_MS: u64 = 2_000;
/// How long a game's folder must stay the same (and its newest file this old) before it is compressed.
const SETTLE_MS: i64 = 5 * 60_000;

/// A folder's files at one moment (auto_compress_checks folder_activity).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FolderActivity {
    pub files: i64,
    pub bytes: i64,
    /// The newest file change (ms since 1970, with a fraction).
    pub newest: f64,
}

/// The library as this service reads it (TS `{ getGame(id); games() }`).
pub trait AutoCompressLibrary: Send + Sync {
    fn get_game(&self, id: &str) -> Option<Game>;
    fn games(&self) -> Vec<Game>;
}

impl AutoCompressLibrary for LibraryService {
    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }
}

/// The upgrades service as this service uses it (TS `Pick<UpgradesService, 'upgradeStatus' | 'runUpgrade' |
/// 'busyFor' | 'cancelUpgrade'>`).
#[async_trait]
pub trait AutoCompressUpgrades: Send + Sync {
    async fn upgrade_status(
        &self,
        game_id: &str,
        opts: Option<UpgradeStatusOptions>,
    ) -> anyhow::Result<UpgradeStatus>;
    async fn run_upgrade(
        &self,
        game_id: &str,
        action: UpgradeAction,
    ) -> anyhow::Result<UpgradeStatus>;
    fn busy_for(&self, game_id: &str) -> Option<UpgradeId>;
    async fn cancel_upgrade(&self, game_id: &str);
}

#[async_trait]
impl AutoCompressUpgrades for UpgradesService {
    async fn upgrade_status(
        &self,
        game_id: &str,
        opts: Option<UpgradeStatusOptions>,
    ) -> anyhow::Result<UpgradeStatus> {
        UpgradesService::upgrade_status(self, game_id, opts).await
    }

    async fn run_upgrade(
        &self,
        game_id: &str,
        action: UpgradeAction,
    ) -> anyhow::Result<UpgradeStatus> {
        UpgradesService::run_upgrade(self, game_id, action).await
    }

    fn busy_for(&self, game_id: &str) -> Option<UpgradeId> {
        UpgradesService::busy_for(self, game_id)
    }

    async fn cancel_upgrade(&self, game_id: &str) {
        UpgradesService::cancel_upgrade(self, game_id).await;
    }
}

/// A question about one game, answered with a reason (for the log) or None.
pub type GameReasonFn = Arc<dyn Fn(&Game) -> BoxFuture<'static, Option<String>> + Send + Sync>;

pub struct AutoCompressDeps {
    /// Settings › Convert › Compress games automatically.
    pub enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    pub library: Arc<dyn AutoCompressLibrary>,
    pub upgrades: Arc<dyn AutoCompressUpgrades>,
    /// Why no game can be compressed now (a game running, the Emulation folder moving, a Convert run or upgrade),
    /// else None.
    pub busy_reason: Arc<dyn Fn() -> BoxFuture<'static, Option<String>> + Send + Sync>,
    /// Why this game cannot be compressed yet (its store still installs or updates it), else None.
    pub game_wait_reason: GameReasonFn,
    /// While the game is compressed: why to stop and try later (a game started, its store writes into it), else
    /// None.
    pub stop_reason: GameReasonFn,
    /// The folder's files now; None when it cannot be read.
    pub folder_activity:
        Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<FolderActivity>> + Send + Sync>,
    /// When the folder was made (ms since 1970); None when unknown.
    pub folder_created_at: Arc<dyn Fn(&Path) -> BoxFuture<'static, Option<i64>> + Send + Sync>,
    pub log: Logger,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Tests: the timings.
    pub retry_ms: Option<u64>,
    pub max_wait_ms: Option<i64>,
    pub poll_ms: Option<u64>,
    pub settle_ms: Option<i64>,
}

/// A PC game of this PC: the kind the Upgrade menu (and its Compress game) is offered for.
fn pc_game(game: &Game) -> bool {
    game.source != SourceId::Rom && game.remote.is_none()
}

/// The game's install folder (`!game.installDir`: an empty one is none).
fn install_dir(game: &Game) -> Option<&Path> {
    game.install_dir
        .as_deref()
        .filter(|dir| !dir.is_empty())
        .map(Path::new)
}

/// A reason given (an empty text is none, as in TS).
fn given(reason: Option<String>) -> Option<String> {
    reason.filter(|reason| !reason.is_empty())
}

#[derive(Clone, Copy)]
struct Entry {
    queued_at: i64,
    /// The install folder must have been made at or after this time (ms since 1970); None: no such check.
    made_after: Option<i64>,
}

/// What one game's turn came to.
enum Turn {
    Done,
    /// It waits, with the reason.
    Wait(String),
}

struct Settle {
    activity: FolderActivity,
    since: i64,
}

#[derive(Default)]
struct State {
    /// Every PC game's installed state when last looked at (kept whether the setting is on or off).
    installed: HashMap<String, bool>,
    /// When each game was last seen installed in this run.
    seen_installed_at: HashMap<String, i64>,
    /// Sources fully scanned at least once in this run, with when that first scan ended.
    scanned: HashMap<SourceId, i64>,
    /// Waiting games.
    queue: IndexMap<String, Entry>,
    /// Each queued game's folder as last looked at, and since when it is like that.
    settle: HashMap<String, Settle>,
    /// Games whose compress was stopped here (a game started...): their 'partial' state is this run's, so it goes on.
    resumable: HashSet<String>,
    /// The game being looked at or compressed now.
    current: Option<String>,
    /// A compress started here runs for `current`.
    compress_running: bool,
    pumping: bool,
    /// A game was queued while a pump ran: the next pump comes right after it.
    dirty: bool,
    /// The next pump's timer, while it runs, and its number (a timer that was replaced never pumps).
    timer: Option<AbortHandle>,
    timer_id: u64,
}

impl State {
    /// The game leaves the queue, with all that is remembered about its wait.
    fn drop_game(&mut self, game_id: &str) {
        self.queue.shift_remove(game_id);
        self.settle.remove(game_id);
        self.resumable.remove(game_id);
    }

    fn stop_timer(&mut self) {
        self.timer_id += 1;
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
    }
}

struct Inner {
    deps: AutoCompressDeps,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    retry_ms: u64,
    max_wait_ms: i64,
    poll_ms: u64,
    settle_ms: i64,
    started_at: i64,
    /// Where the pump runs: events that queue a game may come from a thread outside the runtime.
    runtime: Option<Handle>,
    disposed: AtomicBool,
    /// Never held across an await or a call into `deps`.
    state: Mutex<State>,
}

/// PORT-NOTE: the pump runs as a task of the tokio runtime the service was made on, else of the one it is called on
/// (TS: timers and promises of the one event loop).
pub struct AutoCompressService {
    inner: Arc<Inner>,
}

pub fn create_auto_compress_service(deps: AutoCompressDeps) -> AutoCompressService {
    let now = deps
        .now
        .clone()
        .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
    let inner = Arc::new(Inner {
        retry_ms: deps.retry_ms.unwrap_or(RETRY_MS),
        max_wait_ms: deps.max_wait_ms.unwrap_or(MAX_WAIT_MS),
        poll_ms: deps.poll_ms.unwrap_or(POLL_MS),
        settle_ms: deps.settle_ms.unwrap_or(SETTLE_MS),
        started_at: now(),
        now,
        deps,
        runtime: Handle::try_current().ok(),
        disposed: AtomicBool::new(false),
        state: Mutex::new(State::default()),
    });
    inner.snapshot();
    AutoCompressService { inner }
}

impl Inner {
    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    fn title(&self, game_id: &str) -> String {
        self.deps
            .library
            .get_game(game_id)
            .map_or_else(|| game_id.to_string(), |game| game.title)
    }

    /// Looks at every PC game's installed state; gives those that went from not installed to installed.
    fn snapshot(&self) -> Vec<Game> {
        let games = self.deps.library.games();
        let t = (self.now)();
        let mut turned = Vec::new();
        let mut state = self.state.lock();
        for game in games {
            if !pc_game(&game) {
                continue;
            }
            let before = state.installed.insert(game.id.clone(), game.installed);
            if !game.installed {
                continue;
            }
            if before == Some(false) {
                // A game just turned installed keeps the time it was seen installed before (the folder must be
                // newer than it).
                turned.push(game);
            } else {
                state.seen_installed_at.insert(game.id, t);
            }
        }
        turned
    }

    /// The next pump comes in `ms` (instead of the one planned before).
    fn schedule(self: &Arc<Self>, state: &mut State, ms: u64) {
        if self.disposed() {
            return;
        }
        state.stop_timer();
        let Some(runtime) = self.runtime.clone().or_else(|| Handle::try_current().ok()) else {
            self.deps
                .log
                .error("Compress games automatically: no runtime to run on");
            return;
        };
        let id = state.timer_id;
        let this = self.clone();
        let task = runtime.spawn(async move {
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            {
                let mut state = this.state.lock();
                if state.timer_id != id {
                    return;
                }
                // From here on it is the pump's task, which nothing aborts.
                state.timer = None;
            }
            this.pump().await;
        });
        state.timer = Some(task.abort_handle());
    }

    fn add(self: &Arc<Self>, game_id: &str, why: &str, made_after: Option<i64>) {
        if self.disposed() || !(self.deps.enabled)() {
            return;
        }
        if self.state.lock().queue.contains_key(game_id) {
            return;
        }
        let Some(game) = self.deps.library.get_game(game_id).filter(pc_game) else {
            return;
        };
        let queued_at = (self.now)();
        let mut state = self.state.lock();
        // Asked again under the lock: another thread may have queued it, or dispose() come, meanwhile.
        if self.disposed() || state.queue.contains_key(game_id) {
            return;
        }
        state.queue.insert(
            game_id.to_string(),
            Entry {
                queued_at,
                made_after,
            },
        );
        state.settle.remove(game_id);
        self.deps.log.info(format!(
            "{}: installed ({why}); queued to be compressed",
            game.title
        ));
        if state.pumping {
            state.dirty = true;
        } else {
            self.schedule(&mut state, 0);
        }
    }

    async fn sleep(&self) {
        tokio::time::sleep(Duration::from_millis(self.poll_ms)).await;
    }

    /// Waits for the game's running compress to end. Stops it when `stop_reason` gives one (the reason is returned:
    /// the game is tried again later); None when it ended by itself or the player stopped it.
    async fn wait_for_end(&self, game: &Game) -> Option<String> {
        let upgrades = &self.deps.upgrades;
        loop {
            self.sleep().await;
            if self.disposed() || upgrades.busy_for(&game.id).is_none() {
                return None;
            }
            let Some(stop) = given((self.deps.stop_reason)(game).await) else {
                continue;
            };
            self.deps.log.info(format!(
                "{}: automatic compress stopped ({stop}); it is tried again later",
                game.title
            ));
            upgrades.cancel_upgrade(&game.id).await;
            while !self.disposed() && upgrades.busy_for(&game.id).is_some() {
                self.sleep().await;
            }
            return Some(stop);
        }
    }

    /// None once the folder has stayed the same for settle_ms, its newest file at least that old; else why not.
    async fn unsettled(&self, game: &Game, dir: &Path) -> Option<String> {
        let Some(activity) = (self.deps.folder_activity)(dir).await else {
            return Some(t_main("mainApp.autoCompressWait.folderMissing", None));
        };
        let t = (self.now)();
        let since = {
            let mut state = self.state.lock();
            match state.settle.get(&game.id) {
                Some(before) if before.activity == activity => before.since,
                _ => {
                    state
                        .settle
                        .insert(game.id.clone(), Settle { activity, since: t });
                    t
                }
            }
        };
        if t - since < self.settle_ms || t as f64 - activity.newest < self.settle_ms as f64 {
            return Some(t_main("mainApp.autoCompressWait.filesChanging", None));
        }
        None
    }

    fn skip(&self, title: &str, why: &str) -> Turn {
        self.deps
            .log
            .info(format!("{title}: not compressed automatically ({why})"));
        Turn::Done
    }

    /// One game's turn.
    async fn try_one(&self, game_id: &str, entry: Entry) -> anyhow::Result<Turn> {
        let deps = &self.deps;
        let game = deps.library.get_game(game_id);
        let title = game
            .as_ref()
            .map_or_else(|| game_id.to_string(), |game| game.title.clone());
        let Some(game) = game.filter(|game| pc_game(game) && game.installed) else {
            return Ok(self.skip(&title, "no longer installed"));
        };
        let Some(dir) = install_dir(&game) else {
            return Ok(self.skip(&title, "no longer installed"));
        };
        if let Some(wait) = given((deps.game_wait_reason)(&game).await) {
            return Ok(Turn::Wait(wait));
        }
        if let Some(made_after) = entry.made_after {
            // A folder older than that is an install from before (a store that lost sight of it, a drive plugged in).
            if (deps.folder_created_at)(dir)
                .await
                .is_some_and(|made| made < made_after)
            {
                return Ok(self.skip(&title, "installed before, not a new install"));
            }
        }
        if let Some(unsettled) = self.unsettled(&game, dir).await {
            return Ok(Turn::Wait(unsettled));
        }
        let status = deps
            .upgrades
            .upgrade_status(
                game_id,
                Some(UpgradeStatusOptions {
                    fresh_measure: Some(true),
                }),
            )
            .await?;
        if status.busy.is_some() {
            return Ok(Turn::Wait(t_main(
                "mainApp.autoCompressWait.upgradeRunning",
                None,
            )));
        }
        if let Some(blocked) = given(status.blocked) {
            if passing(&blocked) {
                return Ok(Turn::Wait(blocked));
            }
            return Ok(self.skip(&title, &blocked));
        }
        let risk: Vec<String> = status
            .risk
            .anti_cheat
            .into_iter()
            .chain(status.risk.tags)
            .collect();
        if !risk.is_empty() {
            return Ok(self.skip(
                &title,
                &format!(
                    "anti-cheat: {}; compress it from the Upgrade menu",
                    risk.join(", ")
                ),
            ));
        }
        if let Some(unavailable) = given(status.compress.unavailable) {
            return Ok(self.skip(&title, &unavailable));
        }
        let state = status.compress.state;
        let goes_on = match state {
            CompressStateState::None => true,
            CompressStateState::Partial => self.state.lock().resumable.contains(game_id),
            CompressStateState::Compressed => false,
        };
        if !goes_on {
            return Ok(self.skip(&title, &format!("already {}", state.as_str())));
        }
        deps.log.info(format!(
            "{title}: compressing automatically after its install"
        ));
        let action = UpgradeAction::Compress {
            algorithm: DEFAULT_COMPRESS_ALGORITHM,
        };
        if let Err(err) = deps.upgrades.run_upgrade(game_id, action).await {
            let message = err.to_string();
            if passing(&message) {
                return Ok(Turn::Wait(message));
            }
            return Err(err);
        }
        self.state.lock().compress_running = true;
        let stopped = self.wait_for_end(&game).await;
        let mut state = self.state.lock();
        state.compress_running = false;
        let Some(stopped) = stopped else {
            state.resumable.remove(game_id);
            return Ok(Turn::Done);
        };
        state.resumable.insert(game_id.to_string());
        state.settle.remove(game_id);
        Ok(Turn::Wait(stopped))
    }

    async fn pump(self: Arc<Self>) {
        if self.disposed() {
            return;
        }
        let enabled = (self.deps.enabled)();
        {
            let mut state = self.state.lock();
            if state.pumping {
                return;
            }
            if !enabled {
                if !state.queue.is_empty() {
                    self.deps.log.info(format!(
                        "Compress games automatically is off: {} game(s) left",
                        state.queue.len()
                    ));
                }
                state.queue.clear();
                state.settle.clear();
                return;
            }
            if state.queue.is_empty() {
                return;
            }
            state.pumping = true;
            state.dirty = false;
        }
        // A panic in one look must not leave the pump marked as running for good.
        let next = match catch_panic_async(self.look()).await {
            Ok(next) => next,
            Err(_) => {
                self.deps
                    .log
                    .error("Compress games automatically: a look at the queue failed");
                self.retry_ms
            }
        };
        let mut state = self.state.lock();
        state.current = None;
        state.compress_running = false;
        state.pumping = false;
        if !self.disposed() && !state.queue.is_empty() {
            let ms = if state.dirty { 0 } else { next };
            self.schedule(&mut state, ms);
        }
        state.dirty = false;
    }

    /// One look at the queue; gives when the next one is due (ms).
    async fn look(&self) -> u64 {
        // What holds every game back is asked once.
        let busy = given((self.deps.busy_reason)().await);
        let entries: Vec<(String, Entry)> = self
            .state
            .lock()
            .queue
            .iter()
            .map(|(id, entry)| (id.clone(), *entry))
            .collect();
        if let Some(busy) = busy {
            for (game_id, entry) in &entries {
                self.waited(game_id, *entry, &busy);
            }
            return self.retry_ms;
        }
        // The first game ready goes; the others keep their place and wait.
        for (game_id, entry) in &entries {
            if self.disposed() {
                return self.retry_ms;
            }
            self.state.lock().current = Some(game_id.clone());
            let turn = match self.try_one(game_id, *entry).await {
                Ok(turn) => turn,
                Err(err) => {
                    self.deps.log.warn(format!(
                        "{}: automatic compress failed: {err}",
                        self.title(game_id)
                    ));
                    Turn::Done
                }
            };
            self.state.lock().current = None;
            if self.disposed() {
                return self.retry_ms;
            }
            match turn {
                Turn::Done => {
                    self.state.lock().drop_game(game_id);
                    // The next game right away (one at a time).
                    return 0;
                }
                Turn::Wait(reason) => self.waited(game_id, *entry, &reason),
            }
        }
        self.retry_ms
    }

    /// A game that has waited too long is given up.
    fn waited(&self, game_id: &str, entry: Entry, reason: &str) {
        let title = self.title(game_id);
        if (self.now)() - entry.queued_at >= self.max_wait_ms {
            self.deps.log.info(format!(
                "{title}: not compressed automatically (waited too long: {reason})"
            ));
            self.state.lock().drop_game(game_id);
        } else {
            self.deps
                .log
                .debug(format!("{title}: compress waits ({reason})"));
        }
    }
}

/// Blocked reasons of the Upgrade menu that pass (the game closes, its folder comes back): the game waits.
fn passing(reason: &str) -> bool {
    [
        "mainUpgrades.blocked.closeGame",
        "mainUpgrades.blocked.folderMissing",
        "mainUpgrades.alreadyRunning",
    ]
    .iter()
    .any(|key| t_main(key, None) == reason)
}

impl AutoCompressService {
    /// The install tracker says the game finished installing ('install:progress' done).
    pub fn install_finished(&self, game_id: &str) {
        self.inner.add(game_id, "install finished", None);
    }

    /// The library changed: games that went from not installed to installed are queued.
    pub fn library_changed(&self) {
        let inner = &self.inner;
        for game in inner.snapshot() {
            let made_after = {
                let state = inner.state.lock();
                // A store's first scan of the run is not an install (games installed long ago, or while PlayOut was
                // closed).
                if !state.scanned.contains_key(&game.source) {
                    continue;
                }
                state
                    .seen_installed_at
                    .get(&game.id)
                    .copied()
                    .unwrap_or(inner.started_at)
            };
            inner.add(&game.id, "now installed", Some(made_after));
        }
    }

    /// A scan added games the library did not have (scan_service on_new_games).
    pub fn new_games(&self, source: SourceId, game_ids: &[String]) {
        let inner = &self.inner;
        // Recorded either way, so the snapshot knows them.
        inner.snapshot();
        let first_scan = inner.state.lock().scanned.get(&source).copied();
        let Some(first_scan) = first_scan.filter(|_| source != SourceId::Rom) else {
            return;
        };
        for id in game_ids {
            let installed = inner
                .deps
                .library
                .get_game(id)
                .is_some_and(|game| game.installed);
            if installed {
                inner.add(id, "new installed game", Some(first_scan));
            }
        }
    }

    /// A full scan of the source ended (scan_service on_source_scanned): its later new games are new installs.
    pub fn source_scanned(&self, source: SourceId) {
        let now = (self.inner.now)();
        self.inner.state.lock().scanned.entry(source).or_insert(now);
    }

    /// Whether the game's running upgrade is a compress started here (Play's refusal says so).
    pub fn compressing(&self, game_id: &str) -> bool {
        let state = self.inner.state.lock();
        state.compress_running && state.current.as_deref() == Some(game_id)
    }

    /// Game ids waiting their turn, the running one first (tests, logs).
    pub fn pending(&self) -> Vec<String> {
        let state = self.inner.state.lock();
        let current = state.current.iter();
        let waiting = state
            .queue
            .keys()
            .filter(|id| Some(*id) != state.current.as_ref());
        current.chain(waiting).cloned().collect()
    }

    pub fn dispose(&self) {
        self.inner.disposed.store(true, Ordering::SeqCst);
        let mut state = self.inner.state.lock();
        state.stop_timer();
        state.queue.clear();
        state.settle.clear();
    }
}
