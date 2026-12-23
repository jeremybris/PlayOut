// Port of src/main/scrapers/metadata-service.bench.test.ts.
//
// Simulated-time benchmark of the art pipeline (docs/ARCHITECTURE.md 4.6 "Art pipeline"): how long a library of N
// games takes to show its first cover, 90 % of its covers, every locally available cover, every cover and the final
// "done", with stub scrapers, local caches and direct sources whose per-request cost mimics the real rate limits.
// Returns at once unless PLAYOUT_BENCH=1:
//
//   PLAYOUT_BENCH=1 cargo test -p playout-core metadata_service_bench -- --nocapture
//   PLAYOUT_BENCH=1 PLAYOUT_BENCH_GAMES=3000 cargo test -p playout-core metadata_service_bench -- --nocapture
//
// The clock is tokio's paused one: every stub sleeps for its cost and time jumps to the next timer whenever nothing
// is left to do, so a 3,000-game library "runs" in seconds of real time and the numbers are the simulated
// wall-clock, not this machine's speed. The "before" column is a recorded profile, not a re-run: the single FIFO
// queue the service had until the cover lane (CONCURRENCY = 2, text chain first, art per kind through `artPriority`;
// owned imports downloaded store art with 4 workers first) no longer exists, so those figures are the ones
// ARCHITECTURE.md 4.6 was written against and are not tied to today's cost model. "After" is measured here, with the
// cover lane + full lane of today's service.
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::join_all;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    ArtKind, Game, MediaKind, MetadataCandidate, MetadataLane, MetadataProgressStatus, OwnedGame,
    PlayOutEvent, PlayOutEventName, ScannedGame, ScraperId, Settings, SourceId, StoreSourceId,
};
use regex::Regex;
use serde_json::{json, Value};
use tokio::sync::OnceCell;
use tokio::time::{sleep_until, Instant};

use super::cover_lane::LocalArtLookup;
use super::gog_api::gog_product_id_of;
use super::image_cache::{safe_game_id, ImageCache, ImageCacheStub};
use super::metadata_service::{create_metadata_service, MetadataServiceOptions};
use super::metadata_service_tests::support::{
    art_path, art_url, found, hltb_times, players, scraped, sleep_ms, Harness,
};
use super::steam_store::steam_app_id_of;
use super::types::{
    ArtCandidates, ArtGame, ArtIds, ArtSeed, ArtSourceId, DirectArtSource, EnqueueOptions,
    MediaPolicy, MetadataDeps, MetadataService, ScrapedResult, Scraper,
};
use crate::logger::Logger;
use crate::services::library_service::RemoteMediaImport;

fn bench() -> bool {
    std::env::var("PLAYOUT_BENCH").is_ok_and(|v| v == "1")
}

fn games() -> usize {
    std::env::var("PLAYOUT_BENCH_GAMES")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|n| *n != 0)
        .unwrap_or(300)
        .max(1) as usize
}

/// How often the drain looks at the simulated clock.
const STEP_MS: u64 = 50;
/// Give up (and fail) when a scenario has not drained after this much simulated time.
const CAP_MS: i64 = 12 * 60 * 60 * 1000;

// ---------------------------------------------------------------------------
// Cost model (per request, ms). The real limiters are token buckets; a long queue through one behaves like a
// serial slot every 1/perSecond s, which is what `Slot` reproduces.
// ---------------------------------------------------------------------------

mod cost {
    /// store.steampowered.com appdetails: RateLimiter(1, 2) → 1 request / 2 s, shared by every Steam game.
    pub const STEAM_STORE: u64 = 2000;
    /// CDN GET (a hit or a 404): no limiter, plain network latency.
    pub const CDN: u64 = 150;
    /// IGDB RateLimiter(4, 1).
    pub const IGDB: u64 = 250;
    /// SteamGridDB RateLimiter(3, 3).
    pub const SGDB: u64 = 333;
    /// TheGamesDB RateLimiter(2, 2).
    pub const TGDB: u64 = 500;
    /// GOG api RateLimiter(2, 2).
    pub const GOG: u64 = 500;
    /// HowLongToBeat RateLimiter(1, 1).
    pub const HLTB: u64 = 1000;
    /// One image download (image-cache importRemote): CDN hosts, no gate.
    pub const DOWNLOAD: u64 = 150;
    /// One local copy (image-cache importLocal): the cold probe of 4.6 landed 5,200 covers in 10.8 s with 16 in
    /// flight after a 1.06 s index, i.e. ~1.9 ms per cover effective = ~15 ms per copy at 16 in flight (warm: 5.2 s).
    pub const COPY: u64 = 15;
    /// Building the local indexes on the first lookup, cold (the 2026-11-02 16:05 probe: assetcache.vdf, 9,790
    /// folders and the Galaxy webcache read from disk in 1,060 ms; warm runs do it in ~43 ms). The cold number is
    /// used so the first-cover bound below is one the model can actually miss.
    pub const INDEX: u64 = 1060;
    /// One index lookup.
    pub const LOOKUP: u64 = 1;
}

#[derive(Clone, Copy, Default)]
struct SlotState {
    next: Option<Instant>,
    requests: u64,
    busy_ms: u64,
}

