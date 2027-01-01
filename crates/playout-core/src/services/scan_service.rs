//! Scanning the sources of installed games into the library (port of `src/main/services/scan-service.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use futures::future::{join_all, BoxFuture, Shared};
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::types::{
    ArtKind, ClientInfo, Game, PlayOutEvent, ScanProgress, ScanProgressPhase, ScanResult, Settings,
    SourceId, SourceStatus,
};

use super::library_service::{LibraryService, MergeScanOptions};
use crate::emulation::ps3_installed::{is_installed_ps3_game, unreadable_installed_ps3_games};
use crate::events::EventBus;
use crate::logger::Logger;
use crate::main_process::{catch_panic, catch_panic_async, spawn_awaited};
use crate::providers::types::{GameProvider, ProviderRegistry, ScanContext};
use crate::scrapers::types::{ArtSeed, EnqueueOptions, MetadataService};
use crate::store::library_store::SourceStatePatch;
use crate::store::settings_store::SettingsStore;
use crate::util::fs::{behind_lost_link, is_directory, path_exists};
use crate::util::paths::{is_inside, resolve};

/// Whether a folder is there.
pub type IsDirectoryFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, bool> + Send + Sync>;

/// The part of the metadata service a scan uses: `metadata.enqueue(gameIds, options)`.
///
/// PORT-NOTE: the TS dependency was the whole `MetadataService`, of which only `enqueue` is called; the tests gave an
/// object with that one method. The narrow trait keeps that seam.
pub trait ScanMetadata: Send + Sync {
    fn enqueue(&self, game_ids: &[String], options: EnqueueOptions);
}

impl ScanMetadata for MetadataService {
    fn enqueue(&self, game_ids: &[String], options: EnqueueOptions) {
        let _ = MetadataService::enqueue(self, game_ids, Some(options));
    }
}

pub struct ScanDeps {
    pub providers: Arc<ProviderRegistry>,
    pub library: Arc<LibraryService>,
    pub settings: Arc<SettingsStore>,
    pub events: Arc<EventBus>,
    pub metadata: Arc<dyn ScanMetadata>,
    pub resources_dir: PathBuf,
    pub log: Logger,
    /// Whether a folder is there (tests replace it); used for the volume check of `games_on_missing_volumes`.
    pub is_directory: Option<IsDirectoryFn>,
}

/// `ScanRunOptions.reason`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScanRunReason {
    /// A full scan.
    #[default]
    User,
    /// The install tracker's periodic check of one source. It reuses the cached client detection, emits no
    /// `scan:progress` and does not run the scanned listeners (no owned-library import every 10 s).
    Confirm,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanRunOptions {
    /// Default: `ScanRunReason::User`.
    pub reason: Option<ScanRunReason>,
}

impl ScanRunOptions {
    fn confirm(&self) -> bool {
        self.reason == Some(ScanRunReason::Confirm)
    }
}

const CLIENT_CACHE: Duration = Duration::from_millis(60_000);

/// The sources the deferred start-up rescan covers (ARCHITECTURE.md §4.3): every source that already has games, and
/// the ROM source whenever a ROM folder is set, even with no ROM in the library yet. ROMs copied into or deleted from
/// the folder while PlayOut was closed are found only by a scan; store games have their clients' manifests and
/// owned-list imports instead. Disabled sources are filtered later by `run`.
pub fn startup_scan_sources(games: &[Game], settings: &Settings) -> IndexSet<SourceId> {
    let mut ids: IndexSet<SourceId> = games.iter().map(|g| g.source).collect();
    if set(&settings.library.roms_root).is_some() {
        ids.insert(SourceId::Rom);
    }
    ids
}

/// A value JavaScript would call truthy (absent and '' are both "none").
fn set(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.is_empty())
}

/// Whether `path` is `root` or inside it (Windows paths compare without case).
///
/// PORT-NOTE: TS asked whether `relative(root, path)` starts with '..', which also took a file named "..x" in the
/// folder for one outside it; whole path parts are compared here.
fn is_under(root: &str, path: &str) -> bool {
    let parts = |path: &str| -> Vec<String> {
        resolve(path)
            .components()
            .map(|part| {
                let part = part.as_os_str().to_string_lossy();
                if cfg!(windows) {
                    part.to_lowercase()
                } else {
                    part.into_owned()
                }
            })
            .collect()
    };
    parts(path).starts_with(&parts(root))
}

