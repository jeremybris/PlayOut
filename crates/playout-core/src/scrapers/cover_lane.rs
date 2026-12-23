// The cover lane (docs/ARCHITECTURE.md §4.6 "Art pipeline"): lands one cover per game as cheaply as possible, in
// order seeds -> local caches -> direct URLs -> SteamGridDB, and stops at the first that works. Nothing here searches
// by title except the last step; everything is keyed by the ids `art_ids.rs` collected. The same machinery fills the
// other kinds (hero, logo, icon, screenshots) for the full lane through `fill_kinds`, so the cache and direct sources
// are consulted before any `artPriority` scraper. Downloads share one gate of `COVER_DOWNLOADS` slots with a
// no-retry, short-timeout policy and a per-host failure budget, so a dead CDN cannot hold the slots; batch sources
// (SteamGridDB, IGDB, Xbox) fill their batches from the queue behind the game in hand (`lookahead`) and memoise
// the answers, so a 3,000-game run costs ~60 SteamGridDB requests instead of one per game.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{ArtKind, Game, MediaKind, Settings};
use regex::Regex;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::http::{redact_url, Gate};
use super::image_sniff::{accepts_kind, sniff_image};
use super::local_art::steam_cache::is_steam_drawn_cover;
use super::local_art::LocalArtRegistry;
use super::media_batch::MediaBatcher;
use super::steam_store::describe_error;
use super::types::{
    ArtCandidate, ArtCandidates, ArtGame, ArtIds, ArtSeed, ArtSourceId, DirectArtSource,
    ImageCache, MediaPolicy, ScrapedResult,
};
use crate::logger::Logger;
use crate::services::library_service::{
    missing_art_urls, LibraryService, MediaBatchItem, MediaBatchItemQuality,
};
use crate::store::settings_store::SettingsStore;

// Games in flight in this lane are bounded by the caller (`COVER_CONCURRENCY`, metadata_service.rs).
/// Image downloads in flight across the whole lane (CDN hosts; API-hosted URLs also pass their own policy).
pub const COVER_DOWNLOADS: usize = 8;
/// Direct URLs tried per game and kind before the lane gives up on the direct sources.
const MAX_DIRECT_URLS: usize = 4;
/// A batch source's request goes out when its batch is full or this long after the first game joined it.
const BATCH_WAIT_MS: u64 = 100;
/// Covers below this height are 'small' (Steam's local / fallback 300x450) and get upgraded by the full lane.
const SMALL_COVER_HEIGHT: f64 = 600.0;
/// Consecutive network-level failures (no HTTP status) after which a host's URLs are skipped for the run.
pub const HOST_FAILURE_BUDGET: u32 = 8;

/// `Pick<MediaPolicy, 'retries' | 'timeoutMs'>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectDownloadPolicy {
    pub retries: u32,
    pub timeout_ms: u64,
}

impl DirectDownloadPolicy {
    /// The policy as the image cache takes it.
    pub fn to_media_policy(self) -> MediaPolicy {
        MediaPolicy {
            retries: Some(self.retries as _),
            timeout_ms: Some(self.timeout_ms as _),
            ..Default::default()
        }
    }
}

/// Direct and seed URLs: a miss is a miss (the full lane's `artPriority` chain is the retry), and a stalled CDN
/// connection gives its download slot back after this long instead of 4 x 45 s.
pub const DIRECT_DOWNLOAD_POLICY: DirectDownloadPolicy = DirectDownloadPolicy {
    retries: 0,
    timeout_ms: 10_000,
};

const SEED_ORDER: [ArtKind; 5] = [
    ArtKind::Cover,
    ArtKind::Hero,
    ArtKind::Logo,
    ArtKind::Icon,
    ArtKind::Screenshot,
];
static STEAM_2X_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)/steam/apps/([0-9]+)/library_600x900_2x\.jpg(\?.*)?$").expect("STEAM_2X_RE")
});
static STEAM_2X_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)library_600x900_2x\.jpg").expect("STEAM_2X_NAME_RE"));
static STEAM_SMALL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)/library_600x900\.jpg(\?.*)?$").expect("STEAM_SMALL_RE"));

/// The local registry as the lane uses it (`create_local_art_registry` in `local_art/mod.rs`).
#[async_trait]
pub trait LocalArtLookup: Send + Sync {
    async fn lookup(
        &self,
        game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates>;
    /// Drop the memoised indexes so the next run re-reads the disk.
    fn reset(&self);
}

#[async_trait]
impl LocalArtLookup for LocalArtRegistry {
    async fn lookup(
        &self,
        game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        LocalArtRegistry::lookup(self, game, ids, kinds).await
    }