/// Serial slot limiter: callers are served in order, one every `interval_ms` of simulated time.
struct Slot {
    interval_ms: u64,
    state: Mutex<SlotState>,
}

impl Slot {
    fn new(interval_ms: u64) -> Self {
        Slot {
            interval_ms,
            state: Mutex::default(),
        }
    }

    async fn take(&self) {
        let done = {
            let mut state = self.state.lock();
            let now = Instant::now();
            let at = state.next.map_or(now, |next| next.max(now));
            let done = at + Duration::from_millis(self.interval_ms);
            state.next = Some(done);
            state.requests += 1;
            state.busy_ms += self.interval_ms;
            done
        };
        sleep_until(done).await;
    }
}

#[derive(Default)]
struct Downloads {
    count: usize,
    misses: usize,
    in_flight: usize,
    peak: usize,
    urls: Vec<String>,
}

struct Services {
    steam_store: Slot,
    igdb: Slot,
    sgdb: Slot,
    tgdb: Slot,
    gog: Slot,
    hltb: Slot,
    downloads: Mutex<Downloads>,
    copies: Mutex<usize>,
}

fn new_services() -> Arc<Services> {
    Arc::new(Services {
        steam_store: Slot::new(cost::STEAM_STORE),
        igdb: Slot::new(cost::IGDB),
        sgdb: Slot::new(cost::SGDB),
        tgdb: Slot::new(cost::TGDB),
        gog: Slot::new(cost::GOG),
        hltb: Slot::new(cost::HLTB),
        downloads: Mutex::default(),
        copies: Mutex::default(),
    })
}

/// `{ title, metadata: { ...TEXT, sources }, media }`.
fn with_text(game: &Game, id: ScraperId, external_id: &str, media: Value) -> ScrapedResult {
    scraped(json!({
        "title": game.title,
        "metadata": {
            "description": "A game.",
            "genres": ["Action"],
            "developers": ["Studio"],
            "releaseDate": "2015-01-01",
            "sources": { (id.as_str()): external_id }
        },
        "media": media
    }))
}

const SGDB_KINDS: &[ArtKind] = &[ArtKind::Cover, ArtKind::Hero, ArtKind::Logo, ArtKind::Icon];

/// A stub scraper with the request pattern of the real one (number of API calls per search / fetch, which calls run
/// in parallel, what each returns) and the per-request cost above.
struct StubScraper {
    id: ScraperId,
    svc: Arc<Services>,
}

fn stub_scrapers(svc: &Arc<Services>) -> Vec<Arc<dyn Scraper>> {
    [
        ScraperId::Steam,
        ScraperId::Gog,
        ScraperId::Igdb,
        ScraperId::Thegamesdb,
        ScraperId::Steamgriddb,
    ]
    .map(|id| {
        Arc::new(StubScraper {
            id,
            svc: Arc::clone(svc),
        }) as Arc<dyn Scraper>
    })
    .to_vec()
}

#[async_trait]
impl Scraper for StubScraper {
    fn id(&self) -> ScraperId {
        self.id
    }

    fn is_configured(&self, _settings: &Settings) -> bool {
        true
    }