/// The installed ROM games whose file is outside the ROM folder and still there: a ROM folder from before the ROM
/// folder followed the Emulation folder, or an Emulation folder changed while the old one still holds ROMs. A ROM scan
/// does not look there, so these are not missing; their cards stay until the file goes (or is moved into the ROM
/// folder, where the scan finds it as a new game).
pub async fn roms_kept_outside_root(games: &[Game], roms_root: &str) -> HashSet<String> {
    let kept = games.iter().map(|g| async move {
        // A game installed in RPCS3's hard drive belongs outside it, and the scan looks there.
        if g.source != SourceId::Rom || !g.installed || is_installed_ps3_game(g) {
            return None;
        }
        let rom_path = set(&g.rom_path).filter(|path| !is_under(roms_root, path))?;
        path_exists(rom_path).await.then(|| g.id.clone())
    });
    join_all(kept).await.into_iter().flatten().collect()
}

/// The installed ROM games in a folder of the ROM folder that is linked to a place not there right now (a drive not
/// connected yet after a restart). The scan passes such a folder over, so its games are not missing.
pub async fn roms_behind_lost_links(games: &[Game]) -> HashSet<String> {
    let lost = games.iter().map(|g| async move {
        if g.source != SourceId::Rom || !g.installed {
            return None;
        }
        let rom_path = set(&g.rom_path)?;
        behind_lost_link(Path::new(rom_path))
            .await
            .then(|| g.id.clone())
    });
    join_all(lost).await.into_iter().flatten().collect()
}

/// The installed games of a source that have an install folder, with that folder.
fn installed_in<'a>(
    games: &'a [Game],
    source: SourceId,
) -> impl Iterator<Item = (&'a Game, &'a str)> {
    games
        .iter()
        .filter(move |g| g.source == source && g.installed)
        .filter_map(|g| Some((g, set(&g.install_dir)?)))
}

/// The installed games of a source under one of the folders its scan could not reach
/// (GameProvider::unreachable_roots: a Steam library on an unplugged drive). The scan did not look for them, so they
/// are not missing.
pub fn games_under_unreachable_roots(
    games: &[Game],
    source: SourceId,
    roots: &[String],
) -> HashSet<String> {
    installed_in(games, source)
        .filter(|(_, dir)| roots.iter().any(|root| is_inside(root, dir)))
        .map(|(g, _)| g.id.clone())
        .collect()
}

/// Node's `parse(path).root`: `E:\`, `\\server\share\`; '' for a path without one.
fn volume_of(path: &str) -> String {
    let mut root = PathBuf::new();
    for part in Path::new(path).components() {
        match part {
            Component::Prefix(_) | Component::RootDir => root.push(part.as_os_str()),
            _ => break,
        }
    }
    root.to_string_lossy().into_owned()
}

/// The installed games of a source whose drive (the volume root of the install folder: `E:\`, `\\server\share\`) is
/// not there. Nothing can be said about a game on a volume that is away, whatever the store client's files list:
/// Steam's libraryfolders.vdf may no longer name the library of an unplugged drive, so `unreachable_roots` alone does
/// not cover it. A game whose drive is there is never kept by this. `folder_exists` defaults to the disk.
pub async fn games_on_missing_volumes(
    games: &[Game],
    source: SourceId,
    folder_exists: Option<IsDirectoryFn>,
) -> HashSet<String> {
    let mut by_volume: IndexMap<String, Vec<String>> = IndexMap::new();
    for (g, dir) in installed_in(games, source) {
        let volume = volume_of(dir).to_lowercase();
        // No volume in the path (a relative one): nothing to check, the scan decides.
        if !volume.is_empty() {
            by_volume.entry(volume).or_default().push(g.id.clone());
        }
    }
    let folder_exists = &folder_exists;
    let away = by_volume.into_iter().map(|(volume, ids)| async move {
        let there = match folder_exists {
            Some(exists) => exists(Path::new(&volume)).await,
            None => is_directory(&volume).await,
        };
        if there {
            Vec::new()
        } else {
            ids
        }
    });
    join_all(away).await.into_iter().flatten().collect()
}

/// What one scan of one source changed: every caller of that scan (the one that started it, the ones that joined)
/// counts it.
#[derive(Debug, Clone, Default)]
struct SourceOutcome {
    added: i64,
    updated: i64,
    removed: i64,
    unknown_folders: Option<Vec<String>>,
}

type ScanTask = Shared<BoxFuture<'static, SourceOutcome>>;

struct Inflight {
    task: ScanTask,
    confirm: bool,
    /// Tells this entry from the one of a full scan queued behind it.
    token: u64,
}