    fn reset(&self) {
        LocalArtRegistry::reset(self)
    }
}

/// The next games of the caller's queue a batch source may ask for in the same request as the game in hand: up to
/// `limit` games for which `usable(game, ids)` holds, in queue order. Their answers are memoised, so they skip the
/// collector when their turn comes.
pub type Lookahead =
    Arc<dyn Fn(usize, &dyn Fn(&Game, &ArtIds) -> bool) -> Vec<ArtGame> + Send + Sync>;

/// SteamGridDB search + one grids request for one game (`CoverLaneDeps.steam_grid_db`).
pub type SteamGridDbCover = Arc<
    dyn Fn(Game, Settings) -> BoxFuture<'static, anyhow::Result<Option<ScrapedResult>>>
        + Send
        + Sync,
>;

pub struct CoverLaneDeps {
    pub library: Arc<LibraryService>,
    pub image_cache: Arc<ImageCache>,
    pub settings: Arc<SettingsStore>,
    pub local_art: Arc<dyn LocalArtLookup>,
    pub direct_sources: Vec<Arc<dyn DirectArtSource>>,
    pub batcher: Arc<MediaBatcher>,
    pub log: Logger,
    /// SteamGridDB search + one grids request for one game (the service's memoised `scrapeWith` with `['cover']`),
    /// used only for games no platform id reached; absent when no SteamGridDB key is set.
    pub steam_grid_db: Option<SteamGridDbCover>,
}

/// The lane runs every game through the zero-network `local` stage (path seeds, local caches) before any game enters
/// the `network` stage (URL seeds, direct URLs, SteamGridDB), so the covers already on this PC never wait behind
/// downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoverLaneStage {
    Local,
    Network,
}

impl CoverLaneStage {
    pub const fn as_str(&self) -> &'static str {
        match self {
            CoverLaneStage::Local => "local",
            CoverLaneStage::Network => "network",
        }
    }
}

impl std::str::FromStr for CoverLaneStage {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "local" => Ok(CoverLaneStage::Local),
            "network" => Ok(CoverLaneStage::Network),
            other => Err(anyhow::anyhow!("unknown cover lane stage: {other}")),
        }
    }
}

#[derive(Clone)]
pub struct CoverLaneOptions {
    pub stage: CoverLaneStage,
    pub seeds: Vec<ArtSeed>,
    /// Seeds + local caches only: no direct URLs, no SteamGridDB (autoScrape off).
    pub cover_only: bool,
    /// No network at all (the --art-bench probe): path seeds and local caches only.
    pub offline: bool,
    /// A 'done' game named by a seed: the seed step only.
    pub seed_only: bool,
    /// Re-land the cover even when the game already has one (Refresh, custom art cleared).
    pub force: bool,
    /// The full lane follows: hero / logo / icon URL seeds are left to it (`fill_kinds` with the same seeds), so the
    /// download slots serve covers first. Path seeds (zero network) still land here.
    pub defer_extras: Option<bool>,
    pub lookahead: Option<Lookahead>,
}

/// The source that landed a cover: an art source, or the SteamGridDB title search.
#[derive(Debug, Clone, PartialEq)]
pub enum CoverLaneSource {
    Art(ArtSourceId),
    SteamGridDb,
}

impl CoverLaneSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            CoverLaneSource::Art(source) => source.as_str(),
            CoverLaneSource::SteamGridDb => "steamgriddb",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CoverLaneOutcome {
    /// Whether the game has a cover now (landed by this run or already there).
    pub covered: bool,
    /// The source that landed it in this run, when one did.
    pub source: Option<CoverLaneSource>,
}

impl CoverLaneOutcome {
    fn of(covered: bool) -> Self {
        CoverLaneOutcome {
            covered,
            source: None,
        }
    }

    fn landed(source: CoverLaneSource) -> Self {
        CoverLaneOutcome {
            covered: true,
            source: Some(source),
        }
    }
}

#[derive(Clone, Default)]
pub struct FillKindsOptions {
    pub offline: Option<bool>,
    /// Replace a cover marked 'small' with a full-size one; only candidates known to be larger are tried.
    pub upgrade_cover: Option<bool>,
    /// The job's seeds: the kinds the cover lane deferred land here first, before any lookup.
    pub seeds: Option<Vec<ArtSeed>>,
    /// Retry URLs recorded as missing (Refresh).
    pub force: Option<bool>,
    pub lookahead: Option<Lookahead>,
}

/// Kinds landed by one step, with the source that supplied each.
type Landed = IndexMap<ArtKind, ArtSourceId>;

struct BatchWaiter {
    game: Game,
    ids: ArtIds,
    resolve: oneshot::Sender<ArtCandidates>,
}

#[derive(Default)]
struct BatchCollector {
    waiters: Vec<BatchWaiter>,
    timer: Option<JoinHandle<()>>,
    /// Tells a timer that was replaced meanwhile from the one that is set.
    timer_generation: u64,
    lookahead: Option<Lookahead>,
}

fn truthy(text: Option<&str>) -> bool {
    text.is_some_and(|t| !t.is_empty())
}

/// Direct sources key on these; a game with none of them is one only a title search can help.
pub fn has_platform_id(ids: &ArtIds) -> bool {
    ids.steam_app_id.is_some_and(|id| id != 0)
        || truthy(ids.gog_product_id.as_deref())
        || truthy(ids.epic_app_name.as_deref())
        || truthy(ids.epic_catalog_item_id.as_deref())
        || truthy(ids.ea_offer_id.as_deref())
        || truthy(ids.xbox_store_id.as_deref())
        || truthy(ids.battlenet_code.as_deref())
        || truthy(ids.ubisoft_id.as_deref())
        || truthy(ids.igdb_id.as_deref())
        || truthy(ids.steam_grid_db_id.as_deref())
}