    fn art_kinds(&self) -> Option<&'static [ArtKind]> {
        (self.id == ScraperId::Steamgriddb).then_some(SGDB_KINDS)
    }

    async fn search(
        &self,
        game: &Game,
        _settings: &Settings,
        _query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        match self.id {
            ScraperId::Steam => {
                if steam_app_id_of(game).is_none() {
                    return Ok(Vec::new());
                }
                // appdetails (cached for the fetch)
                self.svc.steam_store.take().await;
            }
            ScraperId::Gog => {
                if gog_product_id_of(game).is_none() {
                    return Ok(Vec::new());
                }
                // products/<id> (cached for the fetch)
                self.svc.gog.take().await;
            }
            // games search
            ScraperId::Igdb => self.svc.igdb.take().await,
            // Games/ByGameName (entry cached for the fetch)
            ScraperId::Thegamesdb => self.svc.tgdb.take().await,
            // games/steam/<appid> or search/autocomplete
            ScraperId::Steamgriddb => self.svc.sgdb.take().await,
            other => unreachable!("no stub for {other}"),
        }
        let external_id = format!("{}-{}", self.id, game.external_id);
        Ok(vec![found(self.id, &external_id, &game.title)])
    }

    async fn fetch(
        &self,
        game: &Game,
        candidate: &MetadataCandidate,
        _settings: &Settings,
        kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        let external_id = candidate.external_id.as_str();
        let shots = |base: &str, count: usize| -> Vec<String> {
            (1..=count).map(|i| format!("{base}/ss_{i}.jpg")).collect()
        };
        Ok(match self.id {
            ScraperId::Steam => {
                // fetch: appdetails from the cache, then three HEADs on the CDN in parallel (cover, hero, logo).
                tokio::join!(
                    sleep_ms(cost::CDN),
                    sleep_ms(cost::CDN),
                    sleep_ms(cost::CDN)
                );
                let app_id = steam_app_id_of(game).expect("a Steam game").to_string();
                let cdn = format!("https://cdn.example/steam/apps/{app_id}");
                let media = json!({
                    "cover": format!("{cdn}/library_600x900_2x.jpg"),
                    "hero": format!("{cdn}/library_hero.jpg"),
                    "logo": format!("{cdn}/logo.png"),
                    "screenshots": shots(&cdn, 4)
                });
                with_text(game, self.id, &app_id, media)
            }
            ScraperId::Gog => {
                // gamesdb release
                self.svc.gog.take().await;
                let id = gog_product_id_of(game).expect("a GOG game");
                let base = format!("https://images.example/gog/{id}");
                let media = json!({
                    "cover": format!("{base}/cover.jpg"),
                    "hero": format!("{base}/hero.jpg"),
                    "screenshots": shots(&base, 2)
                });
                with_text(game, self.id, &id, media)
            }
            ScraperId::Igdb => {
                // games by id
                self.svc.igdb.take().await;
                // logos
                self.svc.igdb.take().await;
                let base = format!("https://images.example/igdb/{external_id}");
                let media = json!({
                    "cover": format!("{base}/cover.jpg"),
                    "screenshots": shots(&base, 3)
                });
                with_text(game, self.id, external_id, media)
            }
            ScraperId::Thegamesdb => {
                // Games/Images (developer/publisher/genre tables are cached after the first game)
                self.svc.tgdb.take().await;
                let cover = format!("https://images.example/tgdb/{external_id}/boxart.jpg");
                with_text(game, self.id, external_id, json!({ "cover": cover }))
            }
            ScraperId::Steamgriddb => {
                // One request per kind asked for (grids, heroes, logos, icons; all four when none is named), in
                // parallel, all through the same limiter: the cover lane asks for the grid only.
                let wanted = match kinds {
                    Some(kinds) if !kinds.is_empty() => {
                        let asked = kinds.iter().filter(|k| **k != ArtKind::Screenshot);
                        asked.count()
                    }
                    _ => SGDB_KINDS.len(),
                };
                join_all((0..wanted).map(|_| self.svc.sgdb.take())).await;
                let base = format!("https://cdn.example/sgdb/{external_id}");
                scraped(json!({
                    "title": game.title,
                    "metadata": { "sources": { "steamgriddb": external_id } },
                    "media": {
                        "cover": format!("{base}/grid.png"),
                        "hero": format!("{base}/hero.png"),
                        "logo": format!("{base}/logo.png"),
                        "icon": format!("{base}/icon.png")
                    }
                }))
            }
            other => unreachable!("no stub for {other}"),
        })
    }
}

// PORT-NOTE: the TS stub also answered importHostCopy, importCustom, moveGame, resolve and the Steam thumbnails, which
// the metadata service never calls; the Rust seam has only the three methods it does call.
struct StubImageCache {
    svc: Arc<Services>,
    failing: fn(&str) -> bool,
}

#[async_trait]
impl ImageCacheStub for StubImageCache {
    async fn import_remote(
        &self,
        game_id: &str,
        kind: MediaKind,
        url: &str,
        index: Option<i64>,
        _policy: Option<&MediaPolicy>,
    ) -> Option<String> {
        {
            let mut downloads = self.svc.downloads.lock();
            downloads.count += 1;
            downloads.urls.push(url.to_string());
            downloads.in_flight += 1;
            downloads.peak = downloads.peak.max(downloads.in_flight);
        }
        sleep_ms(cost::DOWNLOAD).await;
        let mut downloads = self.svc.downloads.lock();
        downloads.in_flight -= 1;
        if (self.failing)(url) {
            downloads.misses += 1;
            return None;
        }
        let index = index.map(|index| format!("-{index}")).unwrap_or_default();
        Some(format!(
            "media://cache/{}/{kind}{index}.jpg?v=1",
            safe_game_id(game_id)
        ))
    }

    async fn import_local(&self, game_id: &str, kind: MediaKind, _path: &Path) -> Option<String> {
        *self.svc.copies.lock() += 1;
        sleep_ms(cost::COPY).await;
        Some(format!(
            "media://cache/{}/{kind}.jpg?v=local",
            safe_game_id(game_id)
        ))
    }

    async fn remove(&self, _game_id: &str, _kind: Option<MediaKind>) {}
}

// ---------------------------------------------------------------------------
// Synthetic library: 60% Steam, 20% Epic, 20% GOG, interleaved the way a multi-store scan or import lands them.
// Of the Steam games, 44 % have a cover in the local librarycache (the measured share of this PC, research 13.2),
// 92 % of the rest are on the Steam CDN, the remaining ~4.5 % only on SteamGridDB. Epic and GOG covers come from
// the stores' own image servers (Galaxy's webcache is left out so the Steam numbers stay the pessimistic case).
// ---------------------------------------------------------------------------

const MIX: [(StoreSourceId, usize); 3] = [
    (StoreSourceId::Steam, 3),
    (StoreSourceId::Epic, 1),
    (StoreSourceId::Gog, 1),
];
const LOCAL_SHARE: i64 = 44;
/// `LOCAL_SHARE + Math.round(0.92 * (100 - LOCAL_SHARE))`.
const CDN_SHARE: i64 = 96;

