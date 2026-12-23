// The contracts of the metadata scrapers and of the art pipeline (scrapers/types.ts).
//
// PORT-NOTE: the TS interfaces `ImageCache` and `MetadataService` each have one implementation, a factory returning an
// object of closures. By PORTING.md's factory rule they are concrete structs, defined next to their factories
// (`image_cache.rs`, `metadata_service.rs`) and re-exported here under their TS names; every caller takes them as
// `Arc<ImageCache>` / `Arc<MetadataService>`. The contract each struct's methods must keep is written at the
// re-exports below.
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::types::{
    ArtKind, Game, GameMetadata, MediaKind, MetadataCandidate, ScraperId, Settings,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::http::{Gate, RateLimiter};
use crate::events::EventBus;
use crate::game_database::service::GameDatabaseLookup;
use crate::logger::Logger;
use crate::services::library_service::{LibraryService, RemoteMediaImport};
use crate::store::settings_store::SettingsStore;

/// `MediaPolicy.onNetworkError(url, status?)`.
pub type OnNetworkError = Arc<dyn Fn(&str, Option<u16>) + Send + Sync>;

/// Throttling a scraper's media URLs must go through when they are served by the API itself (ScreenScraper's
/// mediaJeu.php counts against the account's thread limit and request rate). CDN-hosted media needs none.
#[derive(Clone, Default)]
pub struct MediaPolicy {
    pub gate: Option<Arc<Gate>>,
    pub limiter: Option<Arc<RateLimiter>>,
    /// Attempts after the first for 429 / 5xx and network errors (default 3, ScreenScraper's thread limit). The
    /// cover lane's direct URLs pass 0: a miss is a miss, the full lane's `artPriority` chain is the retry.
    pub retries: Option<u32>,
    /// Per-attempt timeout (default 45 s for API-hosted media; the cover lane's CDN downloads use a short one).
    pub timeout_ms: Option<u64>,
    /// Told about a failure that says nothing about the URL itself (DNS, reset, timeout, 403, 429, 5xx) so the
    /// caller can budget the host and not record the URL as missing. A 400, 404 or 410 is an answer about the URL:
    /// not told. `status` is `None` for a failure without an HTTP answer.
    pub on_network_error: Option<OnNetworkError>,
    /// Only an image answer is saved; anything else (an HTML error page) counts as a network failure.
    pub image_only: Option<bool>,
}

impl fmt::Debug for MediaPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaPolicy")
            .field("gate", &self.gate.is_some())
            .field("limiter", &self.limiter.is_some())
            .field("retries", &self.retries)
            .field("timeout_ms", &self.timeout_ms)
            .field("on_network_error", &self.on_network_error.is_some())
            .field("image_only", &self.image_only)
            .finish()
    }
}

fn same_arc<T: ?Sized>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

/// Two policies are equal when they hold the same gate, limiter and hook (the same objects) and the same values.
impl PartialEq for MediaPolicy {
    fn eq(&self, other: &Self) -> bool {
        same_arc(&self.gate, &other.gate)
            && same_arc(&self.limiter, &other.limiter)
            && same_arc(&self.on_network_error, &other.on_network_error)
            && self.retries == other.retries
            && self.timeout_ms == other.timeout_ms
            && self.image_only == other.image_only
    }
}

/// Remote media URLs a scraper found for a game.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScrapedMedia {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hero: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshots: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScrapedResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `Partial<GameMetadata>`: every field of the record is optional.
    pub metadata: GameMetadata,
    pub media: ScrapedMedia,
}

/// One record of `Scraper.recordsOf`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScraperRecord {
    pub title: String,
}

/// A metadata source.
///
/// PORT-NOTE: the members a TS scraper may leave out are methods with a default here. `titleOf`, `yearOf` and
/// `recordsOf` answer an outer `None` when the scraper has no such method (callers tell that from "no such game").
#[async_trait]
pub trait Scraper: Send + Sync {
    fn id(&self) -> ScraperId;

    fn is_configured(&self, settings: &Settings) -> bool;

    /// The source finds games by their own ids only (a Steam app id, a GOG product id): a free-text query is not
    /// how it matches a game, so a title it did not find is never searched again under other names.
    fn id_only(&self) -> bool {
        false
    }