#[derive(Default)]
struct InflightScans {
    next_token: u64,
    by_source: HashMap<SourceId, Inflight>,
}

type SourceScannedListener = Arc<dyn Fn(SourceId) + Send + Sync>;
type NewGamesListener = Arc<dyn Fn(SourceId, &[String]) + Send + Sync>;

/// The listeners of one kind, in the order they subscribed.
struct Listeners<L> {
    next_id: u64,
    list: Vec<(u64, L)>,
}

impl<L: Clone + Send + Sync + 'static> Listeners<L> {
    fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Listeners {
            next_id: 0,
            list: Vec::new(),
        }))
    }

    fn add(this: &Arc<Mutex<Self>>, listener: L) -> Unsubscribe {
        let id = {
            let mut listeners = this.lock();
            listeners.next_id += 1;
            let id = listeners.next_id;
            listeners.list.push((id, listener));
            id
        };
        let this = this.clone();
        Box::new(move || this.lock().list.retain(|(other, _)| *other != id))
    }

    /// Copied out of the lock, so a listener may subscribe or unsubscribe while it runs.
    fn all(this: &Arc<Mutex<Self>>) -> Vec<L> {
        this.lock().list.iter().map(|(_, l)| l.clone()).collect()
    }
}

struct CachedClient {
    info: ClientInfo,
    at: Instant,
}

struct Inner {
    deps: ScanDeps,
    client_cache: Mutex<HashMap<SourceId, CachedClient>>,
    inflight: Mutex<InflightScans>,
    scanned_listeners: Arc<Mutex<Listeners<SourceScannedListener>>>,
    new_games_listeners: Arc<Mutex<Listeners<NewGamesListener>>>,
}

/// Scans the sources of installed games. A cheap handle: clones share one service.
#[derive(Clone)]
pub struct ScanService {
    inner: Arc<Inner>,
}

pub fn create_scan_service(deps: ScanDeps) -> ScanService {
    ScanService {
        inner: Arc::new(Inner {
            deps,
            client_cache: Mutex::new(HashMap::new()),
            inflight: Mutex::new(InflightScans::default()),
            scanned_listeners: Listeners::new(),
            new_games_listeners: Listeners::new(),
        }),
    }
}

/// Takes a scan out of `inflight` when it ends, however it ends (TS: `finally`).
struct InflightEntry {
    inner: Arc<Inner>,
    id: SourceId,
    token: u64,
}

impl Drop for InflightEntry {
    fn drop(&mut self) {
        let mut inflight = self.inner.inflight.lock();
        // Only its own entry: a full scan queued behind this one has replaced it.
        if inflight
            .by_source
            .get(&self.id)
            .is_some_and(|entry| entry.token == self.token)
        {
            inflight.by_source.remove(&self.id);
        }
    }
}

/// `new Date().toISOString()`.
fn iso_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `{ lastScanAt: now, error: undefined }`: a scan that went through.
fn scanned_now() -> SourceStatePatch {
    SourceStatePatch {
        last_scan_at: Some(Some(iso_now())),
        error: Some(None),
    }
}

/// What a panic carried, as text (the `message` of the TS `catch`).
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

fn source_enabled(settings: &Settings, id: SourceId) -> bool {
    settings
        .library
        .sources
        .get(&id)
        .is_none_or(|source| source.enabled)
}

impl Inner {
    async fn detect(&self, provider: &dyn GameProvider, force: bool) -> ClientInfo {
        let id = provider.id();
        if !force {
            let cache = self.client_cache.lock();
            if let Some(cached) = cache.get(&id) {
                if cached.at.elapsed() < CLIENT_CACHE {
                    return cached.info.clone();
                }
            }
        }
        let info = match provider.detect_client().await {
            Ok(info) => info,
            Err(err) => {
                self.deps
                    .log
                    .warn(format!("{id}: detectClient failed: {err}"));
                ClientInfo::default()
            }
        };
        self.client_cache.lock().insert(
            id,
            CachedClient {
                info: info.clone(),
                at: Instant::now(),
            },
        );
        info
    }

