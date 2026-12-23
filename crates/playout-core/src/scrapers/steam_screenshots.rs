//! The screenshots of Steam games' store pages: each game's list and its thumbnails, downloaded in the background.
//! Port of `src/main/scrapers/steam-screenshots.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use futures::stream::{self, StreamExt};
use parking_lot::Mutex;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataSteamScreenshots, ScreenshotsProgress, SourceId,
    SteamScreenshot,
};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::AbortHandle;

use super::image_cache::ImageCache;
use super::screenshot_mirror::{MirrorEntry, ScreenshotMirror};
use super::steam_store::{
    describe_error, load_steam_app_details, steam_app_id_of, steam_screenshots_of, SteamAppDetails,
};
use super::types::MediaPolicy;
use crate::achievements::scan_scheduler::date_parse_ms;
use crate::logger::Logger;
use crate::main_process::catch_panic_async;
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};
use crate::util::ids::hash_short;
use crate::util::text::js_trim;

/// A Steam game's screenshot list is read from the store again after this long.
pub const STEAM_SCREENSHOTS_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Steam (or its CDN) failing this many games in a row ends the pass; the rest are downloaded next run.
const FAILURES_BEFORE_STOP: u32 = 5;
/// A thumbnail failing this many passes is given up until the list is refreshed.
const THUMBNAIL_ATTEMPTS: i64 = 3;
/// 'screenshots:progress' at most this often (plus the first and last report of a pass).
const PROGRESS_INTERVAL_MS: i64 = 500;
/// Thumbnails downloaded at once from the Drive mirror (Steam's CDN stays one at a time).
const MIRROR_PARALLEL: usize = 6;
/// The mirror failing this many thumbnails in a row is left alone for the rest of the pass (Steam takes over).
const MIRROR_FAILURES_BEFORE_STOP: u32 = 10;
/// The mirror's manifest (about 25 MB parsed) is let go this long after the last pass that used it. Not at the end of
/// each pass: any library change kicks a pass, and a game whose list keeps failing makes each one a first-time setup
/// again, so freeing it at once would download the manifest from Drive on every library update.
pub const MIRROR_RELEASE_AFTER_MS: u64 = 5 * 60 * 1000;

/// A URL without its query (Steam adds `?t=<timestamp>`), to know a screenshot again after a refresh.
fn url_key(url: &str) -> String {
    url.split('?').next().unwrap_or("").to_lowercase()
}

/// The name a screenshot's saved thumbnail goes by: the screenshot itself, never its place in the list.
pub fn screenshot_key(shot: &SteamScreenshot) -> String {
    hash_short(&url_key(&shot.thumbnail))
}

/// The game's Steam app id when it is a Steam game whose store screenshots belong on its page; else `None`.
pub fn steam_screenshots_app_id(game: &Game) -> Option<i64> {
    if game.source != SourceId::Steam || game.remote.is_some() {
        return None;
    }
    steam_app_id_of(game)
}

/// Whether a Steam game's store screenshots are due: never read, a month old, or a thumbnail not saved yet.
pub fn steam_screenshots_due(game: &Game, now: i64) -> bool {
    if steam_screenshots_app_id(game).is_none() {
        return false;
    }
    let Some(record) = &game.metadata.steam_screenshots else {
        return true;
    };
    list_stale(record, now) || record.items.iter().any(is_unsaved)
}

fn is_saved(item: &SteamScreenshot) -> bool {
    item.local.as_deref().is_some_and(|local| !local.is_empty())
}

/// Neither saved nor given up.
fn is_unsaved(item: &SteamScreenshot) -> bool {
    !is_saved(item) && item.missing != Some(true)
}

fn list_stale(record: &GameMetadataSteamScreenshots, now: i64) -> bool {
    date_parse_ms(&record.updated_at).is_none_or(|at| now - at >= STEAM_SCREENSHOTS_TTL_MS)
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A fresh list, keeping the saved thumbnails of the screenshots it still has.
pub fn merge_screenshot_list(
    fresh: &[SteamScreenshot],
    saved: Option<&[SteamScreenshot]>,
) -> Vec<SteamScreenshot> {
    let by_key: HashMap<String, &SteamScreenshot> = saved
        .unwrap_or(&[])
        .iter()
        .map(|s| (url_key(&s.thumbnail), s))
        .collect();
    fresh
        .iter()
        .map(|s| {
            let mut shot = s.clone();
            if let Some(before) = by_key.get(&url_key(&s.thumbnail)) {
                if is_saved(before) {
                    shot.local = before.local.clone();
                }
            }
            shot
        })
        .collect()
}

/// What the service uses of the library (`games`, `getGame`, `applyMetadata`); LibraryService is one.
pub trait SteamScreenshotsLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    /// The one way the service uses applyMetadata:
    /// `applyMetadata(id, { metadata: { steamScreenshots } }, { overwrite: true, quiet: true })`.
    fn apply_steam_screenshots(&self, id: &str, record: GameMetadataSteamScreenshots);
}