    /// The names the source gives one of its games, by its id (the title first, then other names); `Ok(None)` when
    /// the source has no such game. `None`: the scraper has no `titleOf`.
    async fn title_of(
        &self,
        _external_id: &str,
        _settings: &Settings,
    ) -> Option<anyhow::Result<Option<Vec<String>>>> {
        None
    }

    /// The release year of the source's game with this id (`Ok(None)` when it has none, or no such game): the
    /// name-match re-check tells a same-titled game of another year ("SSX" of 2000 for its 2012 reboot) by it.
    /// `None`: the scraper has no `yearOf`.
    async fn year_of(
        &self,
        _external_id: &str,
        _settings: &Settings,
    ) -> Option<anyhow::Result<Option<i32>>> {
        None
    }

    /// The source's own game for this one by its store id (SteamGridDB's game for a Steam app id): `Some(None)`
    /// (TS `null`) when the source has none for that id; `None` (TS `undefined`) when the game has no such id, or
    /// the scraper has no `idMatchOf`. A recorded match equal to it was made by id, not by name, and is not
    /// re-checked by title (a renamed game's id match is still right).
    async fn id_match_of(
        &self,
        _game: &Game,
        _settings: &Settings,
    ) -> anyhow::Result<Option<Option<String>>> {
        Ok(None)
    }

    /// The source's records with these ids (those it still has), each by its title as a search would give it
    /// (IGDB's "... - Limited Edition" records, a version's title added). Asked in as few requests as the source
    /// allows: the one-time re-check of ROM matches (`recheckConsoleMatches`) reads many. `None`: the scraper has
    /// no `recordsOf`.
    async fn records_of(
        &self,
        _external_ids: &[String],
        _settings: &Settings,
    ) -> Option<anyhow::Result<IndexMap<String, ScraperRecord>>> {
        None
    }

    /// Candidates for a game: by file hash (ScreenScraper) or by name + platform (others).
    async fn search(
        &self,
        game: &Game,
        settings: &Settings,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>>;

    /// Full metadata and media URLs for a chosen candidate. `kinds`, when given, names the art the caller still
    /// needs: an art-only scraper (SteamGridDB) requests nothing else; the text scrapers ignore it.
    async fn fetch(
        &self,
        game: &Game,
        candidate: &MetadataCandidate,
        settings: &Settings,
        kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult>;

    /// The art kinds this scraper can supply at all (SteamGridDB: no screenshots). The full lane's art pass skips
    /// the scraper for other kinds instead of searching for nothing; `None` = any kind.
    fn art_kinds(&self) -> Option<&'static [ArtKind]> {
        None
    }

    /// Shared gate/limiter the image cache applies when downloading this scraper's media URLs.
    fn media_policy(&self) -> Option<MediaPolicy> {
        None
    }

    /// False while the source has paused itself (TheGamesDB after an HTTP 429: its allowance is used up): the
    /// chains leave it out, and a request it refuses meanwhile is not a per-game error.
    fn available(&self) -> bool {
        true
    }
}

/// The cached media files of the games (`image_cache.rs`). Its contract:
///
/// - `dir()`: the cache folder.
/// - `async import_remote(game_id, kind: MediaKind, url, index: Option<_>, policy: Option<&MediaPolicy>)
///   -> Option<String>`: download a remote image into the cache (retrying 429/5xx, through `policy` when the host is
///   rate limited); the media:// URL or None.
/// - `async import_steam_thumbnail(game_id, key, url, policy) -> Option<String>`: download the thumbnail of a Steam
///   store screenshot (the game page's row) as `steam-thumb-<key>.<ext>`, `key` naming the screenshot (not its place
///   in the list).
/// - `async prune_steam_thumbnails(game_id, keep: &HashSet<String>)`: delete the game's saved Steam screenshot
///   thumbnails whose key is not in `keep`.
/// - `async move_game(from_id, to_id)`: move a game's media folder to another game id (a converted ROM); resolves to
///   the map from each old media URL to the moved file's. Nothing moves when the target folder exists already (URLs
///   then stay as they were).
/// - `async import_local(game_id, kind, file_path, index) -> Option<String>`: copy a local file into the cache.
/// - `async import_host_copy(game_id, kind, file_path, index) -> Option<String>`: copy a host's image of a game into
///   the cache as `<kind>-host.<ext>` (screenshots `screenshot-<n>-host`): a name the metadata lookups' `<kind>.<ext>`
///   writes never delete, so a lookup landing at the same moment cannot leave either URL pointing at a deleted file.
///   Removing the kind (`remove`) removes it too.
/// - `async import_custom(game_id, kind, file_path) -> Option<String>`: copy the user's own art into the cache as
///   `custom-<kind>.<ext>`: a name the scraped art (`<kind>.<ext>`) never writes over, so a download that was in
///   flight when the user chose a file cannot replace or delete it. `kind` is never 'screenshot'.
/// - `async remove(game_id, kind: Option<MediaKind>, options: Option<ImageCacheRemoveOptions>)`: delete the scraped
///   files of one kind (or the game's whole folder); custom copies only go with `custom`.
/// - `resolve(url_path)`: map a media:// URL path ('/steam_620/cover.jpg') to an absolute file inside the cache, or
///   None.
pub use super::image_cache::ImageCache;

/// `ImageCache.remove`'s options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageCacheRemoveOptions {
    pub custom: Option<bool>,
}