    async fn scan_one(
        &self,
        provider: Arc<dyn GameProvider>,
        options: ScanRunOptions,
    ) -> SourceOutcome {
        let id = provider.id();
        let confirm = options.confirm();
        let events = self.deps.events.clone();
        let emit = Arc::new(
            move |phase: ScanProgressPhase, found: usize, message: Option<&str>| {
                if !confirm {
                    events.emit(PlayOutEvent::ScanProgress(ScanProgress {
                        source_id: id,
                        phase,
                        found: found as i64,
                        message: message.map(str::to_string),
                    }));
                }
            },
        );

        emit(ScanProgressPhase::Detecting, 0, None);
        // A confirming scan keeps the cached detection: for Xbox and Ubisoft a fresh one is a PowerShell run.
        let client = self.detect(&*provider, !confirm).await;
        if !client.installed && !provider.scans_without_client() {
            let message = format!("{} is not installed", provider.name());
            emit(ScanProgressPhase::Done, 0, Some(&message));
            self.deps.library.set_source_state(id, scanned_now());
            return SourceOutcome::default();
        }
        emit(ScanProgressPhase::Scanning, 0, None);
        let context = ScanContext {
            settings: self.deps.settings.get(),
            log: self.deps.log.clone(),
            resources_dir: self.deps.resources_dir.clone(),
            progress: {
                let emit = emit.clone();
                Arc::new(move |found: usize, message: Option<&str>| {
                    emit(ScanProgressPhase::Scanning, found, message)
                })
            },
        };
        let scanned = match provider.scan_installed(&context).await {
            Ok(scanned) => scanned,
            Err(err) => {
                return self.scan_failed(id, confirm, err.to_string(), format!("{err:#}"));
            }
        };

        let is_rom = id == SourceId::Rom;
        let roms_root = self.deps.settings.get().library.roms_root;
        let unreachable = provider.unreachable_roots();
        let games = self.deps.library.games();
        let mut away_volumes = 0;
        let mut behind_links = 0;
        let mut unreadable = 0;
        let keep: HashSet<String> = if is_rom {
            match set(&roms_root) {
                Some(root) => {
                    let mut keep = roms_kept_outside_root(&games, root).await;
                    let outside = keep.len();
                    keep.extend(roms_behind_lost_links(&games).await);
                    behind_links = keep.len() - outside;
                    if self.deps.providers.rom.ps3_games_unlisted() {
                        let installed = games.iter().filter(|g| g.installed);
                        let ps3 = installed.filter(|g| is_installed_ps3_game(g));
                        keep.extend(ps3.map(|g| g.id.clone()));
                    } else {
                        keep.extend(unreadable_installed_ps3_games(&games).await);
                    }
                    unreadable = keep.len() - outside - behind_links;
                    keep
                }
                None => HashSet::new(),
            }
        } else {
            let mut keep = games_under_unreachable_roots(&games, id, &unreachable);
            let listed = keep.len();
            keep.extend(games_on_missing_volumes(&games, id, self.deps.is_directory.clone()).await);
            away_volumes = keep.len() - listed;
            keep
        };
        let kept = keep.len();
        let merge = self.deps.library.merge_scan(
            id,
            &scanned,
            MergeScanOptions {
                keep: Some(keep),
                ..Default::default()
            },
        );
        if !is_rom && (!unreachable.is_empty() || away_volumes > 0) && !confirm {
            let roots = if unreachable.is_empty() {
                "a drive".to_string()
            } else {
                unreachable.join(", ")
            };
            let away = if away_volumes > 0 {
                format!(" ({away_volumes} on a drive that is not connected)")
            } else {
                String::new()
            };
            self.deps.log.warn(format!(
                "{id}: could not reach {roots}; the {kept} game(s) installed there stay as they are{away}"
            ));
        }
        let root_text = roms_root.as_deref().unwrap_or_default();
        // Of a ROM scan: the rest are in the ROM folder, in a part of it that is out of reach.
        let outside_root = kept - behind_links - unreadable;
        if unreadable > 0 && !confirm {
            self.deps.log.warn(format!(
                "rom: {unreadable} PS3 game(s) installed in RPCS3's hard drive could not be read; they stay as they are"
            ));
        }
        if behind_links > 0 && !confirm {
            self.deps.log.warn(format!(
                "rom: {behind_links} ROM game(s) are in a folder linked to a place that is not there now; they stay as they are"
            ));
        }
        if is_rom && outside_root > 0 && !confirm {
            self.deps.log.warn(format!(
                "rom: {outside_root} ROM game(s) are outside the ROM folder {root_text}; their cards stay while the files are there"
            ));
        }
        self.deps.library.register_platforms(&provider.platforms());
        let outcome = SourceOutcome {
            added: merge.added as i64,
            updated: merge.updated as i64,
            removed: merge.removed as i64,
            unknown_folders: is_rom.then(|| self.deps.providers.rom.last_unknown_folders()),
        };
        self.deps.library.set_source_state(id, scanned_now());
        let outside = (is_rom && outside_root > 0).then(|| {
            format!(
                "{outside_root} ROM game(s) are outside the ROM folder ({root_text}). Move them into it, or choose the Emulation folder whose roms folder holds them in Settings › Library."
            )
        });
        emit(ScanProgressPhase::Done, scanned.len(), outside.as_deref());
        // The provider's local art goes to the metadata service as seeds, in the same call that queues the new games
        // (ARCHITECTURE.md §4.3): the cover lane copies it, batches the library writes and, with `scrapers.localArt`,
        // asks the local caches for the games the provider found no art for. With auto-scrape off only the seeds and
        // the local caches are used, nothing is downloaded. `merge_scan` only reports art for kinds the game still
        // lacks, and a confirming scan (every 10 s while an install is tracked) queues nothing unless it found a new
        // game: the metadata queues are not reset by a scan that changed nothing.
        let new_game_ids = merge.new_game_ids;
        let seeds: Vec<ArtSeed> = merge
            .local_media
            .into_iter()
            .map(|m| ArtSeed {
                game_id: m.game_id,
                // Never 'screenshot' or 'video' (the TS type leaves both out); the cover lane ignores a screenshot
                // seed.
                kind: m.kind.as_art().unwrap_or(ArtKind::Screenshot),
                path: Some(m.path),
                url: None,
            })
            .collect();
        if !new_game_ids.is_empty() || (!seeds.is_empty() && !confirm) {
            let ids: Vec<String> = new_game_ids
                .iter()
                .chain(seeds.iter().map(|seed| &seed.game_id))
                .cloned()
                .collect();
            self.deps.metadata.enqueue(
                &ids,
                EnqueueOptions {
                    seeds: Some(seeds),
                    cover_only: Some(!self.deps.settings.get().scrapers.auto_scrape),
                    ..Default::default()
                },
            );
        }
        if !new_game_ids.is_empty() {
            for listener in Listeners::all(&self.new_games_listeners) {
                let told = catch_panic(|| listener(id, &new_game_ids));
                if let Err(panic) = told {
                    self.deps.log.warn(format!(
                        "{id}: new games listener failed: {}",
                        panic_text(&*panic)
                    ));
                }
            }
        }
        if confirm {
            return outcome;
        }
        for listener in Listeners::all(&self.scanned_listeners) {
            if let Err(panic) = catch_panic(|| listener(id)) {
                self.deps.log.warn(format!(
                    "{id}: scan listener failed: {}",
                    panic_text(&*panic)
                ));
            }
        }
        outcome
    }