fn cover_quality(kind: ArtKind, height: Option<f64>) -> Option<MediaBatchItemQuality> {
    match height {
        Some(height) if kind == ArtKind::Cover && height > 0.0 && height < SMALL_COVER_HEIGHT => {
            Some(MediaBatchItemQuality::Small)
        }
        _ => None,
    }
}

fn host_of(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => parsed.host_str().unwrap_or("").to_lowercase(),
        Err(_) => url.to_string(),
    }
}

/// `game.media[kind]` for the kinds that hold one URL.
fn media_of(game: &Game, kind: ArtKind) -> Option<&str> {
    match kind {
        ArtKind::Cover => game.media.cover.as_deref(),
        ArtKind::Hero => game.media.hero.as_deref(),
        ArtKind::Logo => game.media.logo.as_deref(),
        ArtKind::Icon => game.media.icon.as_deref(),
        ArtKind::Screenshot => None,
    }
}

/// `game.user.customMedia?.[kind]`.
fn has_custom_media(game: &Game, kind: ArtKind) -> bool {
    game.user
        .custom_media
        .as_ref()
        .and_then(|custom| custom.get(&MediaKind::from(kind)))
        .is_some_and(|url| !url.is_empty())
}

struct SeedAttempt {
    url: String,
    quality: Option<MediaBatchItemQuality>,
}

/// Steam's `_2x` cover falls back to the 300x450 `library_600x900.jpg` (accepted as 'small') before giving up.
fn seed_urls(kind: ArtKind, url: &str) -> Vec<SeedAttempt> {
    let mut out = vec![SeedAttempt {
        url: url.to_string(),
        quality: None,
    }];
    if kind == ArtKind::Cover && STEAM_2X_RE.is_match(url) {
        out.push(SeedAttempt {
            url: STEAM_2X_NAME_RE
                .replace(url, "library_600x900.jpg")
                .into_owned(),
            quality: Some(MediaBatchItemQuality::Small),
        });
    }
    out
}

fn usable_for_upgrade(candidate: &ArtCandidate) -> bool {
    if candidate
        .height
        .is_some_and(|height| (height as f64) < SMALL_COVER_HEIGHT)
    {
        return false;
    }
    !candidate
        .url
        .as_deref()
        .is_some_and(|url| !url.is_empty() && STEAM_SMALL_RE.is_match(url))
}

/// What one download is of: `Pick<ArtCandidate, 'url' | 'policy' | 'height'>`.
struct DownloadTarget<'a> {
    url: Option<&'a str>,
    policy: Option<&'a MediaPolicy>,
    height: Option<f64>,
}

struct SeedLandOptions {
    force: bool,
    offline: bool,
}

struct DirectOptions<'a> {
    upgrade: bool,
    force: bool,
    lookahead: Option<&'a Lookahead>,
}

struct Inner {
    library: Arc<LibraryService>,
    image_cache: Arc<ImageCache>,
    settings: Arc<SettingsStore>,
    local_art: Arc<dyn LocalArtLookup>,
    direct_sources: Vec<Arc<dyn DirectArtSource>>,
    batcher: Arc<MediaBatcher>,
    log: Logger,
    steam_grid_db: Option<SteamGridDbCover>,
    downloads: Gate,
    collectors: Mutex<HashMap<String, Arc<Mutex<BatchCollector>>>>,
    /// `<source>|<kind>` -> game id -> candidates a batch source answered (empty = asked, nothing).
    answers: Mutex<HashMap<String, HashMap<String, Vec<ArtCandidate>>>>,
    /// Consecutive network-level failures per host; a host over `HOST_FAILURE_BUDGET` is skipped for the run.
    host_failures: Mutex<HashMap<String, u32>>,
}

fn answer_key(source: &dyn DirectArtSource, kind: ArtKind) -> String {
    format!("{}|{}", source.id().as_str(), kind.as_str())
}

/// Whether the source has an id to key this game on (`!source.hasIdFor || source.hasIdFor(ids)`).
fn usable_for(source: &dyn DirectArtSource, ids: &ArtIds) -> bool {
    source.has_id_for(ids).unwrap_or(true)
}

impl Inner {
    fn configured_sources(&self, settings: &Settings) -> Vec<Arc<dyn DirectArtSource>> {
        // PORT-NOTE: TS caught an `isConfigured` that threw and logged "<id>: isConfigured failed"; the trait's
        // `is_configured` cannot fail.
        self.direct_sources
            .iter()
            .filter(|s| s.is_configured(settings))
            .cloned()
            .collect()
    }

    /// True when the kind needs no work: user art, already there (unless `force`), or landed and waiting for a flush.
    fn settled(&self, game_id: &str, kind: ArtKind, force: bool) -> bool {
        let Some(game) = self.library.get_game(game_id) else {
            return true;
        };
        if kind == ArtKind::Screenshot {
            return game.media.screenshots.as_ref().map_or(0, Vec::len) > 0 && !force;
        }
        if has_custom_media(&game, kind) {
            return true;
        }
        if self.batcher.has(game_id, kind.into()) {
            return true;
        }
        truthy(media_of(&game, kind)) && !force
    }