impl SteamScreenshotsLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn apply_steam_screenshots(&self, id: &str, record: GameMetadataSteamScreenshots) {
        let _ = LibraryService::apply_metadata(
            self,
            id,
            ApplyMetadataUpdate {
                metadata: Some(GameMetadata {
                    steam_screenshots: Some(record),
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
}

/// `Pick<ImageCache, 'importSteamThumbnail' | 'pruneSteamThumbnails' | 'remove'>`; ImageCache is one.
#[async_trait]
pub trait SteamScreenshotsImageCache: Send + Sync {
    async fn import_steam_thumbnail(
        &self,
        game_id: &str,
        key: &str,
        url: &str,
        policy: Option<&MediaPolicy>,
    ) -> Option<String>;
    async fn prune_steam_thumbnails(
        &self,
        game_id: &str,
        keep: &HashSet<String>,
    ) -> anyhow::Result<()>;
    /// `remove(gameId)`: the game's whole folder.
    async fn remove(&self, game_id: &str) -> anyhow::Result<()>;
}

#[async_trait]
impl SteamScreenshotsImageCache for ImageCache {
    async fn import_steam_thumbnail(
        &self,
        game_id: &str,
        key: &str,
        url: &str,
        policy: Option<&MediaPolicy>,
    ) -> Option<String> {
        ImageCache::import_steam_thumbnail(self, game_id, key, url, policy).await
    }

    async fn prune_steam_thumbnails(
        &self,
        game_id: &str,
        keep: &HashSet<String>,
    ) -> anyhow::Result<()> {
        ImageCache::prune_steam_thumbnails(self, game_id, keep).await
    }

    async fn remove(&self, game_id: &str) -> anyhow::Result<()> {
        ImageCache::remove(self, game_id, None, None).await
    }
}

/// `(appId) => Promise<Pick<SteamAppDetails, 'screenshots'> | null>`.
pub type LoadDetails =
    Arc<dyn Fn(i64) -> BoxFuture<'static, anyhow::Result<Option<SteamAppDetails>>> + Send + Sync>;

pub struct SteamScreenshotsDeps {
    pub library: Arc<dyn SteamScreenshotsLibrary>,
    pub image_cache: Arc<dyn SteamScreenshotsImageCache>,
    pub emit: Arc<dyn Fn(ScreenshotsProgress) + Send + Sync>,
    /// A game's list or thumbnails were saved (the open game page updates from it).
    pub on_saved: Option<Arc<dyn Fn(&str, Vec<SteamScreenshot>) + Send + Sync>>,
    pub log: Logger,
    /// The Drive mirror of screenshot lists and thumbnails: the main source on a first-time setup (a pass with a game
    /// never read), Steam the backup for whatever it lacks or fails to give.
    pub mirror: Option<Arc<dyn ScreenshotMirror>>,
    /// Tests.
    pub load_details: Option<LoadDetails>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

/// One read of a game's list, shared by everyone who asks for it meanwhile.
type Reading = Shared<BoxFuture<'static, Result<Vec<SteamScreenshot>, Arc<anyhow::Error>>>>;

#[derive(Default)]
struct State {
    running: bool,
    again: bool,
    /// One store read per game at a time (the page and the pass may ask together).
    reading: HashMap<String, Reading>,
    /// The current pass's mirror (`None`: not a first-time setup, or the mirror failed too often).
    mirror: Option<Arc<dyn ScreenshotMirror>>,
    mirror_failed_in_row: u32,
    /// Lets the mirror's manifest go once no pass has used it for a while.
    release_timer: Option<AbortHandle>,
    /// Bumped whenever the wait is cancelled: a timer that had already fired then knows it no longer counts.
    release_id: u64,
}

impl State {
    fn cancel_release(&mut self) {
        self.release_id += 1;
        if let Some(timer) = self.release_timer.take() {
            timer.abort();
        }
    }
}

struct Inner {
    library: Arc<dyn SteamScreenshotsLibrary>,
    image_cache: Arc<dyn SteamScreenshotsImageCache>,
    emit: Arc<dyn Fn(ScreenshotsProgress) + Send + Sync>,
    on_saved: Option<Arc<dyn Fn(&str, Vec<SteamScreenshot>) + Send + Sync>>,
    log: Logger,
    mirror: Option<Arc<dyn ScreenshotMirror>>,
    load_details: LoadDetails,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    disposed: AtomicBool,
    state: Mutex<State>,
    /// `State::running`, for those who wait for it to end.
    running: watch::Sender<bool>,
    /// The runtime the service was made in.
    made_in: Option<Handle>,
}

/// PORT-NOTE: a pass is a spawned task, so the service must be made (or `kick` called) inside the tokio runtime.
pub struct SteamScreenshotsService {
    inner: Arc<Inner>,
}

pub fn create_steam_screenshots(deps: SteamScreenshotsDeps) -> SteamScreenshotsService {
    SteamScreenshotsService {
        inner: Arc::new(Inner {
            library: deps.library,
            image_cache: deps.image_cache,
            emit: deps.emit,
            on_saved: deps.on_saved,
            log: deps.log,
            mirror: deps.mirror,
            load_details: deps.load_details.unwrap_or_else(|| {
                Arc::new(|app_id: i64| async move { load_steam_app_details(app_id).await }.boxed())
            }),
            now: deps
                .now
                .unwrap_or_else(|| Arc::new(|| Utc::now().timestamp_millis())),
            disposed: AtomicBool::new(false),
            state: Mutex::new(State::default()),
            running: watch::Sender::new(false),
            made_in: Handle::try_current().ok(),
        }),
    }
}

impl SteamScreenshotsService {
    /// Download what is due for every Steam game (its screenshot list, then each thumbnail); a call while a pass runs
    /// makes it look again when it ends, so a pass never runs twice at once.
    pub fn kick(&self) {
        if self.inner.is_disposed() {
            return;
        }
        let Some(runtime) = self.inner.runtime() else {
            return;
        };
        {
            let mut state = self.inner.state.lock();
            if state.running {
                state.again = true;
                return;
            }
            state.running = true;
            self.inner.running.send_replace(true);
        }
        let inner = self.inner.clone();
        runtime.spawn(async move { inner.run_passes().await });
    }

    /// A Steam game's screenshots for its page: the saved list, else (or when a month old) read from Steam now.
    pub async fn for_game(&self, game_id: &str) -> Option<Vec<SteamScreenshot>> {
        let inner = &self.inner;
        let game = inner.library.get_game(game_id)?;
        let app_id = steam_screenshots_app_id(&game)?;
        let record = game.metadata.steam_screenshots.as_ref();
        if let Some(record) = record.filter(|record| !list_stale(record, inner.now())) {
            return Some(record.items.clone());
        }
        match inner.read_list(&game, app_id).await {
            Ok(items) => Some(items),
            Err(err) => {
                inner.log.debug(format!(
                    "screenshots of {} failed: {}",
                    game.title,
                    describe_error(&err)
                ));
                record.map(|record| record.items.clone())
            }
        }
    }

    /// Resolves once no pass is running (tests).
    pub async fn idle(&self) {
        // The sender lives as long as the service: the wait cannot fail.
        let _ = self
            .inner
            .running
            .subscribe()
            .wait_for(|running| !running)
            .await;
    }

    /// Let the mirror's manifest go now, unless a pass uses it (the main window parked: window_park.rs).
    pub fn trim(&self) {
        {
            let mut state = self.inner.state.lock();
            if state.running || state.release_timer.is_none() {
                return;
            }
            state.cancel_release();
        }
        if let Some(mirror) = &self.inner.mirror {
            mirror.release();
        }
    }

    pub fn dispose(&self) {
        {
            // Under the lock: a pass ending now either sees this or has its timer cancelled here.
            let mut state = self.inner.state.lock();
            self.inner.disposed.store(true, Ordering::SeqCst);
            state.cancel_release();
        }
        if let Some(mirror) = &self.inner.mirror {
            mirror.release();
        }
    }

    /// Whether the wait to let the manifest go is on (`vi.getTimerCount()`).
    #[cfg(test)]
    pub(crate) fn release_pending(&self) -> bool {
        self.inner.state.lock().release_timer.is_some()
    }
}

impl Inner {
    fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    /// The runtime to start a task on: the one of this thread, else the one the service was made in (the library's
    /// changes may be told from a thread of their own, outside any runtime).
    fn runtime(&self) -> Option<Handle> {
        Handle::try_current().ok().or_else(|| self.made_in.clone())
    }

    fn release_later(self: &Arc<Self>, used: Arc<dyn ScreenshotMirror>) {
        let mut state = self.state.lock();
        state.cancel_release();
        if self.is_disposed() {
            return;
        }
        let id = state.release_id;
        let inner = Arc::downgrade(self);
        // Made here, not in the task: the wait starts now, not when the task first runs.
        let wait = tokio::time::sleep(Duration::from_millis(MIRROR_RELEASE_AFTER_MS));
        let timer = tokio::spawn(async move {
            wait.await;
            if let Some(inner) = inner.upgrade() {
                let mut state = inner.state.lock();
                if state.release_id != id {
                    return;
                }
                state.release_timer = None;
            }
            used.release();
        });
        state.release_timer = Some(timer.abort_handle());
    }

    async fn mirrored(&self, app_id: i64) -> Option<MirrorEntry> {
        let mirror = self.state.lock().mirror.clone()?;
        match mirror.for_app(app_id).await {
            Ok(entry) => entry,
            Err(err) => {
                self.log.debug(format!(
                    "screenshot mirror failed for {app_id}: {}",
                    describe_error(&err)
                ));
                None
            }
        }
    }

    fn save(&self, game_id: &str, items: &[SteamScreenshot], updated_at: String) {
        if self.library.get_game(game_id).is_none() {
            return;
        }
        // Quiet: one game page at a time cares, told through on_saved; a library-wide change per game would not do.
        self.library.apply_steam_screenshots(
            game_id,
            GameMetadataSteamScreenshots {
                items: items.to_vec(),
                updated_at,
            },
        );
        if let Some(on_saved) = &self.on_saved {
            on_saved(game_id, items.to_vec());
        }
    }

    /// A list merged with what the library has saved for the game now, and saved.
    fn save_list(&self, game: &Game, fresh: &[SteamScreenshot]) -> Vec<SteamScreenshot> {
        let latest = self.library.get_game(&game.id);
        let record = latest
            .as_ref()
            .unwrap_or(game)
            .metadata
            .steam_screenshots
            .as_ref();
        let items = merge_screenshot_list(fresh, record.map(|r| r.items.as_slice()));
        self.save(&game.id, &items, iso(self.now()));
        items
    }

    /// Read the game's list from Steam's store and save it (keeping thumbnails already saved). Fails when Steam does.
    async fn read_list(
        self: &Arc<Self>,
        game: &Game,
        app_id: i64,
    ) -> anyhow::Result<Vec<SteamScreenshot>> {
        let reading = {
            let mut state = self.state.lock();
            match state.reading.get(&game.id) {
                Some(pending) => pending.clone(),
                None => {
                    let inner = self.clone();
                    let game = game.clone();
                    let id = game.id.clone();
                    let task: Reading = async move {
                        let read = async {
                            let data = (inner.load_details)(app_id).await?;
                            let fresh = data
                                .as_ref()
                                .map(|data| steam_screenshots_of(data))
                                .unwrap_or_default();
                            anyhow::Ok(inner.save_list(&game, &fresh))
                        };
                        let result = crate::main_process::caught(read).await.map_err(Arc::new);
                        inner.state.lock().reading.remove(&game.id);
                        result
                    }
                    .boxed()
                    .shared();
                    state.reading.insert(id, task.clone());
                    // A promise runs on without a reader: a page that goes away meanwhile neither loses the list
                    // nor leaves the store's queue held by a request nobody polls.
                    if let Some(runtime) = self.runtime() {
                        crate::main_process::spawn_awaited_on(&runtime, task.clone());
                    }
                    task
                }
            }
        };
        reading.await.map_err(|err| match Arc::try_unwrap(err) {
            Ok(err) => err,
            // Shared with another reader: the described text is all either of them uses.
            Err(shared) => anyhow::anyhow!(describe_error(&*shared)),
        })
    }

    /// From the mirror when it still serves; the saved thumbnail's URL.
    async fn from_drive(&self, game_id: &str, key: &str, drive_id: &str) -> Option<String> {
        if self.is_disposed() {
            return None;
        }
        let mirror = self.state.lock().mirror.clone()?;
        let policy = MediaPolicy {
            image_only: Some(true),
            retries: Some(1),
            ..Default::default()
        };
        let local = self
            .image_cache
            .import_steam_thumbnail(game_id, key, &mirror.file_url(drive_id), Some(&policy))
            .await
            .filter(|local| !local.is_empty());
        let mut state = self.state.lock();
        if local.is_some() {
            state.mirror_failed_in_row = 0;
        } else if state.mirror.is_some() {
            state.mirror_failed_in_row += 1;
            if state.mirror_failed_in_row >= MIRROR_FAILURES_BEFORE_STOP {
                self.log.info(
                    "Steam screenshots: the Drive mirror is failing; Steam takes over for this pass",
                );
                state.mirror = None;
            }
        }
        local
    }

    /// From Steam's CDN; false when it did not answer.
    async fn from_steam(&self, game_id: &str, item: &mut SteamScreenshot) -> bool {
        let failed_here = Arc::new(AtomicBool::new(false));
        let policy = MediaPolicy {
            on_network_error: Some(Arc::new({
                let failed_here = failed_here.clone();
                move |_url: &str, _status| failed_here.store(true, Ordering::SeqCst)
            })),
            ..Default::default()
        };
        let local = self
            .image_cache
            .import_steam_thumbnail(
                game_id,
                &screenshot_key(item),
                &item.thumbnail,
                Some(&policy),
            )
            .await
            .filter(|local| !local.is_empty());
        if local.is_some() {
            item.local = local;
            item.failures = None;
            return true;
        }
        if failed_here.load(Ordering::SeqCst) {
            let failures = item.failures.unwrap_or(0) + 1;
            item.failures = Some(failures);
            if failures >= THUMBNAIL_ATTEMPTS {
                item.missing = Some(true);
            }
            return false;
        }
        // The CDN answered: there is no such file.
        item.missing = Some(true);
        true
    }

    /// One game: its list when due, then every thumbnail not saved yet, each under its screenshot's own name. The
    /// first network failure ends the game's turn (the rest wait for the next pass); a thumbnail failing
    /// THUMBNAIL_ATTEMPTS passes is given up. False when Steam or its CDN did not answer.
    async fn download(self: &Arc<Self>, game: &Game, app_id: i64) -> anyhow::Result<bool> {
        let record = game.metadata.steam_screenshots.as_ref();
        let from_mirror = self.mirrored(app_id).await.unwrap_or_default();
        let mirrored_list = from_mirror.list.unwrap_or_default();
        let (refreshed, mut out) = match record {
            None if !mirrored_list.is_empty() => {
                // Never read: the mirror's list stands in for the store read (Steam refreshes it once a month as
                // usual).
                let fresh: Vec<SteamScreenshot> =
                    mirrored_list.iter().map(|s| s.screenshot()).collect();
                (true, self.save_list(game, &fresh))
            }
            Some(record) if !list_stale(record, self.now()) => (false, record.items.clone()),
            _ => (true, self.read_list(game, app_id).await?),
        };
        // The mirrored thumbnails: the manifest's, else the game folder's own files (named by key).
        let mut drive_by_key = from_mirror.files;
        for s in &mirrored_list {
            if let Some(drive) = s.drive.as_ref().filter(|drive| !drive.is_empty()) {
                drive_by_key.insert(screenshot_key(&s.screenshot()), drive.clone());
            }
        }
        let mut network_failed = false;
        let mut changed = false;

        // The mirror first, several at once; then Steam's CDN one at a time for whatever is left.
        let queue: Vec<(usize, String, String)> = out
            .iter()
            .enumerate()
            .filter(|(_, item)| is_unsaved(item))
            .filter_map(|(index, item)| {
                let key = screenshot_key(item);
                let drive_id = drive_by_key.get(&key)?.clone();
                Some((index, key, drive_id))
            })
            .collect();
        let mut downloads: Vec<BoxFuture<'_, (usize, Option<String>)>> =
            Vec::with_capacity(queue.len());
        for (index, key, drive_id) in &queue {
            downloads.push(
                async move { (*index, self.from_drive(&game.id, key, drive_id).await) }.boxed(),
            );
        }
        let mut landed = stream::iter(downloads).buffer_unordered(MIRROR_PARALLEL);
        while let Some((index, local)) = landed.next().await {
            if local.is_some() {
                changed = true;
                out[index].local = local;
                out[index].failures = None;
            }
        }
        drop(landed);
        for item in &mut out {
            if self.is_disposed() || network_failed {
                break;
            }
            if !is_unsaved(item) {
                continue;
            }
            network_failed = !self.from_steam(&game.id, item).await;
            changed = true;
        }
        let Some(current) = self.library.get_game(&game.id) else {
            // Removed while its thumbnails were downloading: nothing may stay behind.
            self.image_cache.remove(&game.id).await?;
            return Ok(true);
        };
        if changed {
            let updated_at = current
                .metadata
                .steam_screenshots
                .map_or_else(|| iso(self.now()), |record| record.updated_at);
            self.save(&game.id, &out, updated_at);
        }
        // A refreshed list: the thumbnails of screenshots Steam no longer shows go.
        if refreshed {
            let keep: HashSet<String> = out
                .iter()
                .filter(|s| is_saved(s))
                .map(screenshot_key)
                .collect();
            self.image_cache
                .prune_steam_thumbnails(&game.id, &keep)
                .await?;
        }
        Ok(!network_failed)
    }

    async fn pass(self: &Arc<Self>) {
        let at = self.now();
        let due: Vec<Game> = self
            .library
            .games()
            .into_iter()
            .filter(|game| steam_screenshots_due(game, at))
            .collect();
        if due.is_empty() || self.is_disposed() {
            return;
        }
        self.log.info(format!(
            "Steam screenshots: downloading for {} game(s)",
            due.len()
        ));
        // A first-time setup (a game never read) takes what it can from the Drive mirror. `used` is released after
        // the pass even when failures switch the state's mirror off part-way through.
        let first_time = due.iter().any(|g| g.metadata.steam_screenshots.is_none());
        let used = self.mirror.clone().filter(|_| first_time);
        {
            let mut state = self.state.lock();
            state.mirror = used.clone();
            state.mirror_failed_in_row = 0;
            // The manifest this pass needs stays (a pass close behind the last one does not download it again).
            if used.is_some() {
                state.cancel_release();
            }
        }
        if used.is_some() {
            self.log
                .info("Steam screenshots: first-time setup, using the Drive mirror");
        }
        // The TS `finally`: also when the pass panics.
        let downloaded = catch_panic_async(self.download_all(&due)).await;
        if let Some(used) = used {
            self.release_later(used);
        }
        self.state.lock().mirror = None;
        if !self.is_disposed() {
            (self.emit)(ScreenshotsProgress::default());
        }
        match downloaded {
            Ok(downloaded) => self.log.info(format!(
                "Steam screenshots: {downloaded} of {} game(s) done",
                due.len()
            )),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// The games of a pass, one after the other; how many are done.
    async fn download_all(self: &Arc<Self>, due: &[Game]) -> usize {
        let mut last_report = 0;
        let mut failed_in_row = 0;
        let mut downloaded = 0;
        for (index, stale) in due.iter().enumerate() {
            if self.is_disposed() {
                break;
            }
            let game = self.library.get_game(&stale.id);
            let t = Utc::now().timestamp_millis();
            if index == 0 || t - last_report >= PROGRESS_INTERVAL_MS {
                last_report = t;
                (self.emit)(ScreenshotsProgress {
                    done: index as i64,
                    total: due.len() as i64,
                    current: game.as_ref().map(shown_title).filter(|t| !t.is_empty()),
                });
            }
            let Some(game) = game else { continue };
            if !steam_screenshots_due(&game, self.now()) {
                continue;
            }
            let Some(app_id) = steam_screenshots_app_id(&game) else {
                continue;
            };
            let ok = self.download(&game, app_id).await.unwrap_or_else(|err| {
                self.log.debug(format!(
                    "screenshots of {} failed: {}",
                    game.title,
                    describe_error(&err)
                ));
                false
            });
            if ok {
                failed_in_row = 0;
                downloaded += 1;
            } else {
                failed_in_row += 1;
                if failed_in_row >= FAILURES_BEFORE_STOP {
                    self.log.info(
                        "Steam screenshots: Steam is not answering; the rest are downloaded next run",
                    );
                    break;
                }
            }
        }
        downloaded
    }

    async fn run_passes(self: Arc<Self>) {
        loop {
            self.state.lock().again = false;
            if let Err(panic) = catch_panic_async(self.pass()).await {
                self.log
                    .error_with("Steam screenshots pass failed", panic_text(&*panic));
            }
            let mut state = self.state.lock();
            if !state.again || self.is_disposed() {
                state.running = false;
                self.running.send_replace(false);
                return;
            }
        }
    }
}

/// What a panic said.
fn panic_text(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&'static str>().copied())
        .unwrap_or("panic")
}

/// `game.user.titleOverride?.trim() || game.title`.
fn shown_title(game: &Game) -> String {
    game.user
        .title_override
        .as_deref()
        .map(js_trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(&game.title)
        .to_string()
}