// ---------------------------------------------------------------------------
// Art pipeline (ARCHITECTURE.md 4.6 "Art pipeline")
// ---------------------------------------------------------------------------

/// Every id the art sources can key on, collected once per game by `art_ids.rs` from `Game.source` / `externalId`,
/// `Game.extra` and `metadata.sources`. A Steam appid may belong to a non-Steam game (matched by a scraper).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArtIds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_app_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gog_product_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epic_namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epic_catalog_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epic_app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ea_offer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xbox_store_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xbox_title_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battlenet_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ubisoft_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub igdb_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_grid_db_id: Option<String>,
    /// ROMs: system id + the ROM's base name, for ES-DE / Playnite media folders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rom_system_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rom_name: Option<String>,
    /// ROMs in a sub-folder of their system folder: that sub-path ("Favorites 1" for "ps2/Favorites 1/Game.iso").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rom_rel_dir: Option<String>,
}

/// Where a candidate came from; stored in `metadata.sources` as `art:<kind>` for the detail panel's attribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArtSourceId {
    SteamCache,
    GalaxyCache,
    EsdeMedia,
    PlayniteFiles,
    SteamCdn,
    GogImages,
    EpicCatalog,
    XboxCatalog,
    SteamgriddbPlatform,
    IgdbExternal,
    StoreImport,
}

impl ArtSourceId {
    /// Every value, in the original's order.
    pub const ALL: &'static [ArtSourceId] = &[
        ArtSourceId::SteamCache,
        ArtSourceId::GalaxyCache,
        ArtSourceId::EsdeMedia,
        ArtSourceId::PlayniteFiles,
        ArtSourceId::SteamCdn,
        ArtSourceId::GogImages,
        ArtSourceId::EpicCatalog,
        ArtSourceId::XboxCatalog,
        ArtSourceId::SteamgriddbPlatform,
        ArtSourceId::IgdbExternal,
        ArtSourceId::StoreImport,
    ];

    /// The original string.
    pub fn as_str(&self) -> &'static str {
        match self {
            ArtSourceId::SteamCache => "steam-cache",
            ArtSourceId::GalaxyCache => "galaxy-cache",
            ArtSourceId::EsdeMedia => "esde-media",
            ArtSourceId::PlayniteFiles => "playnite-files",
            ArtSourceId::SteamCdn => "steam-cdn",
            ArtSourceId::GogImages => "gog-images",
            ArtSourceId::EpicCatalog => "epic-catalog",
            ArtSourceId::XboxCatalog => "xbox-catalog",
            ArtSourceId::SteamgriddbPlatform => "steamgriddb-platform",
            ArtSourceId::IgdbExternal => "igdb-external",
            ArtSourceId::StoreImport => "store-import",
        }
    }
}