    /// A seed or direct URL that answered 404 in an earlier run (`art:<kind>:missing`), unless the caller forces.
    fn known_missing(&self, game_id: &str, kind: ArtKind, url: &str, force: bool) -> bool {
        if force {
            return false;
        }
        match self.library.get_game(game_id) {
            Some(game) => missing_art_urls(&game, kind.into())
                .iter()
                .any(|known| known == url),
            None => false,
        }
    }

    fn land(
        &self,
        game_id: &str,
        kind: ArtKind,
        url: String,
        source: Option<&str>,
        quality: Option<MediaBatchItemQuality>,
    ) -> bool {
        let Some(game) = self.library.get_game(game_id) else {
            return false;
        };
        // The user may have chosen a file while this download was in flight: their choice stands.
        if has_custom_media(&game, kind) {
            return false;
        }
        self.batcher.add(MediaBatchItem {
            game_id: game_id.to_string(),
            kind: kind.into(),
            url: Some(url),
            source: source.map(str::to_string),
            quality,
            missing: None,
        });
        true
    }

    async fn copy_local(
        &self,
        game_id: &str,
        kind: ArtKind,
        path: &str,
        source: Option<&str>,
        height: Option<f64>,
    ) -> bool {
        let Some(url) = self
            .image_cache
            .import_local(game_id, kind.into(), path, None)
            .await
            .filter(|url| !url.is_empty())
        else {
            return false;
        };
        self.land(game_id, kind, url, source, cover_quality(kind, height))
    }

    fn host_budget_exceeded(&self, url: &str) -> bool {
        self.host_failures
            .lock()
            .get(&host_of(url))
            .copied()
            .unwrap_or(0)
            >= HOST_FAILURE_BUDGET
    }

    fn note_network_error(&self, url: &str) {
        let host = host_of(url);
        let failures = {
            let mut host_failures = self.host_failures.lock();
            let failures = host_failures.entry(host.clone()).or_insert(0);
            *failures += 1;
            *failures
        };
        if failures == HOST_FAILURE_BUDGET {
            self.log.warn(format!(
                "{host}: {failures} network failures in a row; skipping its URLs for the rest of this run"
            ));
        }
    }

    /// One download through the lane's gate. A URL that answers 400, 404, 410 (or an unusable body) is recorded as
    /// missing for the game and kind; a network-level failure or any other status (429, 5xx) counts against the host
    /// and records nothing. A 403 records nothing and is not counted: a block looks the same as an absent file on some
    /// CDNs (cdn1.epicgames.com), and a run of those must not cost the host's healthy URLs.
    async fn download(
        &self,
        game_id: &str,
        kind: ArtKind,
        candidate: DownloadTarget<'_>,
        source: Option<&str>,
        quality: Option<MediaBatchItemQuality>,
    ) -> bool {
        let Some(target) = candidate.url.filter(|url| !url.is_empty()) else {
            return false;
        };
        let network_error = Arc::new(AtomicBool::new(false));
        let forbidden = Arc::new(AtomicBool::new(false));
        let base = match candidate.policy {
            Some(policy) => policy.clone(),
            None => DIRECT_DOWNLOAD_POLICY.to_media_policy(),
        };
        let policy = MediaPolicy {
            on_network_error: Some(Arc::new({
                let network_error = network_error.clone();
                let forbidden = forbidden.clone();
                move |_url: &str, status| {
                    network_error.store(true, Ordering::SeqCst);
                    forbidden.store(matches!(status, Some(403)), Ordering::SeqCst);
                }
            })),
            ..base
        };
        // The budget is read once the slot is held: the failures of the downloads ahead in the gate count.
        let url = self
            .downloads
            .run(|| async {
                if self.host_budget_exceeded(target) {
                    None
                } else {
                    self.image_cache
                        .import_remote(game_id, kind.into(), target, None, Some(&policy))
                        .await
                }
            })
            .await
            .filter(|url| !url.is_empty());
        let network_error = network_error.load(Ordering::SeqCst);
        let Some(url) = url else {
            if self.host_budget_exceeded(target) && !network_error {
                self.log.debug(format!(
                    "{} skipped (host over budget) {}",
                    kind.as_str(),
                    redact_url(target)
                ));
                return false;
            }
            if network_error {
                if !forbidden.load(Ordering::SeqCst) {
                    self.note_network_error(target);
                }
            } else {
                self.log
                    .debug(format!("{} miss {}", kind.as_str(), redact_url(target)));
                if self.library.get_game(game_id).is_some() {
                    self.batcher.add(MediaBatchItem {
                        game_id: game_id.to_string(),
                        kind: kind.into(),
                        url: None,
                        source: None,
                        quality: None,
                        missing: Some(target.to_string()),
                    });
                }
            }
            return false;
        };
        self.host_failures.lock().remove(&host_of(target));
        self.land(
            game_id,
            kind,
            url,
            source,
            quality.or_else(|| cover_quality(kind, candidate.height)),
        )
    }

    // --- step 1: seeds ----------------------------------------------------------