    /// A scan that did not go through: logged, kept as the source's error, and told to the UI.
    fn scan_failed(
        &self,
        id: SourceId,
        confirm: bool,
        message: String,
        detail: String,
    ) -> SourceOutcome {
        self.deps
            .log
            .error_with(format!("{id}: scan failed"), detail);
        self.deps.library.set_source_state(
            id,
            SourceStatePatch {
                last_scan_at: None,
                error: Some(Some(message.clone())),
            },
        );
        if !confirm {
            self.deps
                .events
                .emit(PlayOutEvent::ScanProgress(ScanProgress {
                    source_id: id,
                    phase: ScanProgressPhase::Error,
                    found: 0,
                    message: Some(message),
                }));
        }
        SourceOutcome::default()
    }

    /// The scan of one source this call counts: the one running (joined), or a new one. A full scan does not join a
    /// confirming one (no progress events, no scanned listeners): it runs once that one ended.
    fn scan_or_join(
        self: &Arc<Self>,
        provider: Arc<dyn GameProvider>,
        options: ScanRunOptions,
    ) -> ScanTask {
        let id = provider.id();
        let confirm = options.confirm();
        // Held until the new entry is in: the scan cannot end (and look for its entry) before that.
        let mut inflight = self.inflight.lock();
        let before = match inflight.by_source.get(&id) {
            Some(running) if confirm || !running.confirm => return running.task.clone(),
            running => running.map(|running| running.task.clone()),
        };
        inflight.next_token += 1;
        let token = inflight.next_token;
        let this = self.clone();
        // A task of its own: the scan goes on whether or not its callers wait for it.
        let handle = spawn_awaited(async move {
            let _entry = InflightEntry {
                inner: this.clone(),
                id,
                token,
            };
            if let Some(before) = before {
                before.await;
            }
            // The TS `catch` also took what a provider threw by mistake: a panic ends the scan as an error too, or
            // the UI would show the source as scanning for ever.
            match catch_panic_async(this.scan_one(provider, options)).await {
                Ok(outcome) => outcome,
                Err(panic) => {
                    let message = panic_text(&*panic);
                    this.scan_failed(id, confirm, message.clone(), message)
                }
            }
        });
        let log = self.deps.log.clone();
        let task = async move {
            handle.await.unwrap_or_else(|err| {
                log.error_with(format!("{id}: scan failed"), err);
                SourceOutcome::default()
            })
        }
        .boxed()
        .shared();
        inflight.by_source.insert(
            id,
            Inflight {
                task: task.clone(),
                confirm,
                token,
            },
        );
        task
    }
}