fn mix_total() -> usize {
    MIX.iter().map(|(_, weight)| weight).sum()
}

fn source_at(i: usize) -> StoreSourceId {
    let mut slot = i % mix_total();
    for (source, weight) in MIX {
        if slot < weight {
            return source;
        }
        slot -= weight;
    }
    MIX[0].0
}

fn bucket(app_id: i64) -> i64 {
    (app_id * 7919) % 100
}

fn has_local_cover(app_id: i64) -> bool {
    bucket(app_id) < LOCAL_SHARE
}

fn on_cdn(app_id: i64) -> bool {
    bucket(app_id) < CDN_SHARE
}

fn synthetic_scanned(i: usize) -> ScannedGame {
    let (external_id, extra) = match source_at(i) {
        StoreSourceId::Steam => (
            (10_000 + i).to_string(),
            json!({ "steamAppId": 10_000 + i }),
        ),
        StoreSourceId::Gog => {
            let id = (1_200_000_000 + i).to_string();
            (id.clone(), json!({ "gogProductId": id }))
        }
        _ => (
            format!("app-{i}"),
            json!({ "epicAppName": format!("app-{i}") }),
        ),
    };
    let source = source_at(i).as_str();
    serde_json::from_value(json!({
        "source": source,
        "externalId": external_id,
        "platformId": source,
        "title": format!("Game {i}"),
        "launch": { "kind": "uri", "uri": format!("{source}://run/{external_id}") },
        "tracking": { "mode": "installDir", "installDir": format!("C:\\Games\\{source}\\{i}") },
        "extra": extra
    }))
    .expect("a valid scan")
}

fn synthetic_owned(i: usize) -> (StoreSourceId, OwnedGame) {
    let scanned = synthetic_scanned(i);
    let source = source_at(i);
    // Steam seeds have the shape accounts/steam.rs builds (`/steam/apps/<appid>/library_600x900_2x.jpg`), which is
    // what the cover lane's `_2x` -> `library_600x900.jpg` fallback keys on.
    let (base, cover) = if source == StoreSourceId::Steam {
        (
            format!("https://cdn.example/steam/apps/{}", scanned.external_id),
            "library_600x900_2x.jpg",
        )
    } else {
        (
            format!("https://cdn.example/{source}/{}", scanned.external_id),
            "cover.jpg",
        )
    };
    let game = OwnedGame {
        external_id: scanned.external_id,
        title: scanned.title,
        cover_url: Some(format!("{base}/{cover}")),
        hero_url: Some(format!("{base}/library_hero.jpg")),
        logo_url: Some(format!("{base}/logo.png")),
        extra: scanned.extra,
        ..Default::default()
    };
    (source, game)
}

fn steam_app_of_url(url: &str) -> Option<i64> {
    static APP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"steam/apps/([0-9]+)/").expect("valid"));
    APP.captures(url)?[1].parse().ok()
}

/// Store CDN seeds: 15 % of Steam `_2x` covers 404 (older apps); the fallback `library_600x900.jpg` always exists.
fn missing_seed(url: &str) -> bool {
    steam_app_of_url(url)
        .is_some_and(|app_id| app_id % 20 < 3 && url.ends_with("library_600x900_2x.jpg"))
}

/// Direct Steam CDN: both the `_2x` and the plain cover 404 for the ~4.5 % of apps that are only on SteamGridDB.
fn missing_direct(url: &str) -> bool {
    steam_app_of_url(url).is_some_and(|app_id| !on_cdn(app_id) && url.contains("cdn.direct"))
}

/// Stub of the local registry: one index build on the first lookup, then a 1 ms lookup per game.
#[derive(Default)]
struct StubLocalArt {
    index: Mutex<Arc<OnceCell<()>>>,
    lookups: Mutex<usize>,
    indexed: Mutex<usize>,
}

#[async_trait]
impl LocalArtLookup for StubLocalArt {
    async fn lookup(
        &self,
        game: &Game,
        _ids: &ArtIds,
        _kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        let index = Arc::clone(&self.index.lock());
        index
            .get_or_init(|| async {
                *self.indexed.lock() += 1;
                sleep_ms(cost::INDEX).await;
            })
            .await;
        *self.lookups.lock() += 1;
        sleep_ms(cost::LOOKUP).await;
        let mut out = ArtCandidates::new();
        if let Some(app_id) = steam_app_id_of(game).filter(|app_id| has_local_cover(*app_id)) {
            let path = format!("C:\\Steam\\appcache\\librarycache\\{app_id}\\library_600x900.jpg");
            let cover = art_path(
                ArtKind::Cover,
                ArtSourceId::SteamCache,
                Path::new(&path),
                Some((300, 450)),
            );
            out.insert(ArtKind::Cover, vec![cover]);
        }
        Ok(out)
    }

    fn reset(&self) {
        *self.index.lock() = Arc::default();
    }
}

/// A direct source made of URL templates (no request).
struct TemplateSource {
    id: ArtSourceId,
    urls: fn(&Game, ArtKind) -> Option<Vec<String>>,
}