    async fn land_seed(
        &self,
        seed: &ArtSeed,
        settings: &Settings,
        options: SeedLandOptions,
    ) -> bool {
        if seed.kind == ArtKind::Screenshot {
            return false;
        }
        let kind = seed.kind;
        if self.settled(&seed.game_id, kind, options.force) {
            return false;
        }
        if let Some(path) = seed.path.as_deref().filter(|p| !p.is_empty()) {
            // The provider's librarycache files are store-client art too: with the toggle off they stay unused.
            let from_steam_cache = path.to_lowercase().contains("librarycache");
            if from_steam_cache && !settings.scrapers.local_art {
                return false;
            }
            let info = sniff_image(path).await;
            // Steam's drawn stand-in for a game with no portrait art is no cover (the lane goes on to the real
            // sources).
            let info = match info {
                Some(info)
                    if accepts_kind(kind, &info).is_some()
                        && !(from_steam_cache && is_steam_drawn_cover(kind, &info)) =>
                {
                    info
                }
                _ => {
                    self.log.debug(format!(
                        "seed rejected for {} {}: {}",
                        seed.game_id,
                        kind.as_str(),
                        path
                    ));
                    return false;
                }
            };
            return self
                .copy_local(
                    &seed.game_id,
                    kind,
                    path,
                    from_steam_cache.then_some("steam-cache"),
                    Some(info.height as f64),
                )
                .await;
        }
        let Some(url) = seed.url.as_deref().filter(|u| !u.is_empty()) else {
            return false;
        };
        if options.offline {
            return false;
        }
        for attempt in seed_urls(kind, url) {
            if self.known_missing(&seed.game_id, kind, &attempt.url, options.force) {
                continue;
            }
            if self
                .download(
                    &seed.game_id,
                    kind,
                    DownloadTarget {
                        url: Some(&attempt.url),
                        policy: None,
                        height: None,
                    },
                    Some("store-import"),
                    attempt.quality,
                )
                .await
            {
                return true;
            }
        }
        false
    }

    /// Path seeds in the local stage, URL seeds in the network stage; cover first. With `defer_extras` the other
    /// kinds' URL seeds wait for the full lane, so a 3,000-game import's download slots serve covers only.
    async fn land_seeds(
        &self,
        game_id: &str,
        settings: &Settings,
        options: &CoverLaneOptions,
    ) -> bool {
        let seeds: Vec<&ArtSeed> = options
            .seeds
            .iter()
            .filter(|s| {
                s.game_id == game_id
                    && if options.stage == CoverLaneStage::Local {
                        truthy(s.path.as_deref())
                    } else {
                        truthy(s.url.as_deref())
                    }
            })
            .collect();
        if seeds.is_empty() {
            return false;
        }
        let defer_extras =
            options.defer_extras == Some(true) && options.stage == CoverLaneStage::Network;
        let mut cover_landed = false;
        for kind in SEED_ORDER {
            if defer_extras && kind != ArtKind::Cover {
                break;
            }
            for seed in &seeds {
                if seed.kind != kind {
                    continue;
                }
                let landed = self
                    .land_seed(
                        seed,
                        settings,
                        SeedLandOptions {
                            force: options.force,
                            offline: options.offline,
                        },
                    )
                    .await;
                if landed && kind == ArtKind::Cover {
                    cover_landed = true;
                }
                if landed {
                    break;
                }
            }
        }
        cover_landed
    }

    // --- step 2: local caches ---------------------------------------------------

    async fn from_local(
        &self,
        game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
        settings: &Settings,
    ) -> Landed {
        let mut landed: Landed = IndexMap::new();
        if !settings.scrapers.local_art || kinds.is_empty() {
            return landed;
        }
        let found = match self.local_art.lookup(game, ids, kinds).await {
            Ok(found) => found,
            Err(err) => {
                self.log.warn(format!(
                    "local art lookup failed for \"{}\": {}",
                    game.title,
                    describe_error(&err)
                ));
                return landed;
            }
        };
        for kind in kinds {
            let Some(candidates) = found.get(kind) else {
                continue;
            };
            for candidate in candidates {
                let Some(path) = candidate.path.as_deref().filter(|p| !p.is_empty()) else {
                    continue;
                };
                if self
                    .copy_local(
                        &game.id,
                        *kind,
                        path,
                        Some(candidate.source.as_str()),
                        candidate.height.map(|h| h as f64),
                    )
                    .await
                {
                    landed.insert(*kind, candidate.source.clone());
                    break;
                }
            }
        }
        landed
    }

    // --- step 3: direct URLs ----------------------------------------------------

    fn memoised(
        &self,
        source: &dyn DirectArtSource,
        game_id: &str,
        kinds: &[ArtKind],
    ) -> Option<ArtCandidates> {
        let answers = self.answers.lock();
        let mut out = ArtCandidates::default();
        for kind in kinds {
            let list = answers.get(&answer_key(source, *kind))?.get(game_id)?;
            if !list.is_empty() {
                out.insert(*kind, list.clone());
            }
        }
        Some(out)
    }