impl fmt::Display for ArtSourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ArtSourceId {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        ArtSourceId::ALL
            .iter()
            .copied()
            .find(|id| id.as_str() == value)
            .ok_or_else(|| anyhow::anyhow!("unknown ArtSourceId: {value}"))
    }
}

impl Serialize for ArtSourceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ArtSourceId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// One piece of art a source can supply: either an absolute file on this PC or a URL that needs no search.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtCandidate {
    pub kind: ArtKind,
    pub source: ArtSourceId,
    /// Absolute path of a file on disk (local sources). Exactly one of `path` / `url` is set.
    pub path: Option<String>,
    /// Direct URL (direct sources); a 404 is cheap and means "try the next candidate".
    pub url: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Downloads of API-hosted candidates go through the owning scraper's policy; CDN candidates need none.
    pub policy: Option<MediaPolicy>,
}

/// Result of one source for one game: a map of kinds, each with its candidates best first.
pub type ArtCandidates = IndexMap<ArtKind, Vec<ArtCandidate>>;

/// A cache on this PC that already holds art for games the user owns, installed or not (Steam librarycache, GOG
/// Galaxy webcache, ES-DE downloaded_media, Playnite library files). Reads disk only, never the network.
#[async_trait]
pub trait LocalArtSource: Send + Sync {
    fn id(&self) -> ArtSourceId;

    /// False when the client / folder is not on this PC; the registry then skips the source for the whole run.
    async fn is_available(&self, settings: &Settings) -> anyhow::Result<bool>;

    /// Build the source's directory index once per run (one readdir / one index-file parse, no per-game stat);
    /// later calls return the memo. `reset()` drops it so the next lookup re-reads the disk.
    async fn index(&self, settings: &Settings) -> anyhow::Result<()>;

    fn reset(&self);

    /// Art for the game from the index: absolute paths that exist on disk, already sniffed and filtered by the
    /// kind's quality rules (`image_sniff.rs` `accepts_kind`). Keyed by `ids`, never by title.
    async fn lookup(
        &self,
        game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates>;
}

/// One entry of `DirectArtSource.candidates`'s batch (`{ game, ids }`).
#[derive(Debug, Clone, PartialEq)]
pub struct ArtGame {
    pub game: Game,
    pub ids: ArtIds,
}

/// A source that turns ids into URLs without a search request (Steam CDN by appid, GOG image formatters, Epic
/// keyImages, Xbox display catalog, SteamGridDB platform lookups, IGDB external ids). `candidates` may make at most
/// one metadata request per batch (SteamGridDB / IGDB / Xbox) and none at all for CDN templates.
#[async_trait]
pub trait DirectArtSource: Send + Sync {
    fn id(&self) -> ArtSourceId;

    fn is_configured(&self, settings: &Settings) -> bool;

    /// Largest `games` batch one `candidates` call may take (1 for pure URL templates, 50 for SteamGridDB, 500 for
    /// IGDB).
    fn batch_size(&self) -> usize;

    /// Whether the source has an id to key this game on. The lane skips the source (and its batch collector) when
    /// this answers false, so a Steam game never idles in the Xbox collector; `None` = ask the source.
    fn has_id_for(&self, _ids: &ArtIds) -> Option<bool> {
        None
    }