#[async_trait]
impl DirectArtSource for TemplateSource {
    fn id(&self) -> ArtSourceId {
        self.id
    }

    fn is_configured(&self, _settings: &Settings) -> bool {
        true
    }

    fn batch_size(&self) -> usize {
        1
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        _settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        let mut out = IndexMap::new();
        for ArtGame { game, .. } in games {
            let mut candidates = ArtCandidates::new();
            for kind in kinds {
                if let Some(urls) = (self.urls)(game, *kind) {
                    let list = urls.iter().map(|url| art_url(*kind, self.id, url));
                    candidates.insert(*kind, list.collect());
                }
            }
            if !candidates.is_empty() {
                out.insert(game.id.clone(), candidates);
            }
        }
        Ok(out)
    }
}

/// SteamGridDB's batched grids: one request per kind per batch of up to 50 appids, through SteamGridDB's limiter.
struct SgdbPlatform(Arc<Services>);

#[async_trait]
impl DirectArtSource for SgdbPlatform {
    fn id(&self) -> ArtSourceId {
        ArtSourceId::SteamgriddbPlatform
    }

    fn is_configured(&self, _settings: &Settings) -> bool {
        true
    }

    fn batch_size(&self) -> usize {
        50
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        _settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        let mut out: IndexMap<String, ArtCandidates> = IndexMap::new();
        for kind in kinds {
            self.0.sgdb.take().await;
            for ArtGame { game, .. } in games {
                let Some(app_id) = steam_app_id_of(game) else {
                    continue;
                };
                let url = format!("https://cdn.direct/sgdb/{app_id}/{kind}.png");
                out.entry(game.id.clone())
                    .or_default()
                    .insert(*kind, vec![art_url(*kind, self.id(), &url)]);
            }
        }
        Ok(out)
    }
}