    fn memoise<'a>(
        &self,
        source: &dyn DirectArtSource,
        game_ids: &[String],
        kinds: &[ArtKind],
        found: impl Fn(&str) -> Option<&'a ArtCandidates>,
    ) {
        let mut answers = self.answers.lock();
        for kind in kinds {
            let map = answers.entry(answer_key(source, *kind)).or_default();
            for game_id in game_ids {
                let list = found(game_id)
                    .and_then(|candidates| candidates.get(kind))
                    .cloned()
                    .unwrap_or_default();
                map.insert(game_id.clone(), list);
            }
        }
    }

    /// Send out the requests of a collector's waiting games, a batch at a time.
    fn flush_collector(
        self: &Arc<Self>,
        collector: &Arc<Mutex<BatchCollector>>,
        source: &Arc<dyn DirectArtSource>,
        kinds: &[ArtKind],
        settings: &Settings,
    ) {
        let batch_size = source.batch_size();
        loop {
            // Whether games were left behind is read with the batch: one that joins while the request below is put
            // together starts its own wait, it is not sent off alone.
            let (waiters, lookahead, more) = {
                let mut current = collector.lock();
                if let Some(timer) = current.timer.take() {
                    timer.abort();
                }
                let take = batch_size.min(current.waiters.len());
                let waiters: Vec<BatchWaiter> = current.waiters.drain(..take).collect();
                let more = !current.waiters.is_empty();
                (waiters, current.lookahead.clone(), more)
            };
            if waiters.is_empty() {
                return;
            }
            let mut request: Vec<ArtGame> = waiters
                .iter()
                .map(|w| ArtGame {
                    game: w.game.clone(),
                    ids: w.ids.clone(),
                })
                .collect();
            let mut in_request: Vec<String> = request.iter().map(|r| r.game.id.clone()).collect();
            let room = batch_size.saturating_sub(request.len());
            if room > 0 {
                if let Some(lookahead) = &lookahead {
                    let next = {
                        let taken: HashSet<&str> = in_request.iter().map(String::as_str).collect();
                        lookahead(room, &|g: &Game, ids: &ArtIds| {
                            !taken.contains(g.id.as_str())
                                && usable_for(source.as_ref(), ids)
                                && self.memoised(source.as_ref(), &g.id, kinds).is_none()
                        })
                    };
                    for entry in next {
                        if request.len() >= batch_size || in_request.contains(&entry.game.id) {
                            continue;
                        }
                        in_request.push(entry.game.id.clone());
                        request.push(entry);
                    }
                }
            }
            let inner = self.clone();
            let request_source = source.clone();
            let request_kinds = kinds.to_vec();
            let request_settings = settings.clone();
            tokio::spawn(async move {
                let asked = request_source.candidates(&request, &request_kinds, &request_settings);
                match crate::main_process::caught(asked).await {
                    Ok(map) => {
                        inner.memoise(request_source.as_ref(), &in_request, &request_kinds, |id| {
                            map.get(id)
                        });
                        for w in waiters {
                            let answer = map.get(w.game.id.as_str()).cloned().unwrap_or_default();
                            let _ = w.resolve.send(answer);
                        }
                    }
                    Err(err) => {
                        inner.log.warn(format!(
                            "{}: batch of {} failed: {}",
                            request_source.id().as_str(),
                            request.len(),
                            describe_error(&err)
                        ));
                        for w in waiters {
                            let _ = w.resolve.send(ArtCandidates::default());
                        }
                    }
                }
            });
            if !more {
                return;
            }
        }
    }

    /// Candidates of one source for one game. Template sources answer at once. Batch sources collect the games that
    /// reach them within `BATCH_WAIT_MS` (the lane's in-flight set) and fill the rest of the batch from the queue
    /// behind them through `lookahead`; every game of the request is memoised, so the looked-ahead ones answer from
    /// memory when their turn comes and a 3,000-game run makes ~60 SteamGridDB requests, not 3,000.
    async fn collect(
        self: &Arc<Self>,
        source: &Arc<dyn DirectArtSource>,
        game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
        settings: &Settings,
        lookahead: Option<&Lookahead>,
    ) -> anyhow::Result<ArtCandidates> {
        let batch_size = source.batch_size();
        if batch_size <= 1 {
            let request = [ArtGame {
                game: game.clone(),
                ids: ids.clone(),
            }];
            let map = source.candidates(&request, kinds, settings).await?;
            return Ok(map.get(game.id.as_str()).cloned().unwrap_or_default());
        }
        if let Some(known) = self.memoised(source.as_ref(), &game.id, kinds) {
            return Ok(known);
        }
        let key = format!(
            "{}|{}",
            source.id().as_str(),
            kinds
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        let collector = self.collectors.lock().entry(key).or_default().clone();
        let (resolve, answer) = oneshot::channel();
        let full = {
            let mut current = collector.lock();
            if let Some(lookahead) = lookahead {
                current.lookahead = Some(lookahead.clone());
            }
            current.waiters.push(BatchWaiter {
                game: game.clone(),
                ids: ids.clone(),
                resolve,
            });
            if current.waiters.len() >= batch_size {
                true
            } else {
                if current.timer.is_none() {
                    current.timer_generation += 1;
                    let generation = current.timer_generation;
                    let inner = self.clone();
                    let timer_collector = collector.clone();
                    let timer_source = source.clone();
                    let timer_kinds = kinds.to_vec();
                    let timer_settings = settings.clone();
                    current.timer = Some(tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(BATCH_WAIT_MS)).await;
                        {
                            let mut current = timer_collector.lock();
                            if current.timer_generation != generation || current.timer.is_none() {
                                return;
                            }
                            // This timer is the one that fired: nothing left to cancel.
                            current.timer = None;
                        }
                        inner.flush_collector(
                            &timer_collector,
                            &timer_source,
                            &timer_kinds,
                            &timer_settings,
                        );
                    }));
                }
                false
            }
        };
        if full {
            self.flush_collector(&collector, source, kinds, settings);
        }
        // A collector dropped by `reset` answers with nothing.
        Ok(answer.await.unwrap_or_default())
    }

    async fn from_direct(
        self: &Arc<Self>,
        game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
        settings: &Settings,
        options: DirectOptions<'_>,
    ) -> Landed {
        let mut landed: Landed = IndexMap::new();
        if kinds.is_empty() {
            return landed;
        }
        let upgrade = options.upgrade;
        let mut tried: HashMap<ArtKind, usize> = HashMap::new();
        for source in self.configured_sources(settings) {
            let wanted: Vec<ArtKind> = kinds
                .iter()
                .copied()
                .filter(|k| {
                    !landed.contains_key(k) && tried.get(k).copied().unwrap_or(0) < MAX_DIRECT_URLS
                })
                .collect();
            if wanted.is_empty() {
                break;
            }
            // A source with no id for this game is skipped outright: no request, no wait in its collector.
            if !usable_for(source.as_ref(), ids) {
                continue;
            }
            let found = match self
                .collect(&source, game, ids, &wanted, settings, options.lookahead)
                .await
            {
                Ok(found) => found,
                Err(err) => {
                    self.log.warn(format!(
                        "{}: candidates failed for \"{}\": {}",
                        source.id().as_str(),
                        game.title,
                        describe_error(&err)
                    ));
                    continue;
                }
            };
            for kind in wanted {
                let Some(candidates) = found.get(&kind) else {
                    continue;
                };
                for candidate in candidates {
                    if tried.get(&kind).copied().unwrap_or(0) >= MAX_DIRECT_URLS
                        || landed.contains_key(&kind)
                    {
                        break;
                    }
                    let Some(url) = candidate.url.as_deref().filter(|u| !u.is_empty()) else {
                        continue;
                    };
                    if upgrade && kind == ArtKind::Cover && !usable_for_upgrade(candidate) {
                        continue;
                    }
                    if self.known_missing(&game.id, kind, url, options.force) {
                        continue;
                    }
                    *tried.entry(kind).or_insert(0) += 1;
                    if self.settled(&game.id, kind, upgrade) {
                        landed.insert(kind, candidate.source.clone());
                        break;
                    }
                    let quality =
                        (upgrade && kind == ArtKind::Cover).then_some(MediaBatchItemQuality::Full);
                    if self
                        .download(
                            &game.id,
                            kind,
                            DownloadTarget {
                                url: Some(url),
                                policy: candidate.policy.as_ref(),
                                height: candidate.height.map(|h| h as f64),
                            },
                            Some(candidate.source.as_str()),
                            quality,
                        )
                        .await
                    {
                        landed.insert(kind, candidate.source.clone());
                        break;
                    }
                }
            }
        }
        landed
    }

    // --- step 4: SteamGridDB search ----------------------------------------------

    async fn from_steam_grid_db(&self, game: &Game, settings: &Settings) -> anyhow::Result<bool> {
        let Some(steam_grid_db) = &self.steam_grid_db else {
            return Ok(false);
        };
        let result = steam_grid_db(game.clone(), settings.clone()).await?;
        let Some(cover) = result
            .as_ref()
            .and_then(|r| r.media.cover.as_deref())
            .filter(|c| !c.is_empty())
        else {
            return Ok(false);
        };
        if self.settled(&game.id, ArtKind::Cover, false) {
            return Ok(true);
        }
        Ok(self
            .download(
                &game.id,
                ArtKind::Cover,
                DownloadTarget {
                    url: Some(cover),
                    policy: None,
                    height: None,
                },
                Some("steamgriddb"),
                None,
            )
            .await)
    }
}