impl ScanService {
    /// Scan the given sources (all enabled ones when omitted). Concurrent calls for the same source are coalesced: a
    /// call that finds a scan of the source running joins it and reports that scan's counts as its own. The one
    /// exception is a full (`User`) call that finds a `Confirm` scan running: a confirming scan emits no
    /// `scan:progress` and runs no scanned listeners, so the full scan runs right after it instead of joining it.
    ///
    /// PORT-NOTE: `ids` takes an owned list or a slice. The scan never fails by itself; the `Result` is what the
    /// callers' seams (`TrackerScan`, the API handlers) answer.
    pub async fn run(
        &self,
        ids: Option<impl Into<Vec<SourceId>>>,
        options: Option<ScanRunOptions>,
    ) -> anyhow::Result<ScanResult> {
        let ids: Option<Vec<SourceId>> = ids.map(Into::into);
        let options = options.unwrap_or_default();
        let settings = self.inner.deps.settings.get();
        let tasks: Vec<ScanTask> = self
            .inner
            .deps
            .providers
            .all()
            .into_iter()
            .filter(|p| ids.as_ref().is_none_or(|ids| ids.contains(&p.id())))
            .filter(|p| source_enabled(&settings, p.id()))
            .map(|p| self.inner.scan_or_join(p, options))
            .collect();
        let mut totals = ScanResult::default();
        for outcome in join_all(tasks).await {
            totals.added += outcome.added;
            totals.updated += outcome.updated;
            totals.removed += outcome.removed;
            if outcome.unknown_folders.is_some() {
                totals.unknown_folders = outcome.unknown_folders;
            }
        }
        totals.sources = self.source_statuses().await;
        Ok(totals)
    }

    pub async fn source_statuses(&self) -> Vec<SourceStatus> {
        let deps = &self.inner.deps;
        let settings = deps.settings.get();
        let mut counts: HashMap<SourceId, i64> = HashMap::new();
        for g in deps.library.games() {
            if g.installed {
                *counts.entry(g.source).or_default() += 1;
            }
        }
        let mut statuses = Vec::new();
        for p in deps.providers.all() {
            let id = p.id();
            let state = deps.library.source_state(id);
            statuses.push(SourceStatus {
                id,
                name: p.name(),
                enabled: source_enabled(&settings, id),
                client: self.inner.detect(&*p, false).await,
                last_scan_at: state.last_scan_at,
                game_count: counts.get(&id).copied().unwrap_or(0),
                error: state.error,
            });
        }
        statuses
    }

    pub fn is_running(&self) -> bool {
        !self.inner.inflight.lock().by_source.is_empty()
    }

    /// Client detection with the 60 s cache (the install service needs the client exe for its command lines).
    pub async fn client(&self, id: impl Into<SourceId>) -> ClientInfo {
        match self.inner.deps.providers.get(id.into()) {
            Some(provider) => self.inner.detect(&*provider, false).await,
            None => ClientInfo::default(),
        }
    }

    /// Called after every successful installed scan of a source (ARCHITECTURE.md §4.3: the accounts service imports
    /// the owned list of signed-in stores there), never after a `Confirm` scan. Returns the unsubscribe function.
    pub fn on_source_scanned(
        &self,
        listener: impl Fn(SourceId) + Send + Sync + 'static,
    ) -> Unsubscribe {
        Listeners::add(&self.inner.scanned_listeners, Arc::new(listener))
    }

    /// Called when a scan of a source (any scan, a confirming one too) added games the library did not have, with
    /// their ids (Trim Games converts the new ROMs: convert/auto_trim.rs). Returns the unsubscribe function.
    pub fn on_new_games(
        &self,
        listener: impl Fn(SourceId, &[String]) + Send + Sync + 'static,
    ) -> Unsubscribe {
        Listeners::add(&self.inner.new_games_listeners, Arc::new(listener))
    }
}