    /// Candidate URLs per game id, best first per kind; a game with no usable id is simply absent from the result.
    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>>;
}

/// Art the caller already knows about (a provider's `localMedia` path, a store import's `coverUrl`): landed before
/// any lookup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArtSeed {
    pub game_id: String,
    pub kind: ArtKind,
    /// Absolute file on this PC (`ScannedGame.localMedia`). Exactly one of `path` / `url` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Remote URL (`MergeOwnedResult.remoteMedia`); Steam / GOG / Epic seeds get the 404 fallback chain of §4.6.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// `seeds: merged.remoteMedia`: in TS a `RemoteMediaImport` is an `ArtSeed` as it stands.
impl From<RemoteMediaImport> for ArtSeed {
    fn from(media: RemoteMediaImport) -> Self {
        ArtSeed {
            game_id: media.game_id,
            // Its kind is never 'screenshot' or 'video' (the TS type leaves both out). A 'video' has no art kind; as
            // a screenshot seed the cover lane ignores it.
            kind: MediaKind::from(media.kind)
                .as_art()
                .unwrap_or(ArtKind::Screenshot),
            path: None,
            url: Some(media.url),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EnqueueOptions {
    /// Re-run both lanes for games already 'done' (Refresh, custom art cleared).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
    /// Run a game whose last run found nothing ('failed') even if that was a moment ago: a request by the user.
    /// Without it (a scan, an import) such a game waits out its retry delay; `force` implies it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_failed: Option<bool>,
    /// Consumed first by the cover lane, no lookup; a 'done' game named by a seed runs only the seed step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeds: Option<Vec<ArtSeed>>,
    /// Cover lane only (autoScrape off): seeds + local caches, no direct URLs, no SteamGridDB, no full lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_only: Option<bool>,
    /// Touch no network at all (the --art-bench probe): seeds with a path and local caches only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<bool>,
    /// The user's "Refresh missing" (or a newly saved art key): a game already 'done' that lacks some art (cover,
    /// hero, logo, icon) runs the cover lane and the art fill for the missing kinds only, over the art chain, the
    /// direct and the local sources: no text, no HLTB, nothing it has is replaced, URLs recorded as missing are not
    /// asked again. Its back-offs are ignored (not erased); a landed cover clears them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_art: Option<bool>,
}

/// The metadata scraping of the library (`metadata_service.rs`). Its contract:
///
/// - `enqueue(game_ids: &[String], options: Option<EnqueueOptions>) -> usize`: queue games for scraping (skips games
///   already done unless force or a seed names them). Every accepted game enters the cover lane first and the full
///   lane behind it (ARCHITECTURE.md 4.6 "Art pipeline"). Returns how many games were accepted now (a game already
///   queued is not counted again).
/// - `async search(game_id, query) -> Result<Vec<MetadataCandidate>>`
/// - `async apply(game_id, candidate: MetadataCandidate) -> Result<Game>`
/// - `async refresh_live(game_id) -> Result<()>`: refresh live values (Steam current players); cheap and cached.
///   Achievements: achievements_service.rs.
/// - `async refresh_active_players() -> Result<()>`: the Library shows the Active Players sort: read SteamCharts'
///   latest player count of every Steam game whose count is older than six hours (active_players.rs). One run at a
///   time; resolves when it is through.
/// - `async refresh_hltb_times() -> Result<()>`: the Library shows the H.L.T.B. sort: look up the HowLongToBeat times
///   of the games without any (never looked up, or a miss older than HLTB_MISS_RETRY_MS), not hosts' games, with HLTB
///   on; paced by hltb.rs's limiter, stopping when HLTB pauses. One run at a time (a call during a run gets that run);
///   waits for the start-up pass (`backfill_hltb`) first.
/// - `stop_hltb_times()`: the H.L.T.B. sort is no longer shown: its run stops after the lookup in progress
///   (hltb_times.rs stop).
/// - `async backfill_hltb() -> Result<()>`: look up again, one game at a time, the HowLongToBeat times found before
///   PlayOut read HLTB's "Solo" times (`hltb.combined` absent), so the H.L.T.B. filter places those games by the time
///   HLTB shows. Once per run.
/// - `async recheck_console_matches() -> Result<()>`: once per run, and in effect once per library: the ROM games
///   matched before a ROM's console counted (NAME_MATCH_RULES 5) whose recorded match is an edition's record, or whose
///   SteamGridDB art is a same-titled game's of another year, are scraped again (and those flagged on an earlier start
///   whose run did not get through); the rest are marked as checked. Does nothing with auto-scrape off.
/// - `dispose()`
pub use super::metadata_service::MetadataService;

#[derive(Clone)]
pub struct MetadataDeps {
    pub settings: Arc<SettingsStore>,
    pub library: Arc<LibraryService>,
    pub image_cache: Arc<ImageCache>,
    pub events: Arc<EventBus>,
    pub resources_dir: PathBuf,
    pub log: Logger,
    /// The PlayOut database (game_database): looked up before the text scrapers when Settings › Metadata › "Use the
    /// PlayOut database" is on, and told about games it lacked once they are scraped. Absent in most tests.
    pub game_database: Option<Arc<dyn GameDatabaseLookup>>,
}