#[derive(Clone)]
pub struct CoverLane {
    inner: Arc<Inner>,
}

impl CoverLane {
    pub async fn run_cover_lane(
        &self,
        game: &Game,
        ids: &ArtIds,
        options: CoverLaneOptions,
    ) -> anyhow::Result<CoverLaneOutcome> {
        let inner = &self.inner;
        let settings = inner.settings.get();
        if options.stage == CoverLaneStage::Network && options.offline {
            return Ok(CoverLaneOutcome::of(false));
        }
        if inner.land_seeds(&game.id, &settings, &options).await {
            let source = if options.stage == CoverLaneStage::Local {
                ArtSourceId::SteamCache
            } else {
                ArtSourceId::StoreImport
            };
            return Ok(CoverLaneOutcome::landed(CoverLaneSource::Art(source)));
        }
        if options.seed_only || inner.settled(&game.id, ArtKind::Cover, options.force) {
            return Ok(CoverLaneOutcome::of(inner.settled(
                &game.id,
                ArtKind::Cover,
                false,
            )));
        }
        let fresh = inner
            .library
            .get_game(&game.id)
            .unwrap_or_else(|| game.clone());
        if options.stage == CoverLaneStage::Local {
            let mut local = inner
                .from_local(&fresh, ids, &[ArtKind::Cover], &settings)
                .await;
            return Ok(match local.shift_remove(&ArtKind::Cover) {
                Some(source) => CoverLaneOutcome::landed(CoverLaneSource::Art(source)),
                None => CoverLaneOutcome::of(false),
            });
        }
        if options.cover_only {
            return Ok(CoverLaneOutcome::of(false));
        }
        let mut direct = inner
            .from_direct(
                &fresh,
                ids,
                &[ArtKind::Cover],
                &settings,
                DirectOptions {
                    upgrade: false,
                    force: options.force,
                    lookahead: options.lookahead.as_ref(),
                },
            )
            .await;
        if let Some(source) = direct.shift_remove(&ArtKind::Cover) {
            return Ok(CoverLaneOutcome::landed(CoverLaneSource::Art(source)));
        }
        if !has_platform_id(ids) && inner.from_steam_grid_db(&fresh, &settings).await? {
            return Ok(CoverLaneOutcome::landed(CoverLaneSource::SteamGridDb));
        }
        Ok(CoverLaneOutcome::of(inner.settled(
            &game.id,
            ArtKind::Cover,
            false,
        )))
    }