/// Stubs of the direct sources: Steam CDN / GOG / Epic templates (no request) and SteamGridDB's batched grids.
fn stub_direct_sources(svc: &Arc<Services>) -> Vec<Arc<dyn DirectArtSource>> {
    let steam_cdn = TemplateSource {
        id: ArtSourceId::SteamCdn,
        urls: |game, kind| {
            let base = format!("https://cdn.direct/steam/apps/{}", steam_app_id_of(game)?);
            match kind {
                ArtKind::Cover => Some(vec![
                    format!("{base}/library_600x900_2x.jpg"),
                    format!("{base}/library_600x900.jpg"),
                ]),
                ArtKind::Hero => Some(vec![format!("{base}/library_hero.jpg")]),
                ArtKind::Logo => Some(vec![format!("{base}/logo.png")]),
                _ => None,
            }
        },
    };
    let gog_images = TemplateSource {
        id: ArtSourceId::GogImages,
        urls: |game, kind| {
            let id = gog_product_id_of(game)?;
            matches!(kind, ArtKind::Cover | ArtKind::Hero)
                .then(|| vec![format!("https://images.direct/gog/{id}/{kind}.jpg")])
        },
    };
    let epic_catalog = TemplateSource {
        id: ArtSourceId::EpicCatalog,
        urls: |game, kind| {
            let skip = matches!(kind, ArtKind::Icon | ArtKind::Screenshot);
            (game.source == SourceId::Epic && !skip).then(|| {
                vec![format!(
                    "https://cdn.direct/epic/{}/{kind}.jpg",
                    game.external_id
                )]
            })
        },
    };
    vec![
        Arc::new(steam_cdn),
        Arc::new(gog_images),
        Arc::new(epic_catalog),
        Arc::new(SgdbPlatform(Arc::clone(svc))),
    ]
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Timeline {
    t0: Instant,
    first_cover_ms: Option<i64>,
    covers_90_ms: Option<i64>,
    local_covers_ms: Option<i64>,
    all_covers_ms: Option<i64>,
    /// The first full-lane game reported done (text + art + HLTB): the covers must all be in before this.
    first_done_ms: Option<i64>,
    all_done_ms: Option<i64>,
    changed_events: usize,
    /// Busiest simulated second: how many library:changed events the renderer would debounce there.
    peak_events_per_second: usize,
    covered: HashSet<String>,
    /// When each downloaded cover (store seed, CDN, SteamGridDB: anything that is not a local copy) landed.
    cdn_cover_times: Vec<i64>,
    per_second: HashMap<i64, usize>,
    local_covered: usize,
}

impl Timeline {
    fn now(&self) -> i64 {
        self.t0.elapsed().as_millis() as i64
    }
}

fn watch(h: &Harness, ids: &[String], local_ids: &HashSet<String>) -> Arc<Mutex<Timeline>> {
    let want: HashSet<String> = ids.iter().cloned().collect();
    let local_ids = local_ids.clone();
    let timeline = Arc::new(Mutex::new(Timeline {
        t0: Instant::now(),
        first_cover_ms: None,
        covers_90_ms: None,
        local_covers_ms: None,
        all_covers_ms: None,
        first_done_ms: None,
        all_done_ms: None,
        changed_events: 0,
        peak_events_per_second: 0,
        covered: HashSet::new(),
        cdn_cover_times: Vec::new(),
        per_second: HashMap::new(),
        local_covered: 0,
    }));
    let library = Arc::clone(&h.library);
    let shared = Arc::clone(&timeline);
    let _ = h.events.on(PlayOutEventName::LibraryChanged, move |event| {
        let PlayOutEvent::LibraryChanged(payload) = event else {
            return;
        };
        let mut guard = shared.lock();
        let tl = &mut *guard;
        let at = tl.now();
        tl.changed_events += 1;
        let count = tl.per_second.entry(at / 1000).or_default();
        *count += 1;
        tl.peak_events_per_second = tl.peak_events_per_second.max(*count);
        for id in payload.game_ids.iter().flatten() {
            if !want.contains(id) || tl.covered.contains(id) {
                continue;
            }
            let Some(game) = library.get_game(id).filter(|g| g.media.cover.is_some()) else {
                continue;
            };
            tl.covered.insert(id.clone());
            let sources = game.metadata.sources.as_ref();
            let from = sources.and_then(|s| s.get("art:cover")).map_or("", |s| s);
            if !["-cache", "-files", "-media"]
                .iter()
                .any(|end| from.ends_with(end))
            {
                tl.cdn_cover_times.push(at);
            }
            tl.first_cover_ms.get_or_insert(at);
            // `Math.ceil(0.9 * want.size)`.
            if tl.covered.len() >= (want.len() * 9).div_ceil(10) {
                tl.covers_90_ms.get_or_insert(at);
            }
            if local_ids.contains(id) {
                tl.local_covered += 1;
                if tl.local_covered == local_ids.len() {
                    tl.local_covers_ms = Some(at);
                }
            }
            if tl.covered.len() == want.len() {
                tl.all_covers_ms = Some(at);
            }
        }
    });
    let shared = Arc::clone(&timeline);
    let _ = h
        .events
        .on(PlayOutEventName::MetadataProgress, move |event| {
            let PlayOutEvent::MetadataProgress(p) = event else {
                return;
            };
            let mut tl = shared.lock();
            let at = tl.now();
            if p.lane == Some(MetadataLane::Full) && p.status != MetadataProgressStatus::Pending {
                tl.first_done_ms.get_or_insert(at);
            }
            if p.queued == Some(0) {
                tl.all_done_ms.get_or_insert(at);
            }
        });
    timeline
}

async fn drain(timeline: &Mutex<Timeline>) {
    loop {
        {
            let tl = timeline.lock();
            if tl.all_done_ms.is_some() || tl.now() >= CAP_MS {
                return;
            }
        }
        sleep_ms(STEP_MS).await;
    }
}

/// `beforeEach`: the shared harness with every key set.
async fn bench_harness() -> Harness {
    let h = Harness::new().await;
    h.patch_settings(|s| {
        s.scrapers.steamgriddb.api_key = "bench".to_string();
        s.scrapers.igdb.client_id = "bench".to_string();
        s.scrapers.igdb.client_secret = "bench".to_string();
        s.scrapers.thegamesdb.api_key = "bench".to_string();
        s.scrapers.local_art = true;
    });
    h
}

fn create_service(
    h: &Harness,
    svc: &Arc<Services>,
    failing: fn(&str) -> bool,
    local_art: &Arc<StubLocalArt>,
) -> MetadataService {
    let cache = StubImageCache {
        svc: Arc::clone(svc),
        failing,
    };
    let hltb_slot = Arc::clone(svc);
    create_metadata_service(
        MetadataDeps {
            settings: Arc::clone(&h.settings),
            library: Arc::clone(&h.library),
            image_cache: Arc::new(ImageCache::stubbed(
                Path::new("C:\\bench\\media"),
                Arc::new(cache),
            )),
            events: Arc::clone(&h.events),
            resources_dir: h.dir().join("resources"),
            log: Logger::silent(),
            game_database: None,
        },
        MetadataServiceOptions {
            scrapers: Some(stub_scrapers(svc)),
            hltb_lookup: Some(Arc::new(move |_, _, _| {
                let svc = Arc::clone(&hltb_slot);
                async move {
                    svc.hltb.take().await;
                    Ok(Some(hltb_times(json!({ "main": 10 }))))
                }
                .boxed()
            })),
            steam_current_players: Some(players(|| None)),
            resume_pending: Some(false),
            local_art: Some(Arc::clone(local_art) as Arc<dyn LocalArtLookup>),
            direct_sources: Some(stub_direct_sources(svc)),
            ..Default::default()
        },
    )
}

/// The games a local Steam cache holds a cover of.
fn local_ids_of(h: &Harness, ids: &[String]) -> HashSet<String> {
    ids.iter()
        .filter(|id| steam_app_id_of(&h.game(id)).is_some_and(has_local_cover))
        .cloned()
        .collect()
}

fn fmt_ms(ms: Option<i64>) -> String {
    match ms {
        None => "never".to_string(),
        Some(ms) if ms >= 60_000 => format!("{:.1} min", ms as f64 / 60_000.0),
        Some(ms) => format!("{:.1} s", ms as f64 / 1000.0),
    }
}

fn cdn_rate(tl: &Timeline) -> Option<f64> {
    let times = &tl.cdn_cover_times;
    if times.len() < 2 {
        return None;
    }
    let span = times[times.len() - 1] - times[0];
    (span > 0).then(|| (1000 * (times.len() as i64 - 1)) as f64 / span as f64)
}

type Profile = [(&'static str, &'static str); 3];

const FIRST_COVER: &str = "first cover visible";
const ALL_COVERS: &str = "all covers visible";
const ALL_DONE: &str = "all games done (text + art + HLTB)";

/// The "before" column (scan, owned): the single FIFO queue, from the profile the contract was written against (4.6).
/// A recorded profile, not re-run here (that code path is gone), so it is not tied to `cost`.
fn before(games: usize) -> Option<(Profile, Profile)> {
    match games {
        300 => Some((
            [
                (FIRST_COVER, "6.9 s"),
                (ALL_COVERS, "17.9 min"),
                (ALL_DONE, "18.0 min"),
            ],
            [
                (FIRST_COVER, "0.2 s"),
                (ALL_COVERS, "3.4 min (store art phase) + queue"),
                (ALL_DONE, "20.7 min"),
            ],
        )),
        3000 => Some((
            [
                (FIRST_COVER, "6.9 s"),
                (ALL_COVERS, "2.9 h"),
                (ALL_DONE, "2.9 h"),
            ],
            [
                (FIRST_COVER, "0.2 s"),
                (ALL_COVERS, "34 min (store art phase) + queue"),
                (ALL_DONE, "3.4 h"),
            ],
        )),
        _ => None,
    }
}

fn report(
    title: &str,
    n: usize,
    tl: &Timeline,
    svc: &Services,
    before: Option<Profile>,
    extra: &[String],
) {
    let wall = tl.all_done_ms.unwrap_or(CAP_MS) as f64;
    let load = |label: &str, slot: &Slot| {
        let state = *slot.state.lock();
        format!(
            "| {label} | {} req, limiter busy {} ({:.0}% of wall) |",
            state.requests,
            fmt_ms(Some(state.busy_ms as i64)),
            100.0 * state.busy_ms as f64 / wall
        )
    };
    let row = |label: &str, after: String| {
        let rows = before.iter().flatten();
        let was = rows.clone().find(|(of, _)| *of == label);
        format!("| {label} | {} | {after} |", was.map_or("-", |(_, v)| v))
    };
    let mix = MIX.map(|(source, weight)| {
        let share = 100.0 * weight as f64 / mix_total() as f64;
        format!("{source} {share:.0}%")
    });
    let downloads = svc.downloads.lock();
    let mut lines = vec![
        String::new(),
        format!("### {title} ({n} games: {})", mix.join(", ")),
        String::new(),
        "| metric | before (single queue; recorded profile, not re-run) | after (cover lane + full lane) |"
            .to_string(),
        "| --- | --- | --- |".to_string(),
        row(FIRST_COVER, fmt_ms(tl.first_cover_ms)),
        row("90 % of covers visible", fmt_ms(tl.covers_90_ms)),
        row(
            "every locally available cover visible",
            fmt_ms(tl.local_covers_ms),
        ),
        row(ALL_COVERS, fmt_ms(tl.all_covers_ms)),
        row(
            "first game fully done (text + art + HLTB)",
            fmt_ms(tl.first_done_ms),
        ),
        row(ALL_DONE, fmt_ms(tl.all_done_ms)),
        row(
            "downloaded covers per second",
            cdn_rate(tl).map_or("-".to_string(), |rate| format!("{rate:.1} / s")),
        ),
        row(
            "image downloads in flight (peak)",
            downloads.peak.to_string(),
        ),
        row(
            "library:changed events",
            format!(
                "{} (peak {}/s)",
                tl.changed_events, tl.peak_events_per_second
            ),
        ),
    ];
    lines.extend(extra.iter().map(|line| format!("| {line} |")));
    lines.extend([
        String::new(),
        "| service | load |".to_string(),
        "| --- | --- |".to_string(),
        load("Steam store appdetails (1 req / 2 s)", &svc.steam_store),
        load("SteamGridDB (3 req / s)", &svc.sgdb),
        load("TheGamesDB (2 req / s)", &svc.tgdb),
        load("IGDB (4 req / s)", &svc.igdb),
        load("GOG api (2 req / s)", &svc.gog),
        load("HowLongToBeat (1 req / s)", &svc.hltb),
        format!(
            "| image downloads (150 ms each) | {} downloads ({} misses) |",
            downloads.count, downloads.misses
        ),
        format!(
            "| local copies ({} ms each, 16 in flight) | {} |",
            cost::COPY,
            svc.copies.lock()
        ),
        String::new(),
    ]);
    println!("{}", lines.join("\n"));
}

/// The acceptance table of 4.6 "Art pipeline" (first cover < 2 s: the cold index alone is ~1.1 s).
fn assert_acceptance(tl: &Timeline, n: usize) {
    let large = n >= 3000;
    let first_cover = tl.first_cover_ms.expect("a first cover");
    assert!(first_cover < 2000, "first cover after {first_cover} ms");
    let local_covers = tl.local_covers_ms.expect("every local cover");
    let limit = if large { 10_000 } else { 2000 };
    assert!(local_covers < limit, "local covers after {local_covers} ms");
    if let Some(rate) = cdn_rate(tl) {
        assert!(rate >= 6.0, "{rate} covers per second");
    }
    let all_covers = tl.all_covers_ms.expect("every cover");
    let limit = if large { 10 * 60_000 } else { 60_000 };
    assert!(all_covers < limit, "all covers after {all_covers} ms");
    let first_done = tl.first_done_ms.expect("a first finished game");
    assert!(all_covers <= first_done, "{all_covers} > {first_done}");
    assert!(tl.all_done_ms.is_some());
}

// describe.skipIf(!BENCH)('art pipeline benchmark (PLAYOUT_BENCH=1)')

#[tokio::test(start_paused = true)]
async fn scan_of_n_games_with_no_seeds_local_caches_then_direct_urls_then_steamgriddb() {
    if !bench() {
        return;
    }
    let n = games();
    let h = bench_harness().await;
    let svc = new_services();
    let mut by_source: IndexMap<StoreSourceId, Vec<ScannedGame>> = IndexMap::new();
    for i in 0..n {
        by_source
            .entry(source_at(i))
            .or_default()
            .push(synthetic_scanned(i));
    }
    let mut ids: Vec<String> = Vec::new();
    for (source, games) in &by_source {
        ids.extend(h.scan(SourceId::from(*source), games));
    }
    let local_ids = local_ids_of(&h, &ids);
    let timeline = watch(&h, &ids, &local_ids);
    let local_art = Arc::new(StubLocalArt::default());
    let service = create_service(&h, &svc, missing_direct, &local_art);
    service.enqueue(&ids, None);
    drain(&timeline).await;
    service.dispose();
    let tl = timeline.lock();
    report(
        "Scan, no seeds",
        n,
        &tl,
        &svc,
        before(n).map(|(scan, _)| scan),
        &[
            format!(
                "games with a cover in the local Steam cache | {}",
                local_ids.len()
            ),
            format!(
                "local index builds / lookups | {} / {}",
                local_art.indexed.lock(),
                local_art.lookups.lock()
            ),
        ],
    );
    assert_acceptance(&tl, n);
    assert_eq!(tl.covered.len(), n);
}

#[tokio::test(start_paused = true)]
async fn owned_import_of_n_games_store_cdn_seeds_first_local_caches_and_direct_urls_for_the_misses()
{
    if !bench() {
        return;
    }
    let n = games();
    let h = bench_harness().await;
    let svc = new_services();
    let mut by_source: IndexMap<StoreSourceId, Vec<OwnedGame>> = IndexMap::new();
    for i in 0..n {
        let (source, game) = synthetic_owned(i);
        by_source.entry(source).or_default().push(game);
    }
    let mut ids: Vec<String> = Vec::new();
    let mut remote: Vec<RemoteMediaImport> = Vec::new();
    for (source, games) in &by_source {
        let merge = h.library.merge_owned(*source, games, None);
        ids.extend(merge.new_game_ids);
        remote.extend(merge.remote_media);
    }
    let local_ids = local_ids_of(&h, &ids);
    let timeline = watch(&h, &ids, &local_ids);
    let local_art = Arc::new(StubLocalArt::default());
    // accounts: one enqueue with the store URLs as seeds (ARCHITECTURE.md 4.8).
    let failing = |url: &str| missing_seed(url) || missing_direct(url);
    let service = create_service(&h, &svc, failing, &local_art);
    let mut queued = ids.clone();
    queued.extend(remote.iter().map(|m| m.game_id.clone()));
    service.enqueue(
        &queued,
        Some(EnqueueOptions {
            seeds: Some(remote.iter().cloned().map(ArtSeed::from).collect()),
            ..Default::default()
        }),
    );
    drain(&timeline).await;
    service.dispose();
    // Seeds of games with a local cover never reach the network stage; the rest of the 404ing _2x seeds do.
    let fallbacks = remote
        .iter()
        .filter(|m| missing_seed(&m.url) && !local_ids.contains(&m.game_id))
        .count();
    let plain = Regex::new(r"cdn\.example/steam/apps/[0-9]+/library_600x900\.jpg$").expect("valid");
    let fallback_downloads = {
        let downloads = svc.downloads.lock();
        let urls = downloads.urls.iter();
        urls.filter(|url| plain.is_match(url)).count()
    };
    let tl = timeline.lock();
    report(
        "Owned import, store CDN seeds",
        n,
        &tl,
        &svc,
        before(n).map(|(_, owned)| owned),
        &[
            format!("seeds (cover + hero + logo URLs) | {}", remote.len()),
            format!(
                "Steam _2x seeds that 404 and fall back to library_600x900.jpg | {fallbacks} (fallback downloads {fallback_downloads})"
            ),
        ],
    );
    // The fallback path really ran: one library_600x900.jpg download per 404ed _2x seed, and no other.
    assert_eq!(fallback_downloads, fallbacks);
    // The owned import is the primary case of the acceptance table: held to every bound of it.
    assert_acceptance(&tl, n);
    assert_eq!(tl.covered.len(), n);
}