    /// Seeds, local caches, then direct sources, for the given kinds the game is missing; returns the kinds landed.
    pub async fn fill_kinds(
        &self,
        game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
        options: Option<FillKindsOptions>,
    ) -> HashSet<ArtKind> {
        let inner = &self.inner;
        let options = options.unwrap_or_default();
        let settings = inner.settings.get();
        let force = options.force == Some(true);
        let offline = options.offline == Some(true);
        let upgrade_cover = options.upgrade_cover == Some(true);
        let wanted: Vec<ArtKind> = kinds
            .iter()
            .copied()
            .filter(|k| {
                *k != ArtKind::Screenshot
                    && !inner.settled(&game.id, *k, upgrade_cover && *k == ArtKind::Cover)
            })
            .collect();
        if wanted.is_empty() {
            return HashSet::new();
        }
        let mut landed: Landed = IndexMap::new();
        // The seeds the cover lane deferred (store hero / logo / icon URLs, a provider's files) cost no lookup.
        if !upgrade_cover {
            if let Some(seeds) = options.seeds.as_deref().filter(|s| !s.is_empty()) {
                for kind in &wanted {
                    for seed in seeds {
                        if seed.game_id != game.id || seed.kind != *kind {
                            continue;
                        }
                        let has_path = truthy(seed.path.as_deref());
                        if offline && !has_path {
                            continue;
                        }
                        if inner
                            .land_seed(seed, &settings, SeedLandOptions { force, offline })
                            .await
                        {
                            landed.insert(
                                *kind,
                                if has_path {
                                    ArtSourceId::SteamCache
                                } else {
                                    ArtSourceId::StoreImport
                                },
                            );
                            break;
                        }
                    }
                }
            }
        }
        if !upgrade_cover {
            let rest: Vec<ArtKind> = wanted
                .iter()
                .copied()
                .filter(|k| !landed.contains_key(k))
                .collect();
            for (kind, source) in inner.from_local(game, ids, &rest, &settings).await {
                landed.insert(kind, source);
            }
        }
        if offline {
            return landed.keys().copied().collect();
        }
        let rest: Vec<ArtKind> = wanted
            .iter()
            .copied()
            .filter(|k| !landed.contains_key(k))
            .collect();
        let direct = inner
            .from_direct(
                game,
                ids,
                &rest,
                &settings,
                DirectOptions {
                    upgrade: upgrade_cover,
                    force,
                    lookahead: options.lookahead.as_ref(),
                },
            )
            .await;
        for (kind, source) in direct {
            landed.insert(kind, source);
        }
        landed.keys().copied().collect()
    }

    /// Drop the local indexes (a new batch starts while the full lane still runs: new files must be seen).
    pub fn reset_local(&self) {
        self.inner.local_art.reset();
    }

    /// Both lanes drained: drop the local indexes, the batch memo, the host budgets and any batch collector.
    pub fn reset(&self) {
        let inner = &self.inner;
        inner.local_art.reset();
        inner.answers.lock().clear();
        inner.host_failures.lock().clear();
        let collectors: Vec<Arc<Mutex<BatchCollector>>> = inner
            .collectors
            .lock()
            .drain()
            .map(|(_, collector)| collector)
            .collect();
        for collector in collectors {
            let (timer, waiters) = {
                let mut current = collector.lock();
                (current.timer.take(), std::mem::take(&mut current.waiters))
            };
            if let Some(timer) = timer {
                timer.abort();
            }
            for w in waiters {
                let _ = w.resolve.send(ArtCandidates::default());
            }
        }
    }
}

pub fn create_cover_lane(deps: CoverLaneDeps) -> CoverLane {
    CoverLane {
        inner: Arc::new(Inner {
            library: deps.library,
            image_cache: deps.image_cache,
            settings: deps.settings,
            local_art: deps.local_art,
            direct_sources: deps.direct_sources,
            batcher: deps.batcher,
            log: deps.log,
            steam_grid_db: deps.steam_grid_db,
            downloads: Gate::new(COVER_DOWNLOADS),
            collectors: Mutex::new(HashMap::new()),
            answers: Mutex::new(HashMap::new()),
            host_failures: Mutex::new(HashMap::new()),
        }),
    }
}
