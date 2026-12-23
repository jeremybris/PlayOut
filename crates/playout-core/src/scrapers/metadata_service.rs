// Metadata service (docs/ARCHITECTURE.md §4.6): two lanes over one `enqueue`. The cover lane lands one cover per
// game from seeds, the local caches, direct URLs and SteamGridDB with no text work in front of it; the full lane
// (text chain -> remaining art -> HLTB) runs only while the cover lane is empty, so a 3,000-game import shows its
// covers in seconds and its descriptions over the following hour instead of the other way round.
//
// PORT-NOTE: the TypeScript service is one closure over a few dozen mutable variables on Node's single thread, where
// whatever happens between two `await`s is atomic. Here those variables are the fields of `Queues`, behind a mutex
// that is never held while calling out of this file, and the synchronous steps (enqueue, the pumps, the end of a
// game's run, dispose) each take `Inner::turn`, a re-entrant lock standing in for "one JavaScript turn": an event
// listener that calls `enqueue` from inside one of them works as it did. The turn is never held across an `.await`.
//
// PORT-NOTE: intervals measured with `Date.now()` (the `library:changed` window, the full lane's wait, the live TTL,
// the HLTB progress throttle) use tokio's clock, so tests with a paused clock drive them as fake timers did. What is
// compared with a stored ISO timestamp uses the wall clock.

use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use anyhow::anyhow;
use chrono::{SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::{IndexMap, IndexSet};
use parking_lot::{Mutex, ReentrantMutex};
use playout_shared::art_sources::missing_art_kinds;
use playout_shared::game_database::{game_db_metadata_of, GameDbRow};
use playout_shared::js_date::date_parse_ms;
use playout_shared::types::{
    ArtKind, ArtProgressStage, Game, GameMedia, GameMetadata, GameMetadataCoverMissing,
    GameMetadataCurrentPlayers, GameMetadataHltb, GameMetadataRematchTried,
    GameMetadataScrapeMissed, GameMetadataStatus, GameMetadataSteamTags, HltbProgress,
    LibraryChangedPayload, LibraryChangedReason, MediaKind, MetadataCandidate, MetadataLane,
    MetadataProgress, MetadataProgressStatus, PlayOutEvent, ScraperId, Settings, SourceId,
};
use rand::seq::SliceRandom;
use regex::Regex;
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::active_players::{
    create_active_players, ActivePlayersDeps, ActivePlayersService, FetchChart,
};
use super::art_ids::art_ids_of;
use super::art_progress::{create_art_progress, ArtProgressOptions, ArtProgressTracker};
use super::candidate_match::{
    candidate_year, pick_candidate, same_title_key, search_variants_for, title_match, within_year,
    ConsoleHint, YEAR_MATCH_WINDOW,
};
use super::cover_lane::{
    create_cover_lane, CoverLane, CoverLaneDeps, CoverLaneOptions, CoverLaneOutcome,
    CoverLaneStage, FillKindsOptions, LocalArtLookup, Lookahead, SteamGridDbCover,
};
use super::direct_art::{create_direct_art_sources, CreateDirectArtSourcesOptions};
use super::gog_api::{gog_product_id_of, GOG_SCRAPER};
use super::hltb::{
    bundle_base, hltb_consoles_for, hltb_lookup, hltb_lookup_outcome, hltb_paused, year_tag_hidden,
    HltbTimes,
};
use super::hltb_times::{
    create_hltb_times, HltbTimesApplyOptions, HltbTimesDeps, HltbTimesLibrary, HltbTimesLookup,
    HltbTimesMetadataUpdate, HltbTimesOutcome, HltbTimesQuery, HltbTimesRun, HltbTimesService,
};
use super::igdb::{is_igdb_login_rejected, IGDB_SCRAPER};
use super::local_art::{create_local_art_registry, LocalArtRegistryDeps};
use super::media_batch::{create_media_batcher, MediaBatchSink, MediaBatcher, MediaBatcherOptions};
use super::platform_ids::{
    configure_platform_ids, platform_id_for, platform_key_for_game, platform_name_for,
    platform_years_for, search_name_for, PlatformScraper,
};
use super::screenscraper::SCREEN_SCRAPER_SCRAPER;
use super::steam_store::{
    describe_error, redact_secrets, steam_app_id_of, steam_current_players, STEAM_STORE_SCRAPER,
};
use super::steamcharts::steam_charts_peak;
use super::steamgriddb::STEAM_GRID_DB_SCRAPER;
use super::thegamesdb::THE_GAMES_DB_SCRAPER;
use super::types::{
    ArtGame, ArtSeed, DirectArtSource, EnqueueOptions, ImageCache, MetadataDeps, ScrapedMedia,
    ScrapedResult, Scraper,
};
use crate::events::EventBus;
use crate::game_database::service::GameDatabaseLookup;
use crate::logger::Logger;
use crate::main_process::{catch_panic_async, spawn_awaited};
use crate::services::library_service::{
    missing_art_urls, ApplyMetadataOptions, ApplyMetadataUpdate, ClearMetadataFieldOptions,
    LibraryService, MediaBatchItem, MediaBatchItemQuality, SetMediaBatchOptions,
};
use crate::store::settings_store::SettingsStore;
use crate::util::text::js_trim;

/// Full-lane games in flight (text chain, remaining art, HLTB).
pub const FULL_CONCURRENCY: usize = 3;
/// Cover-lane games in flight; downloads are gated to `COVER_DOWNLOADS` inside the lane.
pub const COVER_CONCURRENCY: usize = 16;
/// The full lane waits for the cover lane, but not forever: once the network stage has run this long (the
/// acceptance bound for every cover of a 3,000-game import) the full lane starts beside it, so a slow or dead
/// connection cannot keep descriptions and HLTB from arriving.
pub const FULL_LANE_WAIT_MAX_MS: u64 = 10 * 60_000;
const LIVE_TTL_MS: u64 = 10 * 60 * 1000;
/// A game the scrapers found nothing for ('failed') is not run again by an automatic enqueue (a scan, an account
/// import: every launch re-imports the owned list) until this long after the miss, doubled per consecutive miss up
/// to `FAILED_RETRY_MAX_MS`. A forced refresh and `retry_failed` (the user's "refresh missing") run it at once.
pub const FAILED_RETRY_BASE_MS: i64 = 60 * 60 * 1000;
pub const FAILED_RETRY_MAX_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// The delay after a run in which a scraper did not answer (PC offline, an outage, a rate limit, refused
/// credentials): that says nothing about the game, so it starts short and, doubled per such run in a row, never
/// passes `FAILED_RETRY_ERROR_MAX_MS`. A PC that was offline for a scan retries minutes later; a source that keeps
/// failing (a used-up monthly allowance) still cannot send every unmatched game through the chain on each scan.
pub const FAILED_RETRY_ERROR_MS: i64 = 5 * 60 * 1000;
pub const FAILED_RETRY_ERROR_MAX_MS: i64 = FAILED_RETRY_BASE_MS;

/// How often a base delay is doubled after `runs` runs in a row.
fn doublings_of(runs: i64) -> u32 {
    runs.saturating_sub(1).clamp(0, 30) as u32
}

/// How long after its `errors`-th run in a row with a scraper that did not answer a failed game is left alone.
pub fn errored_retry_delay_ms(errors: i64) -> i64 {
    (FAILED_RETRY_ERROR_MS << doublings_of(errors)).min(FAILED_RETRY_ERROR_MAX_MS)
}

/// How long after its `misses`-th consecutive miss an automatic enqueue leaves a failed game alone.
pub fn failed_retry_delay_ms(misses: i64) -> i64 {
    (FAILED_RETRY_BASE_MS << doublings_of(misses)).min(FAILED_RETRY_MAX_MS)
}

/// `Date.now()`.
fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Whether `at` is less than `delay` ago. A timestamp that does not parse, or one from the future (the clock was set
/// back), holds nothing back.
fn within_delay(at: &str, now: Option<i64>, delay: i64) -> bool {
    date_parse_ms(at).is_some_and(|then| {
        let age = now.unwrap_or_else(now_ms) - then;
        age >= 0 && age < delay
    })
}

/// Whether a 'failed' game missed recently enough that an automatic enqueue should not run the scrapers again.
/// `now`: milliseconds since the epoch (None: the clock).
pub fn failed_recently(game: &Game, now: Option<i64>) -> bool {
    if game.metadata_status != GameMetadataStatus::Failed {
        return false;
    }
    let Some(missed) = &game.metadata.scrape_missed else {
        return false;
    };
    // The last run's own kind decides: a scraper that did not answer (`errors`), or a real miss (`count`).
    let delay = match missed.errors {
        Some(errors) if errors != 0 => errored_retry_delay_ms(errors),
        _ => failed_retry_delay_ms(missed.count),
    };
    within_delay(&missed.at, now, delay)
}

/// Whether a game whose last run ended without a cover (`metadata.coverMissing`) did so recently enough that an
/// automatic enqueue should not look for its art again yet (`failed_retry_delay_ms`: 1 h, doubling to 7 days).
pub fn cover_missing_recently(game: &Game, now: Option<i64>) -> bool {
    game.metadata
        .cover_missing
        .as_ref()
        .is_some_and(|missed| within_delay(&missed.at, now, failed_retry_delay_ms(missed.count)))
}

/// The all-time peak of players (SteamCharts) is read again after this long.
const PEAK_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const DEFAULT_MAX_SCREENSHOTS: usize = 4;
const MAX_CANDIDATES_PER_SCRAPER: usize = 8;
const RESUME_DELAY_MS: u64 = 10_000;
/// Progress events of the cover lane are coalesced to one per interval (the media batcher's flush).
const PROGRESS_INTERVAL_MS: u64 = 250;
/// The full lane's per-game writes are announced to the UI in one `library:changed` per window.
const CHANGED_INTERVAL_MS: u64 = 250;
/// The four kinds an art-only scraper (SteamGridDB) can be asked for; `kinds` None means all of them.
const SCRAPER_ART_KINDS: [ArtKind; 4] =
    [ArtKind::Cover, ArtKind::Hero, ArtKind::Logo, ArtKind::Icon];

const ART_KINDS: [ArtKind; 5] = [
    ArtKind::Cover,
    ArtKind::Hero,
    ArtKind::Logo,
    ArtKind::Icon,
    ArtKind::Screenshot,
];
/// Order of candidate lists in the search UI: the game's own store first, then the general databases, then art.
const SEARCH_ORDER: [ScraperId; 6] = [
    ScraperId::Steam,
    ScraperId::Gog,
    ScraperId::Igdb,
    ScraperId::Screenscraper,
    ScraperId::Thegamesdb,
    ScraperId::Steamgriddb,
];

/// `hltbLookup(title, year, consoles)`: the times, or None for "no match".
pub type HltbLookupFn = Arc<
    dyn Fn(
            String,
            Option<i64>,
            Option<Vec<String>>,
        ) -> BoxFuture<'static, anyhow::Result<Option<HltbTimes>>>
        + Send
        + Sync,
>;

/// A player count of a Steam app (`steamCurrentPlayers`, `steamPeakPlayers`): None when it could not be read.
pub type SteamPlayersFn =
    Arc<dyn Fn(i64) -> BoxFuture<'static, anyhow::Result<Option<i64>>> + Send + Sync>;

/// `MetadataServiceOptions.batch`: the media batcher's flush interval and item cap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetadataServiceBatchOptions {
    pub interval_ms: Option<u64>,
    pub max_items: Option<usize>,
}

#[derive(Clone, Default)]
pub struct MetadataServiceOptions {
    /// Scrapers to use instead of the built-in set (tests).
    pub scrapers: Option<Vec<Arc<dyn Scraper>>>,
    pub hltb_lookup: Option<HltbLookupFn>,
    /// `hltb_lookup` that tells a failure apart from a "no match" answer (tests; defaults to hltb.rs's).
    pub hltb_lookup_outcome: Option<HltbTimesLookup>,
    pub steam_current_players: Option<SteamPlayersFn>,
    /// The all-time peak of players (tests; defaults to steamcharts.rs's SteamCharts read).
    pub steam_peak_players: Option<SteamPlayersFn>,
    /// One SteamCharts read for the Active Players sort (tests; defaults to steamcharts.rs steam_charts_players).
    pub steam_charts_players: Option<FetchChart>,
    /// How often the Active Players refresh announces the games it wrote (default 3 s; tests shorten).
    pub active_players_batch_ms: Option<u64>,
    /// Whether HLTB lookups are paused after failures (tests; defaults to hltb.rs hltb_paused).
    pub hltb_paused: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// How often the H.L.T.B. sort's lookups announce the games given times (default 3 s; tests shorten).
    pub hltb_times_batch_ms: Option<u64>,
    /// Screenshots downloaded per game (default 4).
    pub max_screenshots: Option<usize>,
    /// Re-queue games a previous run left 'pending' (default true; tests turn it off).
    pub resume_pending: Option<bool>,
    /// Delay before that resume pass (default 10 s; tests shorten it).
    pub resume_delay_ms: Option<u64>,
    /// The local art registry (default: every source of `local_art/`; tests and the probe inject their own).
    pub local_art: Option<Arc<dyn LocalArtLookup>>,
    /// The direct URL sources in lane order (default: every source of `direct_art/`; tests inject an empty list).
    pub direct_sources: Option<Vec<Arc<dyn DirectArtSource>>>,
    /// Media batcher flush interval and item cap (defaults 250 ms / none; tests shorten).
    pub batch: Option<MetadataServiceBatchOptions>,
    /// How long the full lane waits behind a busy network stage (default `FULL_LANE_WAIT_MAX_MS`; tests shorten).
    pub full_lane_wait_max_ms: Option<u64>,
    /// The minimum gap between two `art:progress` reports (default 250 ms; tests use 0 to see every change).
    pub art_progress_interval_ms: Option<i64>,
    /// The coalescing window of the full lane's `library:changed` (default 250 ms; tests shorten).
    pub changed_interval_ms: Option<u64>,
}

/// Per-game memo of what each scraper returned (result None = tried, nothing usable), shared by the text and art
/// passes. `kinds` records which art kinds the fetch asked for (None = every kind): the cover lane asks SteamGridDB
/// for the grid only, and the full lane re-fetches just the kinds still missing, reusing the search's candidate.
#[derive(Clone, Default)]
struct CachedResult {
    result: Option<ScrapedResult>,
    candidate: Option<MetadataCandidate>,
    kinds: Option<Vec<ArtKind>>,
    /// The search had another result of the candidate's title: the game's year may still choose between them.
    contested: bool,
    /// The scraper did not answer (it threw): not "nothing found".
    failed: bool,
}

/// One game's memo, shared by reference: a run keeps the memo it started with after `Queues.results` dropped it.
type ResultCache = Arc<Mutex<IndexMap<ScraperId, CachedResult>>>;

/// One accepted game: what the cover lane needs and whether the full lane follows.
#[derive(Clone, Default)]
struct Job {
    seeds: Vec<ArtSeed>,
    cover_only: bool,
    offline: bool,
    seed_only: bool,
    force: bool,
    /// Enters the full lane after the cover lane (false for cover_only / offline / seed_only).
    full: bool,
    /// A 'done' game looked at again for its missing art only (`EnqueueOptions.missing_art`, or an automatic retry
    /// of a game whose `coverMissing` back-off ran out): in the full lane it runs the art fill for the missing
    /// kinds, never the text chain or HLTB, and its status stays as it is.
    art_only: bool,
    /// The art-only job is the automatic cover retry (not the user's "Refresh missing"): when the cover lane's
    /// seeds gave the game its cover meanwhile, the art chain is not asked.
    cover_retry: bool,
    /// The game was 'done' when queued (a forced Refresh): a quit puts it back to 'done', not 'pending'.
    was_done: bool,
}

/// Whether a result has any of the text fields the text chain is run for.
fn has_text(result: &ScrapedResult) -> bool {
    let m = &result.metadata;
    let text = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.is_empty());
    let list = |v: &Option<Vec<String>>| v.as_ref().is_some_and(|l| !l.is_empty());
    text(&m.description)
        || text(&m.short_description)
        || text(&m.release_date)
        || list(&m.developers)
        || list(&m.publishers)
        || list(&m.genres)
        || list(&m.tags)
        || m.rating.is_some()
        || text(&m.players)
}

/// A game HLTB had no match for is looked up again after this long (HLTB adds games; titles get fixed).
const HLTB_MISS_RETRY_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// The version of the HLTB matching a record was made by (`hltb.rules`). 2: search words without the dashes and "+"
/// that hid Steam titles from HLTB's search (KINGDOM HEARTS -HD 1.5+2.5 ReMIX-). 3: a "Game + Add-on" store title
/// (KINGDOM HEARTS III + Re Mind) is matched to its game, never to the add-on's DLC entry. 4: a title with a short
/// series label first ("007: From Russia with Love") is also searched without it (HLTB's "From Russia with Love"). A
/// miss recorded by older rules is looked up again at once, not a month later, and so are the times of a "Game +
/// Add-on" game found by older rules (they may be the add-on's). 5: HLTB's entry named with its year ("SSX (2012)")
/// is that game of that year, and an entry on the console a ROM was found on goes before one that is not; only the
/// games rule 4 could get wrong by it are looked up again: a miss for a short title with a year (`year_tag_hidden`),
/// and the times of a ROM with such a title that is known to share its name with another game (its IGDB address is
/// numbered, or the library has a game of that title from other years). Other recorded times stay until the game is
/// refreshed.
pub const HLTB_MATCH_RULES: i64 = 5;

/// The version of the name-match rules (candidate_match.rs) a game's name-searched sources were matched with
/// (`metadata.nameMatchRules`). 1: a name-search result is checked against the title (0.1.67). 2: Steam games'
/// SteamGridDB matches made by name (not by their app id) are checked too, and a remaster or remake is not its
/// original (0.1.71). 3: of equally close results, the one released closest to the game's year; a recorded match of
/// the same title but another year ("SSX" of 2000 for its 2012 reboot) is scraped again when a closer one exists
/// (0.1.160). 4: SteamGridDB results of the same name are given their release year (its search may not), so 3 is
/// redone where it could not tell them apart (0.1.163). 5: a game's own record goes before an edition of it ("X"
/// before "X - Limited Edition"), and a ROM's console counts: of same-titled results, one the source lists on that
/// console, and while the year is not known one from the console's years. Recorded on each game when it is matched.
/// Games are not re-checked in the background (Refresh metadata matches again), except once after rule 5 by
/// `recheck_console_matches`: ROM games whose recorded IGDB match is an edition's record or whose SteamGridDB game
/// is a same-titled one of another year.
pub const NAME_MATCH_RULES: i64 = 5;
/// IGDB ids asked about in one request of `recheck_console_matches` (IGDB's largest page).
const RECHECK_IGDB_BATCH: usize = 500;
/// `recheck_console_matches` stops asking SteamGridDB after this many requests it did not answer (a refused key,
/// the PC offline): the games not asked about keep their old rule number and are asked on the next start.
const RECHECK_SGDB_FAILURES_MAX: u32 = 3;
/// The sources a game's name is searched at whose match `recheck_console_matches` can flag.
const REMATCH_SOURCES: [ScraperId; 2] = [ScraperId::Igdb, ScraperId::Steamgriddb];

/// `!!game.metadata.rematch`: the game is flagged by `recheck_console_matches`.
fn is_flagged(game: &Game) -> bool {
    game.metadata
        .rematch
        .as_deref()
        .is_some_and(|source| !source.is_empty())
}

/// Whether a game flagged by `recheck_console_matches` is left alone for now: its forced run did not get through
/// (`metadata.rematchTried`: when, and how many in a row), and it is forced again only after
/// `failed_retry_delay_ms` of that count (an hour, doubled per run, a week at most), not on every start and every
/// scan while a source keeps failing (refused credentials, a used-up allowance).
pub fn rematch_held(game: &Game, now: Option<i64>) -> bool {
    is_flagged(game)
        && game
            .metadata
            .rematch_tried
            .as_ref()
            .is_some_and(|tried| within_delay(&tried.at, now, failed_retry_delay_ms(tried.count)))
}

/// `metadata.sources` key of a match the user picked (Identify): never re-checked. Its value names the source.
pub const USER_MATCH_SOURCE: &str = "user-match";

/// The direct art sources that look a game up by a scraper's recorded id: their art came from the same match.
fn wrong_match_art_sources(source: ScraperId) -> &'static [&'static str] {
    match source {
        ScraperId::Igdb => &["igdb-external"],
        ScraperId::Steamgriddb => &["steamgriddb-platform"],
        _ => &[],
    }
}

/// IGDB's address of a game that shares its name with one it listed before: the slug gets a number
/// ("/games/ssx--1" for the 2012 "SSX", "/games/ssx" for the game of 2000).
static IGDB_SHARED_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)igdb\.com/games/[^/?#]+--[0-9]+/?$").expect("IGDB_SHARED_NAME_RE")
});
/// A `metadata.sources` key naming the source of one art kind ("art:cover").
static ART_SOURCE_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^art:[a-z]+$").expect("ART_SOURCE_KEY_RE"));

/// 'hltb:progress' at most this often (plus the first and last report of a pass).
const HLTB_PROGRESS_INTERVAL_MS: u64 = 500;
/// A progress line in the log every this many games (about every two minutes at HLTB's one lookup a second).
const HLTB_PROGRESS_LOG_EVERY: usize = 100;

/// The title a game is looked up by: the user's override, else its own.
fn title_of_game(game: &Game) -> String {
    title_override(game).unwrap_or(&game.title).to_string()
}

/// `game.user.titleOverride?.trim()`, unless nothing is left of it.
fn title_override(game: &Game) -> Option<&str> {
    game.user
        .title_override
        .as_deref()
        .map(js_trim)
        .filter(|title| !title.is_empty())
}

/// The year a release date ('YYYY-MM-DD', 'YYYY-MM' or 'YYYY') starts with.
fn year_of(release_date: Option<&str>) -> Option<i64> {
    let head = release_date?.get(..4)?;
    if !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    head.parse().ok()
}

/// What the console a ROM was found on (its folder) says to a source's name search: the source's own id of it and
/// its years. Nothing for a store or PC game: its matching is as it was.
fn console_hint_for(scraper: &dyn Scraper, game: &Game) -> ConsoleHint {
    if game.source != SourceId::Rom {
        return ConsoleHint::default();
    }
    let key = platform_key_for_game(game);
    let of = match scraper.id() {
        ScraperId::Igdb => Some(PlatformScraper::Igdb),
        ScraperId::Screenscraper => Some(PlatformScraper::Screenscraper),
        ScraperId::Thegamesdb => Some(PlatformScraper::Thegamesdb),
        _ => None,
    };
    ConsoleHint {
        platform_id: of.and_then(|of| platform_id_for(of, &key)),
        era: platform_years_for(&key),
    }
}

/// The names HowLongToBeat may list a ROM's console by (none for a store or PC game).
fn hltb_consoles_of(game: &Game) -> Option<Vec<String>> {
    if game.source != SourceId::Rom {
        return None;
    }
    let key = platform_key_for_game(game);
    let consoles = hltb_consoles_for(&key, platform_name_for(&key).as_deref());
    (!consoles.is_empty()).then_some(consoles)
}

/// A Steam tags record about to be stored with the Steam tags service's own answers (controls badge, VAC, Workshop)
/// the game has now laid over it, so a run that started before that service wrote them does not drop them.
pub fn with_live_steam_facts(
    mut record: GameMetadataSteamTags,
    live: Option<&GameMetadataSteamTags>,
) -> GameMetadataSteamTags {
    if let Some(live) = live {
        if live.controls.is_some() {
            record.controls = live.controls.clone();
        }
        record.vac = live.vac.or(record.vac);
        record.workshop = live.workshop.or(record.workshop);
    }
    record
}

/// The user's own file for an art kind (`game.user.customMedia?.[kind]`).
fn has_custom(game: &Game, kind: ArtKind) -> bool {
    game.user
        .custom_media
        .as_ref()
        .and_then(|custom| custom.get(&MediaKind::from(kind)))
        .is_some_and(|path| !path.is_empty())
}

/// `game.media[kind]` of a single-file kind.
fn has_media(media: &GameMedia, kind: ArtKind) -> bool {
    match kind {
        ArtKind::Cover => media.cover.as_deref(),
        ArtKind::Hero => media.hero.as_deref(),
        ArtKind::Logo => media.logo.as_deref(),
        ArtKind::Icon => media.icon.as_deref(),
        ArtKind::Screenshot => None,
    }
    .is_some_and(|url| !url.is_empty())
}

/// `result.media[kind]` of a single-file kind.
fn scraped_url(media: &ScrapedMedia, kind: ArtKind) -> Option<&str> {
    match kind {
        ArtKind::Cover => media.cover.as_deref(),
        ArtKind::Hero => media.hero.as_deref(),
        ArtKind::Logo => media.logo.as_deref(),
        ArtKind::Icon => media.icon.as_deref(),
        ArtKind::Screenshot => None,
    }
    .filter(|url| !url.is_empty())
}

/// `{ ...base, ...more }`.
fn merge_media(base: &mut ScrapedMedia, more: ScrapedMedia) {
    base.cover = more.cover.or(base.cover.take());
    base.hero = more.hero.or(base.hero.take());
    base.logo = more.logo.or(base.logo.take());
    base.icon = more.icon.or(base.icon.take());
    base.screenshots = more.screenshots.or(base.screenshots.take());
    base.video = more.video.or(base.video.take());
}

/// `game.metadata.sources?.[key]`.
fn source_of<'a>(metadata: &'a GameMetadata, key: &str) -> Option<&'a str> {
    metadata
        .sources
        .as_ref()
        .and_then(|sources| sources.get(key))
        .map(String::as_str)
}

/// The fields of a metadata record that are set.
fn metadata_entries(metadata: &GameMetadata) -> serde_json::Map<String, Value> {
    match serde_json::to_value(metadata) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

/// Unset, null, '' or an empty list.
fn json_empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(list)) => list.is_empty(),
        Some(_) => false,
    }
}

/// `{ ...times, rules, updatedAt }`.
fn hltb_record(times: &HltbTimes, updated_at: String) -> GameMetadataHltb {
    GameMetadataHltb {
        main: times.main,
        extra: times.extra,
        completionist: times.completionist,
        solo: times.solo,
        combined: times.combined,
        missed_at: None,
        rules: Some(HLTB_MATCH_RULES),
        updated_at: Some(updated_at),
    }
}

/// `{ missedAt, rules }`.
fn hltb_miss(at: String) -> GameMetadataHltb {
    GameMetadataHltb {
        missed_at: Some(at),
        rules: Some(HLTB_MATCH_RULES),
        ..Default::default()
    }
}

fn update_of(metadata: GameMetadata) -> ApplyMetadataUpdate {
    ApplyMetadataUpdate {
        metadata: Some(metadata),
        ..Default::default()
    }
}

fn update_sources(sources: IndexMap<String, String>) -> ApplyMetadataUpdate {
    update_of(GameMetadata {
        sources: Some(sources),
        ..Default::default()
    })
}

fn update_status(status: GameMetadataStatus) -> ApplyMetadataUpdate {
    ApplyMetadataUpdate {
        status: Some(status),
        ..Default::default()
    }
}

fn apply_options(overwrite: bool, quiet: bool) -> ApplyMetadataOptions {
    ApplyMetadataOptions {
        overwrite: Some(overwrite),
        quiet: Some(quiet),
        ..Default::default()
    }
}

/// The message of a panic a lane's task ended with (a JS `throw`).
fn panic_error(payload: Box<dyn Any + Send>) -> anyhow::Error {
    if let Some(text) = payload.downcast_ref::<&str>() {
        anyhow!("{text}")
    } else if let Some(text) = payload.downcast_ref::<String>() {
        anyhow!("{text}")
    } else {
        anyhow!("unknown panic")
    }
}

impl HltbTimesLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn apply_metadata(
        &self,
        id: &str,
        update: HltbTimesMetadataUpdate,
        options: HltbTimesApplyOptions,
    ) {
        // A game that left the library meanwhile has nothing to write to.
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

/// A timer that can be replaced: `id` tells the one that is set from one that was cancelled as it fired.
struct Timer {
    id: u64,
    task: JoinHandle<()>,
}

// --- library:changed coalescing ------------------------------------------------
// The full lane writes each game once (text + art sources + HLTB + status, `quiet`) and announces the games of the
// last window in one event, so the UI sees a few small `library:changed` a second instead of 4-6 per game for an
// hour. The media batcher's writes go through it too.

#[derive(Default)]
struct ChangedState {
    ids: IndexSet<String>,
    timer: Option<Timer>,
    next_timer: u64,
    last_at: Option<Instant>,
}

struct Changed {
    weak: Weak<Changed>,
    events: Arc<EventBus>,
    interval: Duration,
    disposed: Arc<AtomicBool>,
    state: Mutex<ChangedState>,
}

impl Changed {
    fn emit(&self, game_ids: Vec<String>) {
        self.events
            .emit(PlayOutEvent::LibraryChanged(LibraryChangedPayload {
                reason: LibraryChangedReason::Metadata,
                game_ids: Some(game_ids),
                moved_to: None,
            }));
    }

    fn flush(&self) {
        let ids: Vec<String> = {
            let mut state = self.state.lock();
            if let Some(timer) = state.timer.take() {
                timer.task.abort();
            }
            if state.ids.is_empty() {
                return;
            }
            state.last_at = Some(Instant::now());
            state.ids.drain(..).collect()
        };
        self.emit(ids);
    }

    /// Announce changed games: at once after a quiet period (the first cover of a run), then once per window.
    fn note(&self, game_ids: impl IntoIterator<Item = String>) {
        self.note_with(game_ids, false);
    }

    /// `note`; with `from_flush`, what is due at once is announced by a timer without delay.
    fn note_with(&self, game_ids: impl IntoIterator<Item = String>, from_flush: bool) {
        {
            let mut state = self.state.lock();
            state.ids.extend(game_ids);
            if state.ids.is_empty() || state.timer.is_some() || self.disposed.load(Ordering::SeqCst)
            {
                return;
            }
            let left = state
                .last_at
                .map(|at| self.interval.saturating_sub(at.elapsed()))
                .unwrap_or_default();
            if from_flush || !left.is_zero() {
                let id = state.next_timer;
                state.next_timer += 1;
                let weak = self.weak.clone();
                let task = tokio::spawn(async move {
                    tokio::time::sleep(left).await;
                    let Some(changed) = weak.upgrade() else {
                        return;
                    };
                    let mine = {
                        let mut state = changed.state.lock();
                        let mine = state.timer.as_ref().is_some_and(|timer| timer.id == id);
                        // Taken here, so the flush does not abort the task it runs in.
                        if mine {
                            state.timer = None;
                        }
                        mine
                    };
                    if mine {
                        changed.flush();
                    }
                });
                state.timer = Some(Timer { id, task });
                return;
            }
        }
        self.flush();
    }
}

/// What the media batcher writes through: the library, quietly, and the coalesced `library:changed`.
struct BatchSink {
    library: Arc<LibraryService>,
    changed: Arc<Changed>,
}

impl MediaBatchSink for BatchSink {
    fn set_media_batch(&self, items: &[MediaBatchItem]) {
        let touched = self
            .library
            .set_media_batch(items, SetMediaBatchOptions { quiet: Some(true) });
        // PORT-NOTE: announced from a task of its own, not from inside the batcher's flush: that holds the batcher's
        // write lock, and a listener that enqueues games would wait there for a turn whose holder waits for the lock.
        self.changed.note_with(touched, true);
    }
}

// --- queues -----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueOf {
    Network,
    Full,
}

/// The memoised one-per-run passes (`backfill_hltb`, `recheck_console_matches`): every caller gets the same one.
pub type MetadataPass = Shared<BoxFuture<'static, Result<(), Arc<anyhow::Error>>>>;

#[derive(Default)]
struct Queues {
    /// Every accepted game until both lanes are through with it.
    jobs: HashMap<String, Job>,
    /// Cover lane, local stage (path seeds, local caches) and network stage (URL seeds, direct URLs, SteamGridDB).
    cover_queue: VecDeque<String>,
    network_queue: VecDeque<String>,
    cover_active: HashSet<String>,
    full_queue: VecDeque<String>,
    full_active: HashSet<String>,
    /// Full-lane games in flight whose art step has not finished yet (the 'art' stage of 'art:progress').
    art_pending: HashSet<String>,
    forced: HashSet<String>,
    /// Forced requests that arrived while the game was in the full lane; re-queued when that job finishes.
    rerun: HashSet<String>,
    /// Scraper results the cover lane fetched (SteamGridDB), reused by the full lane for the same game.
    results: HashMap<String, ResultCache>,
    /// Games whose run in hand had a scraper that did not answer (it threw): "nothing found" is not a real miss.
    scrape_errors: HashSet<String>,
    /// Games whose run in hand left out or was refused by a source that paused itself (TheGamesDB after a 429): that
    /// source was never asked, so a run without a find is neither a miss nor an error (`note_outcome`).
    scrape_paused: HashSet<String>,
    /// Games the user identified (`apply`) while a job of theirs was queued or in flight: that job writes nothing
    /// more (a forced background run would put its own match over the user's). Until the job is through.
    user_picked: HashSet<String>,
    /// Game id -> the release year this run's text sources gave it (before it is written): name matches go by it.
    year_hints: HashMap<String, i64>,
    done: i64,
    hltb_backfill: Option<MetadataPass>,
    /// The start-up HLTB pass while it runs (the H.L.T.B. sort's lookups wait for it).
    hltb_backfill_active: Option<HltbTimesRun>,
    console_recheck: Option<MetadataPass>,
    resume_timer: Option<JoinHandle<()>>,
    progress_timer: Option<Timer>,
    next_timer: u64,
    last_covered: Option<String>,
    /// The local indexes were used since they were last dropped (TS `!localIndexFresh`).
    local_index_used: bool,
    /// When the cover lane's network stage began (None while the lane is idle or still in the local stage).
    network_since: Option<Instant>,
    /// Wakes the full lane once the network stage has run for `full_lane_wait_max_ms`.
    full_wait_timer: Option<JoinHandle<()>>,
}

impl Queues {
    fn cover_lane_size(&self) -> usize {
        self.cover_queue.len() + self.network_queue.len() + self.cover_active.len()
    }

    fn full_lane_size(&self) -> usize {
        self.full_queue.len() + self.full_active.len()
    }

    /// Whether the full lane may start games now: the cover lane is idle, or its network stage has run too long.
    fn full_lane_may_run(&self, wait_max: Duration) -> bool {
        self.cover_lane_size() == 0
            || self
                .network_since
                .is_some_and(|since| since.elapsed() >= wait_max)
    }

    fn timer_id(&mut self) -> u64 {
        self.next_timer += 1;
        self.next_timer
    }
}

/// What `fill_art` landed: the kinds, and the scraper ids (`metadata.sources`) of the results that supplied them.
#[derive(Default)]
struct FilledArt {
    filled: IndexSet<ArtKind>,
    sources: IndexMap<String, String>,
}

#[derive(Default)]
struct FillArtOptions {
    /// Replace art the game already has (a user-chosen match, Refresh).
    overwrite: bool,
    /// Ask the local caches and direct sources before `chain` (off after a user-chosen match: the ids may be wrong).
    use_sources: bool,
    /// The job's seeds: the kinds the cover lane deferred are landed first.
    seeds: Option<Vec<ArtSeed>>,
    lookahead: Option<Lookahead>,
    /// Stop when the run is overtaken (the user identified the game meanwhile): nothing more is downloaded for it.
    abandonable: bool,
    /// Only these kinds are looked for (an art-only run: the missing cover, hero, logo and icon; no screenshots).
    kinds: Option<Vec<ArtKind>>,
}

/// A name search's pick, and whether the search had another result of that title.
#[derive(Default)]
struct FoundMatch {
    candidate: Option<MetadataCandidate>,
    contested: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SteamGridDbVerdict {
    Fine,
    Wrong,
    Unasked,
    Failed,
}

struct Inner {
    weak: Weak<Inner>,
    settings: Arc<SettingsStore>,
    library: Arc<LibraryService>,
    image_cache: Arc<ImageCache>,
    events: Arc<EventBus>,
    log: Logger,
    game_database: Option<Arc<dyn GameDatabaseLookup>>,
    scrapers: IndexMap<ScraperId, Arc<dyn Scraper>>,
    lookup_hltb: HltbLookupFn,
    /// The background re-check tells "HLTB has no such game" (recorded) from "HLTB did not answer" (asked next run).
    lookup_hltb_outcome: HltbTimesLookup,
    fetch_current_players: SteamPlayersFn,
    fetch_peak_players: SteamPlayersFn,
    max_screenshots: usize,
    full_lane_wait_max: Duration,
    changed: Arc<Changed>,
    batcher: Arc<MediaBatcher>,
    cover_lane: CoverLane,
    art_progress: ArtProgressTracker,
    /// The Active Players sort's SteamCharts reads (active_players.rs); its writes are announced in batches.
    active_players: ActivePlayersService,
    /// The H.L.T.B. sort's lookups of games without times (hltb_times.rs); its writes are announced in batches.
    hltb_times: HltbTimesService,
    disposed: Arc<AtomicBool>,
    /// One JavaScript turn (see the note at the top of the file).
    turn: ReentrantMutex<()>,
    q: Mutex<Queues>,
    live_refreshed_at: Mutex<HashMap<String, Instant>>,
}

impl Inner {
    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    /// The user identified the game while its job waited (or runs): their choice stands.
    fn overtaken(&self, game_id: &str) -> bool {
        self.q.lock().user_picked.contains(game_id)
    }

    fn arc(&self) -> Option<Arc<Inner>> {
        self.weak.upgrade()
    }

    // --- scrapers ----------------------------------------------------------------

    /// The sources of `ids` that are set up and available, in that order. With `for_game`, one that paused itself is
    /// noted on that game's run.
    fn configured(
        &self,
        ids: &[ScraperId],
        settings: &Settings,
        for_game: Option<&str>,
    ) -> Vec<Arc<dyn Scraper>> {
        let mut out: IndexMap<ScraperId, Arc<dyn Scraper>> = IndexMap::new();
        for id in ids {
            let Some(scraper) = self.scrapers.get(id) else {
                continue;
            };
            if out.contains_key(id) || !scraper.is_configured(settings) {
                continue;
            }
            // A source that paused itself (TheGamesDB after a 429) is left out until it is available again; the
            // game's run then lacks an answer it would have had (`scrape_paused`).
            if self.paused_by(scraper.as_ref()) {
                if let Some(game_id) = for_game.filter(|id| !id.is_empty()) {
                    self.q.lock().scrape_paused.insert(game_id.to_string());
                }
                continue;
            }
            out.insert(*id, scraper.clone());
        }
        out.into_values().collect()
    }

    /// The scraper has paused itself (`Scraper::available`): a request it refused meanwhile is no per-game error.
    fn paused_by(&self, scraper: &dyn Scraper) -> bool {
        !scraper.available()
    }

    fn results_for(&self, game_id: &str) -> ResultCache {
        self.q
            .lock()
            .results
            .entry(game_id.to_string())
            .or_default()
            .clone()
    }

    /// Notes a scraper that threw on the game's run; true when it did not answer, false when it had paused itself (a
    /// used-up allowance): that says nothing about this game, so the run is neither an error nor a miss of that
    /// source; the source logged the pause once.
    fn note_scraper_error(&self, scraper: &dyn Scraper, game: &Game, err: &anyhow::Error) -> bool {
        if self.paused_by(scraper) || is_igdb_login_rejected(err) {
            self.q.lock().scrape_paused.insert(game.id.clone());
            self.log.debug(format!(
                "{}: paused; \"{}\" not asked",
                scraper.id(),
                game.title
            ));
            false
        } else {
            self.q.lock().scrape_errors.insert(game.id.clone());
            self.log.warn(format!(
                "{}: failed for \"{}\": {}",
                scraper.id(),
                game.title,
                describe_error(err)
            ));
            true
        }
    }

    /// Search + fetch with one scraper, memoised per game; failures are logged and count as "nothing". A memo that
    /// was fetched for fewer art kinds than asked now (the cover lane's `['cover']`) is completed with one more
    /// fetch for the missing kinds, from the same candidate (no second search); the media maps are merged.
    async fn scrape_with(
        &self,
        scraper: &dyn Scraper,
        game: &Game,
        settings: &Settings,
        cache: &ResultCache,
        kinds: Option<&[ArtKind]>,
    ) -> Option<ScrapedResult> {
        let cached = cache.lock().get(&scraper.id()).cloned();
        if let Some(mut cached) = cached {
            let (Some(result), Some(candidate), Some(have)) =
                (&mut cached.result, &cached.candidate, &mut cached.kinds)
            else {
                return cached.result;
            };
            let missing: Vec<ArtKind> = kinds
                .unwrap_or(&SCRAPER_ART_KINDS)
                .iter()
                .copied()
                .filter(|k| !have.contains(k))
                .collect();
            if missing.is_empty() {
                return cached.result;
            }
            match scraper
                .fetch(game, candidate, settings, Some(&missing))
                .await
            {
                Ok(more) => merge_media(&mut result.media, more.media),
                Err(err) => {
                    self.note_scraper_error(scraper, game, &err);
                }
            }
            have.extend(missing);
            let result = cached.result.clone();
            cache.lock().insert(scraper.id(), cached);
            return result;
        }
        let mut entry = CachedResult {
            kinds: kinds.map(<[ArtKind]>::to_vec),
            ..Default::default()
        };
        let outcome: anyhow::Result<()> = async {
            let found = self.find_match(scraper, game, settings).await?;
            match found.candidate {
                Some(candidate) => {
                    entry.contested = found.contested;
                    entry.candidate = Some(candidate.clone());
                    entry.result = Some(scraper.fetch(game, &candidate, settings, kinds).await?);
                }
                None => {
                    self.log
                        .debug(format!("{}: no match for \"{}\"", scraper.id(), game.title))
                }
            }
            Ok(())
        }
        .await;
        if let Err(err) = outcome {
            entry.failed = self.note_scraper_error(scraper, game, &err);
        }
        let result = entry.result.clone();
        cache.lock().insert(scraper.id(), entry);
        result
    }

    /// The source's game for this one: a result it found by the game's own id as it is; else, of a name search, the
    /// result whose title is close to the game's (a search's first hit is often another game: "Nickelodeon GUTS" for
    /// the ROM "Nickelodeon Rugrats - Search for Reptar"). When none is, the title is searched again as the ROM sets'
    /// " - " read as ": " and without a licensor in front. None when nothing is convincing. Of equally close results,
    /// the one released closest to the game's year (this run's text sources' year, else the one it has) is taken; a
    /// ROM's console counts too (`console_hint_for`). Also: whether the search had another result of that title.
    async fn find_match(
        &self,
        scraper: &dyn Scraper,
        game: &Game,
        settings: &Settings,
    ) -> anyhow::Result<FoundMatch> {
        let wanted = search_name_for(game, None);
        let hint = self.q.lock().year_hints.get(&game.id).copied();
        let year = hint.or_else(|| year_of(game.metadata.release_date.as_deref()));
        let on = console_hint_for(scraper, game);
        let pick = |results: Vec<MetadataCandidate>| -> FoundMatch {
            let candidate = pick_candidate(&results, &wanted, year, Some(on));
            let contested = candidate.as_ref().is_some_and(|candidate| {
                let key = same_title_key(&candidate.title);
                results.iter().any(|c| {
                    c.external_id != candidate.external_id && same_title_key(&c.title) == key
                })
            });
            FoundMatch {
                candidate,
                contested,
            }
        };
        let first = pick(scraper.search(game, settings, None).await?);
        if first.candidate.is_some() || scraper.id_only() {
            return Ok(first);
        }
        for query in search_variants_for(&wanted).into_iter().skip(1) {
            let found = pick(scraper.search(game, settings, Some(&query)).await?);
            if let Some(candidate) = &found.candidate {
                self.log.debug(format!(
                    "{}: \"{}\" found as \"{}\" by \"{query}\"",
                    scraper.id(),
                    game.title,
                    candidate.title
                ));
                return Ok(found);
            }
        }
        Ok(FoundMatch::default())
    }

    /// After the text sources gave the game a year: an art match the cover lane (or an earlier step of this run) made
    /// by name alone for another game of the same title released years apart ("SSX" of 2000 for its 2012 reboot, found
    /// before the year was known) is made again with the year; when that is another game, the first match's art and
    /// id go, so the art chain fills them from the right one. So is a match with no date that the search had a
    /// same-titled rival for (the source's first "SSX" has no date, its second is of 2012); one without a rival is
    /// not searched again. Never touches a match made by the game's own id.
    async fn rematch_by_year(
        &self,
        game_id: &str,
        settings: &Settings,
        cache: &ResultCache,
    ) -> anyhow::Result<()> {
        let year = self.q.lock().year_hints.get(game_id).copied();
        let (Some(year), Some(current)) =
            (year.filter(|y| *y != 0), self.library.get_game(game_id))
        else {
            return Ok(());
        };
        // The text sources gave the year: they are not second-guessed by it, only the art-only sources (SteamGridDB).
        let text_sources: HashSet<ScraperId> = self
            .text_chain(&current, settings)
            .iter()
            .map(|s| s.id())
            .collect();
        let entries: Vec<(ScraperId, CachedResult)> = cache
            .lock()
            .iter()
            .map(|(id, entry)| (*id, entry.clone()))
            .collect();
        let dated = |found: Option<i64>| {
            found.map_or_else(|| "no date".to_string(), |found| found.to_string())
        };
        for (id, entry) in entries {
            if text_sources.contains(&id) {
                continue;
            }
            let Some(candidate) = entry.candidate else {
                continue;
            };
            let found = candidate_year(&candidate);
            if candidate.by_id == Some(true) || within_year(&candidate, year) {
                continue;
            }
            if found.is_none() && !entry.contested {
                continue;
            }
            let (Some(scraper), Some(game)) =
                (self.scrapers.get(&id), self.library.get_game(game_id))
            else {
                continue;
            };
            let better = match self.find_match(scraper.as_ref(), &game, settings).await {
                Ok(found) => found.candidate,
                Err(err) => {
                    self.log.debug(format!(
                        "{id}: year re-match failed for \"{}\": {}",
                        game.title,
                        describe_error(&err)
                    ));
                    continue;
                }
            };
            let Some(better) = better.filter(|b| b.external_id != candidate.external_id) else {
                continue;
            };
            // Only for one released near the game's year (a port far from every candidate keeps its match), or, from
            // a match the console's years made that is of another year, back to the source's own undated choice.
            let better_year = candidate_year(&better);
            if !within_year(&better, year) && !(better_year.is_none() && found.is_some()) {
                continue;
            }
            self.log.info(format!(
                "{id}: \"{}\" ({year}) was matched to {} ({}); now {} ({})",
                game.title,
                candidate.external_id,
                dated(found),
                better.external_id,
                dated(better_year)
            ));
            let recorded = self.library.get_game(game_id).is_some_and(|g| {
                source_of(&g.metadata, id.as_str()) == Some(candidate.external_id.as_str())
            });
            if recorded || source_of(&game.metadata, "art:cover") == Some(id.as_str()) {
                self.drop_wrong_match(game_id, id).await?;
            }
            // The right game's art in place of the first one's, without searching again: the art chain takes it from
            // here.
            match scraper
                .fetch(&game, &better, settings, entry.kinds.as_deref())
                .await
            {
                Ok(result) => {
                    cache.lock().insert(
                        id,
                        CachedResult {
                            result: Some(result),
                            candidate: Some(better),
                            kinds: entry.kinds,
                            contested: true,
                            failed: false,
                        },
                    );
                }
                Err(err) => {
                    self.note_scraper_error(scraper.as_ref(), &game, &err);
                    cache.lock().shift_remove(&id);
                }
            }
        }
        Ok(())
    }

    /// The next games of a queue a batch source may fetch along with the game in hand (`Lookahead`).
    fn lookahead_over(&self, of: QueueOf) -> Lookahead {
        let weak = self.weak.clone();
        Arc::new(move |limit, usable| {
            let mut out: Vec<ArtGame> = Vec::new();
            let Some(inner) = weak.upgrade() else {
                return out;
            };
            // Copied out of the lock in slices: only as much of a long queue as it takes to fill the batch.
            let slice = limit.max(16);
            let mut at = 0;
            while out.len() < limit {
                let (seen, ids) = {
                    let q = inner.q.lock();
                    let queue = match of {
                        QueueOf::Network => &q.network_queue,
                        QueueOf::Full => &q.full_queue,
                    };
                    let part: Vec<&String> = queue.iter().skip(at).take(slice).collect();
                    let ids: Vec<String> = part
                        .iter()
                        .filter(|id| {
                            q.jobs.get(id.as_str()).is_some_and(|job| {
                                !job.cover_only && !job.seed_only && !job.offline
                            })
                        })
                        .map(|id| (*id).clone())
                        .collect();
                    (part.len(), ids)
                };
                if seen == 0 {
                    break;
                }
                at += seen;
                for id in ids {
                    if out.len() >= limit {
                        break;
                    }
                    let Some(game) = inner.library.get_game(&id) else {
                        continue;
                    };
                    let ids = art_ids_of(&game);
                    if usable(&game, &ids) {
                        out.push(ArtGame { game, ids });
                    }
                }
            }
            out
        })
    }

    // --- progress ----------------------------------------------------------------

    fn art_remaining(&self, stage: ArtProgressStage) -> i64 {
        let q = self.q.lock();
        match stage {
            ArtProgressStage::Cover => q.cover_lane_size() as i64,
            ArtProgressStage::Art => (q.full_queue.len() + q.art_pending.len()) as i64,
        }
    }

    /// The full lane is through with a game's art (or with the game before it got that far).
    fn art_finished(&self, game_id: &str) {
        let was_pending = self.q.lock().art_pending.remove(game_id);
        if was_pending {
            self.art_progress.finished(ArtProgressStage::Art);
        }
    }

    fn emit_progress(
        &self,
        game_id: &str,
        status: MetadataProgressStatus,
        lane: MetadataLane,
        message: Option<String>,
    ) {
        let progress = {
            let q = self.q.lock();
            MetadataProgress {
                game_id: game_id.to_string(),
                status,
                remaining: q.jobs.len() as i64,
                message,
                lane: Some(lane),
                queued: Some(q.jobs.len() as i64),
                cover_lane: Some(q.cover_lane_size() as i64),
                full_lane: Some(q.full_lane_size() as i64),
                done: Some(q.done),
            }
        };
        self.events.emit(PlayOutEvent::MetadataProgress(progress));
    }

    fn title_now(&self, game_id: &str) -> Option<String> {
        self.library.get_game(game_id).map(|game| game.title)
    }

    /// Cover-lane progress is coalesced: one event per interval, riding on the batcher's flush.
    fn schedule_progress(&self, game_id: &str) {
        let mut q = self.q.lock();
        q.last_covered = Some(game_id.to_string());
        if q.progress_timer.is_some() || self.disposed() {
            return;
        }
        let id = q.timer_id();
        let weak = self.weak.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(PROGRESS_INTERVAL_MS)).await;
            if let Some(inner) = weak.upgrade() {
                inner.progress_due(id);
            }
        });
        q.progress_timer = Some(Timer { id, task });
    }

    fn progress_due(&self, timer: u64) {
        let _turn = self.turn.lock();
        {
            let mut q = self.q.lock();
            // Cancelled as it fired.
            if q.progress_timer.as_ref().map(|t| t.id) != Some(timer) {
                return;
            }
            q.progress_timer = None;
        }
        if self.disposed() {
            return;
        }
        self.batcher.flush();
        let last = self.q.lock().last_covered.clone();
        if let Some(last) = last {
            self.emit_progress(
                &last,
                MetadataProgressStatus::Pending,
                MetadataLane::Cover,
                None,
            );
        }
    }

    /// The game is through both lanes (or the only lane it entered).
    fn finish_job(&self, game_id: &str, status: MetadataProgressStatus, lane: MetadataLane) {
        let drained = {
            let mut q = self.q.lock();
            q.jobs.remove(game_id);
            q.results.remove(game_id);
            q.scrape_errors.remove(game_id);
            q.scrape_paused.remove(game_id);
            q.user_picked.remove(game_id);
            q.done += 1;
            let drained = q.jobs.is_empty();
            if drained {
                if let Some(timer) = q.progress_timer.take() {
                    timer.task.abort();
                }
            }
            drained
        };
        if drained {
            // Both lanes drained: write what is pending, tell the UI once, forget the indexes so the next scan sees
            // new files.
            self.batcher.flush();
            self.changed.flush();
            self.cover_lane.reset();
            {
                let mut q = self.q.lock();
                q.local_index_used = false;
                q.network_since = None;
            }
            self.emit_progress(game_id, status, lane, self.title_now(game_id));
        } else if lane == MetadataLane::Full {
            self.emit_progress(game_id, status, lane, self.title_now(game_id));
        } else {
            self.schedule_progress(game_id);
        }
    }

    // --- full lane ---------------------------------------------------------------

    /// Text sources in priority order: the game's own store, ScreenScraper for ROMs, then the general databases.
    fn text_chain(&self, game: &Game, settings: &Settings) -> Vec<Arc<dyn Scraper>> {
        let mut ids: Vec<ScraperId> = Vec::new();
        if steam_app_id_of(game).is_some() {
            ids.push(ScraperId::Steam);
        }
        if gog_product_id_of(game).is_some() {
            ids.push(ScraperId::Gog);
        }
        if game.source == SourceId::Rom {
            ids.push(ScraperId::Screenscraper);
        }
        ids.extend([ScraperId::Igdb, ScraperId::Thegamesdb]);
        self.configured(&ids, settings, Some(&game.id))
    }

    /// The art sources in the user's order; with `for_game`, a paused one is noted on that game's run.
    fn art_chain(&self, settings: &Settings, for_game: Option<&str>) -> Vec<Arc<dyn Scraper>> {
        self.configured(&settings.scrapers.art_priority, settings, for_game)
    }

    /// Download one art kind from a scraper's result; the scraper's media policy throttles API-hosted media.
    async fn import_kind(
        &self,
        game_id: &str,
        kind: ArtKind,
        scraper: &dyn Scraper,
        result: &ScrapedResult,
        quality: Option<MediaBatchItemQuality>,
    ) -> anyhow::Result<bool> {
        let policy = scraper.media_policy();
        if kind == ArtKind::Screenshot {
            let urls = result
                .media
                .screenshots
                .iter()
                .flatten()
                .filter(|url| !url.is_empty())
                .take(self.max_screenshots);
            let mut local: Vec<String> = Vec::new();
            for (i, url) in urls.enumerate() {
                let landed = self
                    .image_cache
                    .import_remote(
                        game_id,
                        MediaKind::Screenshot,
                        url,
                        Some(i as i64),
                        policy.as_ref(),
                    )
                    .await;
                local.extend(landed.filter(|url| !url.is_empty()));
            }
            if local.is_empty() || self.library.get_game(game_id).is_none() {
                return Ok(false);
            }
            self.library.apply_metadata(
                game_id,
                ApplyMetadataUpdate {
                    media: Some(GameMedia {
                        screenshots: Some(local),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                apply_options(true, false),
            )?;
            return Ok(true);
        }
        let Some(url) = scraped_url(&result.media, kind) else {
            return Ok(false);
        };
        let local = self
            .image_cache
            .import_remote(game_id, kind.into(), url, None, policy.as_ref())
            .await
            .filter(|url| !url.is_empty());
        let Some(local) = local else {
            self.log.debug(format!(
                "{} download failed: {}",
                kind.as_str(),
                redact_secrets(url)
            ));
            return Ok(false);
        };
        // The user may have chosen a file while the download was in flight (`set_media_batch` skips it too).
        match self.library.get_game(game_id) {
            Some(current) if !has_custom(&current, kind) => {}
            _ => return Ok(false),
        }
        self.batcher.add(MediaBatchItem {
            game_id: game_id.to_string(),
            kind: kind.into(),
            url: Some(local),
            source: Some(scraper.id().as_str().to_string()),
            quality,
            missing: None,
        });
        Ok(true)
    }

    fn has_art(&self, game: &Game, kind: ArtKind) -> bool {
        if kind == ArtKind::Screenshot {
            return game
                .media
                .screenshots
                .as_ref()
                .is_some_and(|list| !list.is_empty());
        }
        has_media(&game.media, kind) || self.batcher.has(&game.id, kind.into())
    }

    /// A cover the cover lane landed at 300x450: the full lane replaces it with a full-size one when one exists.
    fn wants_upgrade(game: &Game, kind: ArtKind) -> bool {
        kind == ArtKind::Cover
            && source_of(&game.metadata, "art:cover:quality") == Some("small")
            && !has_custom(game, ArtKind::Cover)
    }

    /// Whether `fill_art` still looks for this kind.
    fn art_missing(&self, game_id: &str, kind: ArtKind, options: &FillArtOptions) -> bool {
        if options
            .kinds
            .as_ref()
            .is_some_and(|kinds| !kinds.contains(&kind))
        {
            return false;
        }
        let Some(current) = self.library.get_game(game_id) else {
            return false;
        };
        if kind != ArtKind::Screenshot && has_custom(&current, kind) {
            return false;
        }
        options.overwrite || !self.has_art(&current, kind) || Self::wants_upgrade(&current, kind)
    }

    /// For every art kind the game is missing: the seeds and the local caches and direct sources first (through the
    /// cover lane's `fill_kinds`), then `chain` in order, downloading the first URL that works. Kinds the game already
    /// has (or the cover lane landed, flushed or not) are skipped unless `overwrite`; user-chosen custom media is
    /// always left alone. Returns the kinds that were filled and the scraper ids (`metadata.sources`) of the results
    /// that supplied them, for the caller to write in its one transaction per game.
    async fn fill_art(
        &self,
        game_id: &str,
        settings: &Settings,
        chain: &[Arc<dyn Scraper>],
        cache: &ResultCache,
        options: FillArtOptions,
    ) -> anyhow::Result<FilledArt> {
        let mut out = FilledArt::default();
        let Some(game) = self.library.get_game(game_id) else {
            return Ok(out);
        };
        let overwrite = options.overwrite;
        let abandoned = || options.abandonable && self.overtaken(game_id);
        if options.use_sources {
            let ids = art_ids_of(&game);
            let (upgrades, plain): (Vec<ArtKind>, Vec<ArtKind>) = SCRAPER_ART_KINDS
                .into_iter()
                .filter(|kind| self.art_missing(game_id, *kind, &options))
                .partition(|kind| Self::wants_upgrade(&game, *kind));
            let kinds_options = FillKindsOptions {
                seeds: options.seeds.clone(),
                force: Some(overwrite),
                lookahead: options.lookahead.clone(),
                ..Default::default()
            };
            let landed = self
                .cover_lane
                .fill_kinds(&game, &ids, &plain, Some(kinds_options.clone()))
                .await;
            out.filled
                .extend(ART_KINDS.into_iter().filter(|kind| landed.contains(kind)));
            if !upgrades.is_empty() {
                let landed = self
                    .cover_lane
                    .fill_kinds(
                        &game,
                        &ids,
                        &[ArtKind::Cover],
                        Some(FillKindsOptions {
                            upgrade_cover: Some(true),
                            ..kinds_options
                        }),
                    )
                    .await;
                out.filled.extend(landed);
            }
        }
        for kind in ART_KINDS {
            if abandoned() {
                return Ok(out);
            }
            if out.filled.contains(&kind) || !self.art_missing(game_id, kind, &options) {
                continue;
            }
            let Some(current) = self.library.get_game(game_id) else {
                return Ok(out);
            };
            let upgrade = !overwrite && Self::wants_upgrade(&current, kind);
            for scraper in chain {
                if abandoned() {
                    return Ok(out);
                }
                // Only SteamGridDB's 600x900 grids are worth replacing a small cover with.
                if upgrade && scraper.id() != ScraperId::Steamgriddb {
                    continue;
                }
                // An art-only scraper is not searched for a kind it cannot supply (SteamGridDB for screenshots).
                if scraper
                    .art_kinds()
                    .is_some_and(|kinds| !kinds.contains(&kind))
                {
                    continue;
                }
                // A scraper asked for the first time here fetches only the kinds still missing at this point.
                let still_missing: Vec<ArtKind> = SCRAPER_ART_KINDS
                    .into_iter()
                    .filter(|k| !out.filled.contains(k) && self.art_missing(game_id, *k, &options))
                    .collect();
                let Some(result) = self
                    .scrape_with(
                        scraper.as_ref(),
                        &current,
                        settings,
                        cache,
                        Some(&still_missing),
                    )
                    .await
                else {
                    continue;
                };
                let quality = upgrade.then_some(MediaBatchItemQuality::Full);
                if !self
                    .import_kind(game_id, kind, scraper.as_ref(), &result, quality)
                    .await?
                {
                    continue;
                }
                if self.library.get_game(game_id).is_none() {
                    return Ok(out);
                }
                out.sources
                    .extend(result.metadata.sources.unwrap_or_default());
                out.filled.insert(kind);
                break;
            }
        }
        Ok(out)
    }

    /// A source's match found to be another game: the art it brought (the scraper's, or a direct source's keyed by
    /// the same id) and its ids go, the user's own art stays.
    async fn drop_wrong_match(&self, game_id: &str, source: ScraperId) -> anyhow::Result<()> {
        self.batcher.flush();
        // The art the wrong id brought, from the scraper or from the direct source keyed by that id.
        let from = |value: &str| {
            value == source.as_str() || wrong_match_art_sources(source).contains(&value)
        };
        for kind in SCRAPER_ART_KINDS {
            let Some(game) = self.library.get_game(game_id) else {
                continue;
            };
            if has_custom(&game, kind) {
                continue;
            }
            let art_source = source_of(&game.metadata, &format!("art:{}", kind.as_str()));
            if !art_source.is_some_and(from) || !self.has_art(&game, kind) {
                continue;
            }
            self.library.set_media(game_id, kind.into(), None);
            if let Err(err) = self
                .image_cache
                .remove(game_id, Some(kind.into()), None)
                .await
            {
                self.log.debug(format!(
                    "could not remove {} of {game_id}: {}",
                    kind.as_str(),
                    describe_error(&err)
                ));
            }
        }
        // The wrong id itself goes too: the next scrape's direct sources must not find that game again by it.
        let Some(game) = self.library.get_game(game_id) else {
            return Ok(());
        };
        let sources: IndexMap<String, String> = game
            .metadata
            .sources
            .unwrap_or_default()
            .into_iter()
            .filter(|(key, value)| {
                key != source.as_str() && !(key.starts_with("art:") && from(value))
            })
            .collect();
        self.library.apply_metadata(
            game_id,
            update_sources(sources),
            ApplyMetadataOptions {
                replace_sources: Some(true),
                ..apply_options(true, true)
            },
        )?;
        Ok(())
    }

    /// In the forced run of a game `recheck_console_matches` flagged: SteamGridDB is asked before the art step, and
    /// when its game is another one than the recorded one, the recorded one's art and id go first
    /// (`drop_wrong_match`). The art step then fills what the right game has; a kind it does not have stays empty for
    /// the other art sources, not on the other game's picture. The answer is memoised: the art step does not search
    /// again.
    async fn replace_steam_grid_db_match(
        &self,
        game_id: &str,
        settings: &Settings,
        cache: &ResultCache,
    ) -> anyhow::Result<()> {
        let Some(game) = self.library.get_game(game_id) else {
            return Ok(());
        };
        let Some(recorded) =
            source_of(&game.metadata, "steamgriddb").filter(|recorded| !recorded.is_empty())
        else {
            return Ok(());
        };
        let Some(sgdb) = self
            .art_chain(settings, None)
            .into_iter()
            .find(|s| s.id() == ScraperId::Steamgriddb)
        else {
            return Ok(());
        };
        self.scrape_with(sgdb.as_ref(), &game, settings, cache, None)
            .await;
        let found = cache
            .lock()
            .get(&sgdb.id())
            .and_then(|entry| entry.candidate.as_ref())
            .map(|candidate| candidate.external_id.clone())
            .filter(|found| !found.is_empty() && found != recorded);
        let Some(found) = found else {
            return Ok(());
        };
        self.log.info(format!(
            "steamgriddb: \"{}\" was matched to {recorded}; now {found}",
            game.title
        ));
        self.drop_wrong_match(game_id, sgdb.id()).await
    }

    /// Drop every non-custom piece of art the game still has except `keep`: after the user re-identifies a game,
    /// whatever the chosen source did not supply belongs to the previous (wrong) match.
    async fn clear_stale_art(&self, game_id: &str, keep: &IndexSet<ArtKind>) -> anyhow::Result<()> {
        self.batcher.flush();
        for kind in ART_KINDS {
            let Some(game) = self.library.get_game(game_id) else {
                continue;
            };
            if keep.contains(&kind)
                || (kind != ArtKind::Screenshot && has_custom(&game, kind))
                || !self.has_art(&game, kind)
            {
                continue;
            }
            if kind == ArtKind::Screenshot {
                self.library.apply_metadata(
                    game_id,
                    ApplyMetadataUpdate {
                        media: Some(GameMedia {
                            screenshots: Some(Vec::new()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    apply_options(true, false),
                )?;
            } else {
                self.library.set_media(game_id, kind.into(), None);
            }
            if let Err(err) = self
                .image_cache
                .remove(game_id, Some(kind.into()), None)
                .await
            {
                self.log.debug(format!(
                    "could not remove stale {} for {game_id}: {}",
                    kind.as_str(),
                    describe_error(&err)
                ));
            }
        }
        Ok(())
    }

    /// The HLTB times for the game (None when disabled, already there and not forced, or not found). `title` and
    /// `release_date` are what the text chain found for this run (not yet written): they steer the lookup.
    async fn fetch_hltb(
        &self,
        game_id: &str,
        settings: &Settings,
        force: bool,
        title: Option<&str>,
        release_date: Option<&str>,
    ) -> anyhow::Result<Option<GameMetadataHltb>> {
        if !settings.scrapers.hltb.enabled {
            return Ok(None);
        }
        let Some(game) = self.library.get_game(game_id) else {
            return Ok(None);
        };
        if game.metadata.hltb.is_some() && !force {
            return Ok(None);
        }
        let title = title_override(&game)
            .or(title.filter(|title| !title.is_empty()))
            .unwrap_or(&game.title)
            .to_string();
        let year = year_of(release_date.or(game.metadata.release_date.as_deref()));
        let times = (self.lookup_hltb)(title, year, hltb_consoles_of(&game)).await?;
        if self.library.get_game(game_id).is_none() {
            return Ok(None);
        }
        Ok(times.map(|times| hltb_record(&times, now_iso())))
    }

    /// The text of the chain merged in its priority order: with `force` every field a scraper of this run has
    /// replaces what the game had (the first scraper that has it wins), so nothing of an earlier, wrong match outlives
    /// a refresh where a source still supplies that field (the description and link of IGDB's "Limited Edition"
    /// record under a ScreenScraper answer that has neither); otherwise every scraper only fills fields the game
    /// lacks. `sources` are merged from all of them.
    fn merge_text(
        game: &Game,
        results: &[ScrapedResult],
        force: bool,
    ) -> anyhow::Result<(Option<String>, GameMetadata)> {
        let has = metadata_entries(&game.metadata);
        let mut metadata = serde_json::Map::new();
        let mut sources: IndexMap<String, String> = IndexMap::new();
        let mut title: Option<String> = None;
        // Whether a result of this run gave the title: under `force` the first that has one wins (the database row,
        // the first result when the database has the game, has none, so the first scraper's title still replaces the
        // old one).
        let mut title_taken = false;
        for (i, result) in results.iter().enumerate() {
            let first = force && i == 0;
            if let Some(found) = result.title.as_ref().filter(|title| !title.is_empty()) {
                if (force && !title_taken) || (title.is_none() && game.title.is_empty()) {
                    title = Some(found.clone());
                    title_taken = true;
                }
            }
            for (key, value) in metadata_entries(&result.metadata) {
                if key == "sources" || json_empty(Some(&value)) {
                    continue;
                }
                if first || (json_empty(metadata.get(&key)) && (force || json_empty(has.get(&key))))
                {
                    metadata.insert(key, value);
                }
            }
            sources.extend(result.metadata.sources.clone().unwrap_or_default());
        }
        let mut metadata: GameMetadata = serde_json::from_value(Value::Object(metadata))?;
        if !sources.is_empty() {
            metadata.sources = Some(sources);
        }
        Ok((title, metadata))
    }

    /// The full pipeline for one queued game: text in priority order, art per kind, HLTB, then one library write
    /// (text, art sources, HLTB and the final status in a single transaction, announced through the coalesced
    /// `library:changed`).
    async fn process_game(&self, game_id: &str, force: bool) -> anyhow::Result<()> {
        let Some(game) = self.library.get_game(game_id) else {
            return Ok(());
        };
        if self.overtaken(game_id) {
            return Ok(());
        }
        let settings = self.settings.get();
        let cache = self.results_for(game_id);
        let mut texts: Vec<ScrapedResult> = Vec::new();
        // The PlayOut database first: its row is the first text result, so its facts win on a forced Refresh and fill
        // empty fields otherwise; the scrapers still supply the description, the art and the links.
        let database = self.database_for(&game, &settings);
        let mut db_found = false;
        if let Some(database) = &database {
            let found = database.lookup(&game).await;
            if self.overtaken(game_id) {
                return Ok(());
            }
            if let Some(found) = found {
                db_found = true;
                texts.push(Self::database_result(&game, &found.row));
            }
        }
        for scraper in self.text_chain(&game, &settings) {
            let result = self
                .scrape_with(scraper.as_ref(), &game, &settings, &cache, None)
                .await;
            if self.overtaken(game_id) {
                return Ok(());
            }
            let Some(result) = result.filter(|result| {
                has_text(result) || result.title.as_deref().is_some_and(|t| !t.is_empty())
            }) else {
                continue;
            };
            if self.library.get_game(game_id).is_none() {
                return Ok(());
            }
            texts.push(result);
        }
        // Only the scrapers count as a find (with the art and HLTB below): a game that has only the database's row is
        // kept with its facts but stays 'failed', so a later scan still fetches its description and art.
        let mut found = texts.len() > usize::from(db_found);
        // The year the text sources agree on first (their priority order): art matched by name goes by it.
        let text_year = texts
            .iter()
            .find_map(|t| year_of(t.metadata.release_date.as_deref()));
        if let Some(year) = text_year.filter(|year| *year != 0) {
            self.q.lock().year_hints.insert(game_id.to_string(), year);
        }
        let art = self
            .art_step(game_id, &game, &settings, &cache, force)
            .await;
        // Only this run's: a later run without a text year goes by the game's recorded one.
        self.q.lock().year_hints.remove(game_id);
        let Some(art) = art? else {
            return Ok(());
        };
        self.art_finished(game_id);
        if self.overtaken(game_id) {
            return Ok(());
        }
        if !art.filled.is_empty() {
            found = true;
        }
        let Some(before) = self.library.get_game(game_id) else {
            return Ok(());
        };
        let (title, mut metadata) = Self::merge_text(&before, &texts, force)?;
        let hltb = self
            .fetch_hltb(
                game_id,
                &settings,
                force,
                title.as_deref(),
                metadata.release_date.as_deref(),
            )
            .await?;
        if hltb.is_some() {
            found = true;
        }
        {
            let _turn = self.turn.lock();
            // The cover lane may have landed art for this game and counted it as found for the UI already.
            let Some(current) = self.library.get_game(game_id) else {
                return Ok(());
            };
            if self.overtaken(game_id) {
                return Ok(());
            }
            if self.has_own_art(&current) {
                found = true;
            }
            // A game flagged by recheck_console_matches is through with it once a forced run is in which every source
            // that matches by name answered and the art of SteamGridDB's game landed; until then it keeps its mark and
            // its old rule number, and is run again later (`rematch_held`: not at once, a source may keep failing).
            let marked = is_flagged(&current);
            let (art_missed, source_failed) = {
                let cache = cache.lock();
                let art_missed = cache
                    .get(&ScraperId::Steamgriddb)
                    .and_then(|entry| entry.result.as_ref())
                    .is_some_and(|result| {
                        SCRAPER_ART_KINDS.into_iter().any(|kind| {
                            scraped_url(&result.media, kind).is_some()
                                && !has_custom(&current, kind)
                                && !self.has_art(&current, kind)
                        })
                    });
                let source_failed = REMATCH_SOURCES
                    .iter()
                    .any(|id| cache.get(id).is_some_and(|entry| entry.failed));
                (art_missed, source_failed)
            };
            let unanswered = marked && (!force || art_missed || source_failed);
            if !art.sources.is_empty() {
                metadata
                    .sources
                    .get_or_insert_with(IndexMap::new)
                    .extend(art.sources);
            }
            if hltb.is_some() {
                metadata.hltb = hltb;
            }
            // Matched just now, with the current rules: nothing to re-check.
            if found && !unanswered {
                metadata.name_match_rules = Some(NAME_MATCH_RULES);
            }
            if force && unanswered {
                metadata.rematch_tried = Some(GameMetadataRematchTried {
                    at: now_iso(),
                    count: current
                        .metadata
                        .rematch_tried
                        .as_ref()
                        .map_or(0, |tried| tried.count)
                        + 1,
                });
            }
            // The Steam tags pass a Refresh kicks runs alongside this one: answers it wrote meanwhile (controls, VAC,
            // Workshop) are the game's current ones, not those of the snapshot the database row was laid on.
            metadata.steam_tags = metadata
                .steam_tags
                .map(|tags| with_live_steam_facts(tags, current.metadata.steam_tags.as_ref()));
            self.library.apply_metadata(
                game_id,
                ApplyMetadataUpdate {
                    title,
                    metadata: (metadata != GameMetadata::default()).then_some(metadata),
                    status: Some(if found {
                        GameMetadataStatus::Done
                    } else {
                        GameMetadataStatus::Failed
                    }),
                    ..Default::default()
                },
                apply_options(force, true),
            )?;
            if marked && !unanswered {
                self.clear_rematch(game_id);
            }
            self.note_cover_outcome(game_id, false)?;
        }
        self.changed.note([game_id.to_string()]);
        // A game the database lacked, now matched: offered to it (the service checks the setting and the game).
        if let Some(database) = database.filter(|_| !db_found && found) {
            database.note_scraped(game_id);
        }
        Ok(())
    }

    /// The art part of `process_game`; None when the user identified the game meanwhile.
    async fn art_step(
        &self,
        game_id: &str,
        game: &Game,
        settings: &Settings,
        cache: &ResultCache,
        force: bool,
    ) -> anyhow::Result<Option<FilledArt>> {
        if let Err(err) = self.rematch_by_year(game_id, settings, cache).await {
            self.log.debug(format!(
                "year re-match failed for {game_id}: {}",
                describe_error(&err)
            ));
        }
        if force && is_flagged(game) && !self.overtaken(game_id) {
            self.replace_steam_grid_db_match(game_id, settings, cache)
                .await?;
        }
        if self.overtaken(game_id) {
            return Ok(None);
        }
        let chain = self.art_chain(settings, Some(game_id));
        let options = FillArtOptions {
            overwrite: force,
            use_sources: true,
            seeds: self.job_seeds(game_id),
            lookahead: Some(self.lookahead_over(QueueOf::Full)),
            abandonable: true,
            kinds: None,
        };
        self.fill_art(game_id, settings, &chain, cache, options)
            .await
            .map(Some)
    }

    fn job_seeds(&self, game_id: &str) -> Option<Vec<ArtSeed>> {
        self.q.lock().jobs.get(game_id).map(|job| job.seeds.clone())
    }

    /// The art-only run of a 'done' game (`Job.art_only`): the art fill for the kinds it is missing over the art
    /// chain, the local caches and the direct sources. Nothing it has is replaced (no overwrite), its text, HLTB
    /// times, status and the user's edits are not touched; only the art sources' ids are added to `metadata.sources`.
    async fn process_missing_art(&self, game_id: &str) -> anyhow::Result<()> {
        let Some(game) = self.library.get_game(game_id) else {
            return Ok(());
        };
        if self.overtaken(game_id) {
            return Ok(());
        }
        let cover_retry = self
            .q
            .lock()
            .jobs
            .get(game_id)
            .is_some_and(|job| job.cover_retry);
        if cover_retry && (self.has_art(&game, ArtKind::Cover) || has_custom(&game, ArtKind::Cover))
        {
            self.art_finished(game_id);
            self.note_cover_outcome(game_id, true)?;
            self.changed.note([game_id.to_string()]);
            return Ok(());
        }
        let settings = self.settings.get();
        let chain = self.art_chain(&settings, Some(game_id));
        let cache = self.results_for(game_id);
        let options = FillArtOptions {
            overwrite: false,
            use_sources: true,
            seeds: self.job_seeds(game_id),
            lookahead: Some(self.lookahead_over(QueueOf::Full)),
            abandonable: true,
            // Only the kinds it lacks: a small cover it has is not upgraded here (nothing it has is replaced).
            kinds: Some(
                missing_art_kinds(&game)
                    .into_iter()
                    .map(ArtKind::from)
                    .collect(),
            ),
        };
        let art = self
            .fill_art(game_id, &settings, &chain, &cache, options)
            .await?;
        self.art_finished(game_id);
        if self.overtaken(game_id) || self.library.get_game(game_id).is_none() {
            return Ok(());
        }
        if !art.sources.is_empty() {
            self.library.apply_metadata(
                game_id,
                update_sources(art.sources),
                apply_options(false, true),
            )?;
        }
        if !art.filled.is_empty() {
            let kinds: Vec<&str> = art.filled.iter().map(|kind| kind.as_str()).collect();
            self.log
                .debug(format!("missing art for {game_id}: {}", kinds.join(", ")));
        }
        self.note_cover_outcome(game_id, true)?;
        self.changed.note([game_id.to_string()]);
        Ok(())
    }

    /// `library.clearMetadataField(id, key, { quiet: true })`.
    fn clear_field(&self, game_id: &str, key: &str) {
        self.library.clear_metadata_field(
            game_id,
            key,
            ClearMetadataFieldOptions { quiet: Some(true) },
        );
    }

    /// After a run: a game left without a cover (none scraped, none of the user's) records `coverMissing` (when, how
    /// many runs in a row) for the automatic enqueues' back-off, whatever its status; one with a cover forgets it. A
    /// cover that landed in an art-only run also ends the game's `scrapeMissed` back-off (`clear_missed`).
    fn note_cover_outcome(&self, game_id: &str, clear_missed: bool) -> anyhow::Result<()> {
        let Some(game) = self
            .library
            .get_game(game_id)
            .filter(|game| game.remote.is_none())
        else {
            return Ok(());
        };
        if self.has_art(&game, ArtKind::Cover) || has_custom(&game, ArtKind::Cover) {
            self.clear_field(game_id, "coverMissing");
            if clear_missed {
                self.clear_field(game_id, "scrapeMissed");
            }
            return Ok(());
        }
        // A paused art source was not asked: no evidence of one more cover-less run.
        let paused = self.q.lock().scrape_paused.contains(game_id);
        let count = game.metadata.cover_missing.map_or(0, |missed| missed.count);
        self.library.apply_metadata(
            game_id,
            update_of(GameMetadata {
                cover_missing: Some(GameMetadataCoverMissing {
                    at: now_iso(),
                    count: count + i64::from(!paused),
                }),
                ..Default::default()
            }),
            apply_options(true, true),
        )?;
        Ok(())
    }

    /// The PlayOut database when it is switched on and the game is this PC's own (never a paired host's).
    fn database_for(
        &self,
        game: &Game,
        settings: &Settings,
    ) -> Option<Arc<dyn GameDatabaseLookup>> {
        if game.remote.is_some() || !settings.scrapers.game_database.enabled {
            return None;
        }
        self.game_database.clone()
    }

    /// A database row as a text result. The Steam tags record keeps the controls badge the game has (the row has no
    /// controls), so a Refresh that lays the row's tags does not lose it; its Valve Anti-Cheat answer (PeerParty) and
    /// the Steam Workshop answer (the game page's Workshop link) are kept the same way.
    fn database_result(game: &Game, row: &GameDbRow) -> ScrapedResult {
        let mut metadata = game_db_metadata_of(row, game.source == SourceId::Rom, &now_iso());
        metadata.steam_tags = metadata
            .steam_tags
            .map(|tags| with_live_steam_facts(tags, game.metadata.steam_tags.as_ref()));
        ScrapedResult {
            title: None,
            metadata,
            media: ScrapedMedia::default(),
        }
    }

    /// The game is through with the mark of `recheck_console_matches` (matched again, or identified by the user).
    fn clear_rematch(&self, game_id: &str) {
        self.clear_field(game_id, "rematch");
        self.clear_field(game_id, "rematchTried");
    }

    /// Whether the game has art that is not the user's own custom art (what makes a run count as a find).
    fn has_own_art(&self, game: &Game) -> bool {
        ART_KINDS.into_iter().any(|kind| {
            (kind == ArtKind::Screenshot || !has_custom(game, kind)) && self.has_art(game, kind)
        })
    }

    /// Records a full-lane miss on the game (when, and how many in a row) for the automatic enqueues' backoff, and
    /// forgets it once a run found something. A run in which a scraper did not answer (`errored`) is no evidence that
    /// the game is unknown: it is not counted as one more miss in a row and only holds the game back for
    /// `errored_retry_delay_ms`. A run that left out a source that paused itself (`paused`) raises neither count.
    /// Quiet: the run's own write already announced the game.
    fn note_outcome(
        &self,
        game_id: &str,
        status: MetadataProgressStatus,
        errored: bool,
        paused: bool,
    ) {
        let Some(game) = self.library.get_game(game_id) else {
            return;
        };
        if status == MetadataProgressStatus::Done {
            self.clear_field(game_id, "scrapeMissed");
            return;
        }
        let last = game.metadata.scrape_missed;
        let misses = last.as_ref().map_or(0, |last| last.count);
        let last_errors = last.and_then(|last| last.errors).filter(|n| *n != 0);
        let (count, errors) = if errored {
            (misses, Some(last_errors.unwrap_or(0) + 1))
        } else if paused {
            // A source that paused itself was not asked: neither one more miss nor one more error; the game waits as
            // its last record says (a first one: `failed_retry_delay_ms(0)`, about the pause's hour).
            (misses, last_errors)
        } else {
            (misses + 1, None)
        };
        // The game was there a moment ago; one removed since has nothing to record.
        let _ = self.library.apply_metadata(
            game_id,
            update_of(GameMetadata {
                scrape_missed: Some(GameMetadataScrapeMissed {
                    at: now_iso(),
                    count,
                    errors,
                }),
                ..Default::default()
            }),
            apply_options(true, true),
        );
    }

    fn pump_full(&self) {
        let _turn = self.turn.lock();
        let Some(this) = self.arc().filter(|_| !self.disposed()) else {
            return;
        };
        let wait_max = self.full_lane_wait_max;
        // The full lane waits while the cover lane has work: a new enqueue pauses it again (games in flight finish).
        // After `FULL_LANE_WAIT_MAX_MS` of network stage it runs beside the cover lane instead.
        {
            let mut q = self.q.lock();
            if !q.full_queue.is_empty()
                && !q.full_lane_may_run(wait_max)
                && q.full_wait_timer.is_none()
            {
                if let Some(since) = q.network_since {
                    let weak = self.weak.clone();
                    q.full_wait_timer = Some(tokio::spawn(async move {
                        tokio::time::sleep_until(since + wait_max).await;
                        if let Some(inner) = weak.upgrade() {
                            inner.q.lock().full_wait_timer = None;
                            inner.pump_full();
                        }
                    }));
                }
            }
        }
        loop {
            let (game_id, force, art_only) = {
                let mut q = self.q.lock();
                if !q.full_lane_may_run(wait_max) || q.full_active.len() >= FULL_CONCURRENCY {
                    break;
                }
                let Some(game_id) = q.full_queue.pop_front() else {
                    break;
                };
                let force = q.forced.remove(&game_id);
                let art_only = !force && q.jobs.get(&game_id).is_some_and(|job| job.art_only);
                q.full_active.insert(game_id.clone());
                q.art_pending.insert(game_id.clone());
                (game_id, force, art_only)
            };
            let inner = this.clone();
            tokio::spawn(async move {
                let run = async {
                    if art_only {
                        inner.process_missing_art(&game_id).await
                    } else {
                        inner.process_game(&game_id, force).await
                    }
                };
                let outcome = catch_panic_async(run)
                    .await
                    .unwrap_or_else(|panic| Err(panic_error(panic)));
                inner.full_run_ended(&game_id, art_only, outcome);
            });
        }
    }

    fn full_run_ended(&self, game_id: &str, art_only: bool, outcome: anyhow::Result<()>) {
        let _turn = self.turn.lock();
        let status = match outcome {
            Ok(()) => {
                let failed = self
                    .library
                    .get_game(game_id)
                    .is_some_and(|game| game.metadata_status == GameMetadataStatus::Failed);
                if failed {
                    MetadataProgressStatus::Failed
                } else {
                    MetadataProgressStatus::Done
                }
            }
            Err(err) => {
                self.log.error(format!(
                    "metadata failed for {game_id}: {}",
                    describe_error(&err)
                ));
                if art_only {
                    // An art-only run that broke off leaves the game as it was ('done', its text untouched).
                    MetadataProgressStatus::Done
                } else {
                    // The run broke off: like a scraper that did not answer, that is not "nothing exists for this
                    // game".
                    self.q.lock().scrape_errors.insert(game_id.to_string());
                    // Fails only for a game that left the library.
                    let _ = self.library.apply_metadata(
                        game_id,
                        update_status(GameMetadataStatus::Failed),
                        ApplyMetadataOptions::default(),
                    );
                    MetadataProgressStatus::Failed
                }
            }
        };
        let (paused, errored) = {
            let mut q = self.q.lock();
            q.full_active.remove(game_id);
            (
                q.scrape_paused.remove(game_id),
                q.scrape_errors.remove(game_id),
            )
        };
        // An art-only run is no text run: the game's `scrapeMissed` stays (a landed cover cleared it already).
        if !art_only {
            self.note_outcome(game_id, status, errored, paused);
        }
        // A game removed (or failed) before its art step still leaves the 'art' stage.
        self.art_finished(game_id);
        // A forced refresh asked for while this run was in flight (custom art cleared, user pressed Refresh) runs
        // again now, so the request is not lost; queued inline so this event's count includes it.
        let rerun = self.q.lock().rerun.remove(game_id)
            && !self.disposed()
            && self.library.get_game(game_id).is_some();
        if rerun {
            {
                let mut q = self.q.lock();
                if let Some(job) = q.jobs.get_mut(game_id) {
                    job.force = true;
                    job.art_only = false;
                }
                // Asked for after the user identified the game: that run is theirs.
                q.user_picked.remove(game_id);
                // A fresh run asks the scrapers again instead of replaying this run's memoised answers.
                q.results.remove(game_id);
                q.full_queue.push_back(game_id.to_string());
                q.forced.insert(game_id.to_string());
            }
            let _ = self.library.apply_metadata(
                game_id,
                update_status(GameMetadataStatus::Pending),
                ApplyMetadataOptions::default(),
            );
            self.art_progress.changed();
            self.emit_progress(game_id, status, MetadataLane::Full, self.title_now(game_id));
        } else {
            self.finish_job(game_id, status, MetadataLane::Full);
        }
        self.pump_full();
    }

    // --- cover lane --------------------------------------------------------------

    /// Whether a game the local stage could not cover has anything left to try on the network.
    fn needs_network(job: &Job) -> bool {
        if job.offline {
            return false;
        }
        if job.cover_only || job.seed_only {
            return job
                .seeds
                .iter()
                .any(|seed| seed.url.as_deref().is_some_and(|url| !url.is_empty()));
        }
        true
    }

    /// A seed landed art on a game an automatic enqueue was holding back as recently failed (a seed-only job): that
    /// is new information, not a repeat miss, so the job goes through the full lane once after all. It ends 'done'
    /// there (the game has art now) with whatever text and HLTB the sources have, instead of staying 'failed' with a
    /// cover that no later scan would name again.
    fn promote_seeded(&self, game_id: &str, job: &Job) -> bool {
        if !job.seed_only || job.cover_only || job.offline || job.full {
            return false;
        }
        let failed = self
            .library
            .get_game(game_id)
            .is_some_and(|game| game.metadata_status == GameMetadataStatus::Failed);
        if !failed {
            return false;
        }
        // The cover lane's writes are batched: the game has its art only once they are written.
        self.batcher.flush();
        if !self
            .library
            .get_game(game_id)
            .is_some_and(|game| self.has_own_art(&game))
        {
            return false;
        }
        {
            let mut q = self.q.lock();
            if let Some(job) = q.jobs.get_mut(game_id) {
                job.seed_only = false;
                job.full = true;
            }
            q.full_queue.push_back(game_id.to_string());
        }
        let _ = self.library.apply_metadata(
            game_id,
            update_status(GameMetadataStatus::Pending),
            ApplyMetadataOptions::default(),
        );
        self.art_progress.changed();
        true
    }

    fn pump_cover(&self) {
        let _turn = self.turn.lock();
        let Some(this) = self.arc() else {
            return;
        };
        // The local stage (path seeds, local caches: no network) drains first; the network stage (URL seeds, direct
        // URLs, SteamGridDB) only fills the slots the local stage leaves free, so covers already on this PC never
        // wait behind downloads.
        while !self.disposed() {
            let (stage, game_id, job) = {
                let mut q = self.q.lock();
                if q.cover_active.len() >= COVER_CONCURRENCY {
                    break;
                }
                let (stage, game_id) = if let Some(id) = q.cover_queue.pop_front() {
                    (CoverLaneStage::Local, id)
                } else if let Some(id) = q.network_queue.pop_front() {
                    (CoverLaneStage::Network, id)
                } else {
                    break;
                };
                let job = q.jobs.get(&game_id).cloned();
                (stage, game_id, job)
            };
            let (Some(job), Some(game)) = (job, self.library.get_game(&game_id)) else {
                self.q.lock().jobs.remove(&game_id);
                self.art_progress.finished(ArtProgressStage::Cover);
                continue;
            };
            {
                let mut q = self.q.lock();
                q.local_index_used = true;
                if stage == CoverLaneStage::Network && q.network_since.is_none() {
                    q.network_since = Some(Instant::now());
                }
                q.cover_active.insert(game_id.clone());
            }
            let options = CoverLaneOptions {
                stage,
                seeds: job.seeds.clone(),
                cover_only: job.cover_only,
                offline: job.offline,
                seed_only: job.seed_only,
                force: job.force,
                defer_extras: Some(job.full),
                lookahead: Some(self.lookahead_over(QueueOf::Network)),
            };
            let inner = this.clone();
            tokio::spawn(async move {
                let ids = art_ids_of(&game);
                let run = inner.cover_lane.run_cover_lane(&game, &ids, options);
                let outcome = catch_panic_async(run)
                    .await
                    .unwrap_or_else(|panic| Err(panic_error(panic)));
                let covered = match outcome {
                    Ok(CoverLaneOutcome { covered, .. }) => covered,
                    Err(err) => {
                        inner.log.warn(format!(
                            "cover lane failed for \"{}\": {}",
                            game.title,
                            describe_error(&err)
                        ));
                        false
                    }
                };
                inner.cover_run_ended(&game_id, stage, covered, job);
            });
        }
    }

    /// `started` is the job the run began with.
    fn cover_run_ended(&self, game_id: &str, stage: CoverLaneStage, covered: bool, started: Job) {
        let _turn = self.turn.lock();
        let job = {
            let mut q = self.q.lock();
            q.cover_active.remove(game_id);
            // A full job can be gone by now (beside a slow network stage the full lane may be through with the game
            // first) or be a newer one: this run is still that of the job it began with, which is not finished twice.
            if started.full {
                started
            } else {
                q.jobs.get(game_id).cloned().unwrap_or(started)
            }
        };
        if self.disposed() {
            return;
        }
        // A cover now (landed, or there already): the game's "ended without a cover" back-off is over.
        if covered {
            self.clear_field(game_id, "coverMissing");
        }
        if stage == CoverLaneStage::Local && !covered && Self::needs_network(&job) {
            self.q.lock().network_queue.push_back(game_id.to_string());
        } else {
            self.art_progress.finished(ArtProgressStage::Cover);
            if job.full || self.promote_seeded(game_id, &job) {
                self.schedule_progress(game_id);
            } else {
                self.finish_job(game_id, MetadataProgressStatus::Done, MetadataLane::Cover);
            }
        }
        self.pump_cover();
        let idle = {
            let mut q = self.q.lock();
            let idle = q.cover_lane_size() == 0;
            if idle {
                q.network_since = None;
                if let Some(timer) = q.full_wait_timer.take() {
                    timer.abort();
                }
            }
            idle
        };
        if idle {
            // The full lane reads what the cover lane landed (media, the 'small' cover marker): write it first.
            self.batcher.flush();
        }
        self.pump_full();
    }

    // --- enqueue -----------------------------------------------------------------

    /// New games get the PlayOut database's facts at once from what it has in memory (no download), only into empty
    /// fields, so a big new library shows its facts long before the full lane reaches each game (whose run looks the
    /// database up again).
    fn fill_from_database(&self, game_ids: &[String], downloaded: bool) {
        let _turn = self.turn.lock();
        let (Some(database), Some(this)) = (self.game_database.clone(), self.arc()) else {
            return;
        };
        if game_ids.is_empty() || self.disposed() {
            return;
        }
        let settings = self.settings.get();
        let mut changed: Vec<String> = Vec::new();
        let mut missed: Vec<Game> = Vec::new();
        for game_id in game_ids {
            let Some(game) = self.library.get_game(game_id) else {
                continue;
            };
            if self.database_for(&game, &settings).is_none() {
                continue;
            }
            {
                let q = self.q.lock();
                // After the download: only games still waiting for their run (a run looks the database up itself).
                if q.user_picked.contains(game_id)
                    || (downloaded
                        && (!q.jobs.contains_key(game_id)
                            || q.full_active.contains(game_id)
                            || q.forced.contains(game_id)))
                {
                    continue;
                }
            }
            let Some(found) = database.lookup_cached(&game) else {
                missed.push(game);
                continue;
            };
            let written = self.library.apply_metadata(
                game_id,
                update_of(Self::database_result(&game, &found.row).metadata),
                apply_options(false, true),
            );
            if written.is_ok() {
                changed.push(game_id.clone());
            }
        }
        if !changed.is_empty() {
            self.changed.note(changed);
        }
        // Games whose shards were not in memory: once they are downloaded, the same fill for those still waiting.
        if !downloaded && !missed.is_empty() {
            tokio::spawn(async move {
                let fill = async {
                    database.prefetch_games(&missed).await;
                    let ids: Vec<String> = missed.into_iter().map(|game| game.id).collect();
                    this.fill_from_database(&ids, true);
                };
                if let Err(panic) = catch_panic_async(fill).await {
                    this.log.debug(format!(
                        "game database: instant fill failed: {}",
                        describe_error(&panic_error(panic))
                    ));
                }
            });
        }
    }

    fn enqueue(&self, game_ids: &[String], opts: EnqueueOptions) -> usize {
        let _turn = self.turn.lock();
        if self.disposed() {
            return 0;
        }
        let missing_art = opts.missing_art == Some(true);
        let force_all = opts.force == Some(true);
        let retry_failed = force_all || opts.retry_failed == Some(true);
        let cover_only = opts.cover_only == Some(true);
        let offline = opts.offline == Some(true);
        let given_seeds = opts.seeds.unwrap_or_default();
        let seed_count = given_seeds.len();
        let set = |text: Option<&str>| text.is_some_and(|text| !text.is_empty());
        let mut seeds_by_game: IndexMap<String, Vec<ArtSeed>> = IndexMap::new();
        for seed in given_seeds {
            if seed.game_id.is_empty() || (!set(seed.path.as_deref()) && !set(seed.url.as_deref()))
            {
                continue;
            }
            // A seed for art the game already has, or for a URL that answered 404 in an earlier run, costs nothing
            // (every launch re-imports the owned list, and the tracker's confirming scans report the same files).
            if !force_all && seed.kind != ArtKind::Screenshot {
                if let Some(game) = self.library.get_game(&seed.game_id) {
                    if has_media(&game.media, seed.kind) || has_custom(&game, seed.kind) {
                        continue;
                    }
                    if let Some(url) = seed.url.as_ref().filter(|url| !url.is_empty()) {
                        if missing_art_urls(&game, seed.kind.into()).contains(url) {
                            continue;
                        }
                    }
                }
            }
            seeds_by_game
                .entry(seed.game_id.clone())
                .or_default()
                .push(seed);
        }
        let stale_indexes = {
            let mut q = self.q.lock();
            if q.jobs.is_empty() {
                q.done = 0;
            }
            let stale = q.cover_lane_size() == 0 && q.local_index_used;
            if stale {
                q.local_index_used = false;
            }
            stale
        };
        // A batch that starts while the cover lane is idle (the full lane may still be busy for an hour) re-reads the
        // local caches: Steam may have written art for these very games since the indexes were built.
        if stale_indexes {
            self.cover_lane.reset_local();
        }
        let mut accepted: Vec<String> = Vec::new();
        let mut pending: Vec<String> = Vec::new();
        let mut art_only_count = 0;
        let wanted: IndexSet<String> = game_ids
            .iter()
            .chain(seeds_by_game.keys())
            .cloned()
            .collect();
        let has_seeds = !seeds_by_game.is_empty();
        for game_id in wanted {
            let Some(game) = self.library.get_game(&game_id) else {
                self.log.debug(format!("enqueue: unknown game {game_id}"));
                continue;
            };
            let seeds = seeds_by_game
                .get_mut(&game_id)
                .map(std::mem::take)
                .unwrap_or_default();
            // A game recheck_console_matches flagged whose forced run did not get through (the app quit first, or the
            // source did not answer): whatever asks for its metadata next replaces the wrong match, it does not fill
            // gaps beside it. Not while such a run failed a short while ago (`rematch_held`): then the game is as any
            // other until later.
            let force = force_all
                || (is_flagged(&game) && !cover_only && !offline && !rematch_held(&game, None));
            {
                let mut guard = self.q.lock();
                let q = &mut *guard;
                if let Some(existing) = q.jobs.get_mut(&game_id) {
                    // Already queued or in flight: a forced request is honoured once the current run is through,
                    // seeds join the cover job when it has not started yet.
                    // The user's "Refresh missing" over a queued automatic cover retry: all the missing art is looked
                    // for.
                    if missing_art {
                        existing.cover_retry = false;
                    }
                    if !seeds.is_empty()
                        && (q.cover_queue.contains(&game_id) || q.network_queue.contains(&game_id))
                    {
                        existing.seeds.extend(seeds);
                    }
                    let mut now_pending = false;
                    if force_all {
                        if q.full_active.contains(&game_id) {
                            q.rerun.insert(game_id.clone());
                        } else if existing.full {
                            existing.force = true;
                            q.forced.insert(game_id.clone());
                            // An art-only job waiting for the full lane becomes the full run the user asked for.
                            now_pending = std::mem::take(&mut existing.art_only);
                            // A refresh asked for after the user identified the game is theirs too.
                            q.user_picked.remove(&game_id);
                        }
                    }
                    drop(guard);
                    if now_pending {
                        self.library.set_metadata_status_batch(
                            std::slice::from_ref(&game_id),
                            GameMetadataStatus::Pending,
                        );
                    }
                    continue;
                }
            }
            let done = game.metadata_status == GameMetadataStatus::Done;
            // A game that failed a short while ago is treated as 'done' by an automatic enqueue (its seeds still
            // run): otherwise every scan / import would send each unmatched game through the whole scraper chain
            // again.
            let is_done = done || (!retry_failed && !cover_only && failed_recently(&game, None));
            // A 'done' game missing art: the user's "Refresh missing" (or a newly saved key) looks for that art at
            // once; an automatic enqueue only once the game's "ended without a cover" back-off has run out. A
            // cover-less game without the marker (scraped before 0.9.82) was never tried under these rules: it is due
            // now, and its run records the marker, so the back-off applies from then on. Art only: the text of a
            // matched game is never scraped again in the background.
            let art_only = done
                && !force
                && !cover_only
                && !offline
                && !missing_art_kinds(&game).is_empty()
                && (missing_art
                    || (!has_media(&game.media, ArtKind::Cover)
                        && !has_custom(&game, ArtKind::Cover)
                        && !cover_missing_recently(&game, None)));
            if is_done && !force && seeds.is_empty() && !art_only {
                continue;
            }
            let seed_only = is_done && !force && !art_only;
            let full = !cover_only && !offline && !seed_only;
            {
                let mut q = self.q.lock();
                q.jobs.insert(
                    game_id.clone(),
                    Job {
                        seeds,
                        cover_only,
                        offline,
                        seed_only,
                        force,
                        full,
                        art_only,
                        cover_retry: art_only && !missing_art,
                        was_done: done,
                    },
                );
                q.cover_queue.push_back(game_id.clone());
                if full {
                    q.full_queue.push_back(game_id.clone());
                    if force {
                        q.forced.insert(game_id.clone());
                    }
                }
            }
            if full {
                // An art-only job keeps the game's status: it is 'done', and stays so.
                if art_only {
                    art_only_count += 1;
                } else {
                    pending.push(game_id.clone());
                }
            }
            accepted.push(game_id);
        }
        let Some(first) = accepted.first().cloned() else {
            return 0;
        };
        if !pending.is_empty() {
            self.library
                .set_metadata_status_batch(&pending, GameMetadataStatus::Pending);
        }
        {
            let q = self.q.lock();
            pending.retain(|id| !q.jobs.get(id).is_some_and(|job| job.force));
        }
        self.fill_from_database(&pending, false);
        let (cover, full) = {
            let q = self.q.lock();
            (q.cover_lane_size(), q.full_lane_size())
        };
        let mut line = format!(
            "queued {} game(s): cover lane {cover}, full lane {full}",
            accepted.len()
        );
        if has_seeds {
            line.push_str(&format!(", {seed_count} seed(s)"));
        }
        if cover_only {
            line.push_str(", covers only");
        }
        if offline {
            line.push_str(", offline");
        }
        if art_only_count > 0 {
            line.push_str(&format!(", {art_only_count} for missing art only"));
        }
        self.log.info(line);
        self.emit_progress(
            &first,
            MetadataProgressStatus::Pending,
            MetadataLane::Cover,
            None,
        );
        self.pump_cover();
        self.art_progress.changed();
        accepted.len()
    }

    // --- one-time re-check of ROM matches made before the console counted -----------

    /// Whether the SteamGridDB game a ROM's art is from is a same-titled game of another year where SteamGridDB has
    /// one of the game's own year ("SSX" of 2000 for the 2012 game): Wrong; Fine when not (or when nothing can tell:
    /// no recorded year, no date at SteamGridDB, a port dated years after the only game of that title); Unasked when
    /// SteamGridDB is not set up, Failed when it did not answer. One request by the recorded id (kept, so shared ids
    /// ask once), and a name search only when the years are more than YEAR_MATCH_WINDOW apart. The game the search
    /// then gives counts when it is of the game's year, or has no date (`pick_candidate` takes an undated same-titled
    /// game before one dated years away).
    async fn steam_grid_db_match_of(
        &self,
        game: &Game,
        sgdb: Option<&dyn Scraper>,
        settings: &Settings,
    ) -> SteamGridDbVerdict {
        let (Some(id), Some(year)) = (
            source_of(&game.metadata, "steamgriddb").filter(|id| !id.is_empty()),
            year_of(game.metadata.release_date.as_deref()),
        ) else {
            return SteamGridDbVerdict::Fine;
        };
        let has_its_art = game.metadata.sources.iter().flatten().any(|(key, value)| {
            value == ScraperId::Steamgriddb.as_str() && ART_SOURCE_KEY_RE.is_match(key)
        });
        if !has_its_art {
            return SteamGridDbVerdict::Fine;
        }
        let Some(sgdb) = sgdb else {
            return SteamGridDbVerdict::Unasked;
        };
        // None: a scraper that cannot tell a game's year.
        let Some(found) = sgdb.year_of(id, settings).await else {
            return SteamGridDbVerdict::Unasked;
        };
        let verdict: anyhow::Result<SteamGridDbVerdict> = async {
            match found? {
                Some(found) if (i64::from(found) - year).abs() > YEAR_MATCH_WINDOW => {}
                _ => return Ok(SteamGridDbVerdict::Fine),
            }
            let better = self.find_match(sgdb, game, settings).await?.candidate;
            let right = better.is_some_and(|better| {
                better.external_id != id
                    && (within_year(&better, year) || candidate_year(&better).is_none())
            });
            Ok(if right {
                SteamGridDbVerdict::Wrong
            } else {
                SteamGridDbVerdict::Fine
            })
        }
        .await;
        verdict.unwrap_or_else(|err| {
            self.log.debug(format!(
                "match re-check: SteamGridDB did not answer: {}",
                describe_error(&err)
            ));
            SteamGridDbVerdict::Failed
        })
    }

    fn has_job(&self, game_id: &str) -> bool {
        self.q.lock().jobs.contains_key(game_id)
    }

    /// Marks games as matched to another game by `source` and runs them again, forced.
    fn flag(&self, ids: &[String], source: ScraperId) -> anyhow::Result<()> {
        let _turn = self.turn.lock();
        let marked: Vec<String> = ids
            .iter()
            .filter(|id| self.library.get_game(id).is_some() && !self.has_job(id))
            .cloned()
            .collect();
        for id in &marked {
            self.library.apply_metadata(
                id,
                update_of(GameMetadata {
                    rematch: Some(source.as_str().to_string()),
                    ..Default::default()
                }),
                apply_options(true, true),
            )?;
        }
        if !marked.is_empty() {
            self.enqueue(
                &marked,
                EnqueueOptions {
                    force: Some(true),
                    ..Default::default()
                },
            );
        }
        Ok(())
    }

    /// Once after NAME_MATCH_RULES 5: the ROM games matched by older rules (never one the user identified) whose
    /// recorded match that rule would not make are scraped again (forced, so the wrong match's text and art are
    /// replaced; the user's own art and edits stay); the others are marked as checked, one by one, and never looked at
    /// again. Two checks, both starting from what is recorded:
    /// - the IGDB record is the game's title with edition words the ROM's own title does not have ("... - Limited
    ///   Edition" for the game): one IGDB request per 500 games, no search. A record under another name (an
    ///   alternative name, a compilation) is left alone, whatever IGDB lists it as.
    /// - the SteamGridDB game its art is from is a same-titled game of another year (`steam_grid_db_match_of`): one
    ///   SteamGridDB request for each ROM game with SteamGridDB art and a known year.
    ///
    /// A flagged game carries `metadata.rematch` (the source) until a forced run is through in which IGDB and
    /// SteamGridDB both answered and SteamGridDB's art landed: a quit before that leaves the mark, and the next start
    /// (or whatever enqueues the game first) runs it forced again; a run in which a source failed leaves it too, and
    /// is repeated only after a while (`rematch_held`), not on every start. A game whose source could not be asked
    /// (not configured, no answer) keeps its old rule number: asked next start. SteamGridDB is not asked about the
    /// rest of the library once it failed RECHECK_SGDB_FAILURES_MAX times in a pass.
    async fn recheck_console_matches(&self) -> anyhow::Result<()> {
        let settings = self.settings.get();
        if self.disposed() || !settings.scrapers.auto_scrape {
            return Ok(());
        }
        let eligible = |g: &Game| {
            g.source == SourceId::Rom
                && !source_of(&g.metadata, USER_MATCH_SOURCE).is_some_and(|s| !s.is_empty())
                && !self.has_job(&g.id)
        };
        // Flagged on an earlier start, and that forced run did not get through.
        let left: Vec<String> = self
            .library
            .games()
            .into_iter()
            .filter(|g| is_flagged(g) && eligible(g) && !rematch_held(g, None))
            .map(|g| g.id)
            .collect();
        if !left.is_empty() {
            self.log.info(format!(
                "match re-check: {} game(s) flagged earlier are scraped again",
                left.len()
            ));
            self.enqueue(
                &left,
                EnqueueOptions {
                    force: Some(true),
                    ..Default::default()
                },
            );
        }
        let stale: Vec<Game> = self
            .library
            .games()
            .into_iter()
            .filter(|g| {
                eligible(g)
                    && g.metadata_status == GameMetadataStatus::Done
                    && !is_flagged(g)
                    && g.metadata.name_match_rules.unwrap_or(0) < NAME_MATCH_RULES
            })
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        let mut unasked: HashSet<String> = HashSet::new();

        // 1. IGDB: an edition's record where the game has its own.
        let mut editions: Vec<String> = Vec::new();
        let with_igdb: Vec<(&Game, String)> = stale
            .iter()
            .filter_map(|g| {
                let id = source_of(&g.metadata, "igdb")?;
                let digits = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
                digits.then(|| (g, id.to_string()))
            })
            .collect();
        let igdb = self
            .configured(&[ScraperId::Igdb], &settings, None)
            .into_iter()
            .next();
        for batch in with_igdb.chunks(RECHECK_IGDB_BATCH) {
            if self.disposed() {
                break;
            }
            let ids: Vec<String> = batch.iter().map(|(_, id)| id.clone()).collect();
            // None: IGDB is not set up, or a scraper that cannot give its records.
            let answer = match &igdb {
                Some(igdb) => igdb.records_of(&ids, &settings).await,
                None => None,
            };
            match answer {
                Some(Ok(records)) => {
                    for (g, id) in batch {
                        let Some(record) = records.get(id) else {
                            continue;
                        };
                        // The record's title is the game's but for edition words: a ROM that names the edition itself
                        // ("... Limited Edition") is rightly on it, and a record under another name is not judged by
                        // its kind.
                        let found = title_match(&search_name_for(g, None), &record.title);
                        if found.exact && !found.own {
                            editions.push(g.id.clone());
                        }
                    }
                }
                other => {
                    if let Some(Err(err)) = other {
                        self.log.debug(format!(
                            "match re-check: IGDB did not answer: {}",
                            describe_error(&err)
                        ));
                    }
                    unasked.extend(batch.iter().map(|(g, _)| g.id.clone()));
                }
            }
        }
        if self.disposed() {
            return Ok(());
        }
        self.flag(&editions, ScraperId::Igdb)?;
        let mut flagged = editions.len();
        let editions: HashSet<String> = editions.into_iter().collect();

        // 2. SteamGridDB: art from a same-titled game of another year. Each game is settled as it is answered, so a
        // quit part-way through a large library does not ask about the settled ones again.
        let sgdb = self
            .configured(&[ScraperId::Steamgriddb], &settings, None)
            .into_iter()
            .next();
        let mut checked = 0;
        let mut failures = 0;
        for g in &stale {
            if editions.contains(&g.id) {
                continue;
            }
            let Some(game) = self.library.get_game(&g.id) else {
                continue;
            };
            // One whose IGDB record could not be asked about is looked at whole on the next start.
            if self.has_job(&g.id) || is_flagged(&game) || unasked.contains(&g.id) {
                continue;
            }
            let verdict = self
                .steam_grid_db_match_of(&game, sgdb.as_deref(), &settings)
                .await;
            if self.disposed() {
                return Ok(());
            }
            match verdict {
                SteamGridDbVerdict::Wrong => {
                    self.flag(std::slice::from_ref(&g.id), ScraperId::Steamgriddb)?;
                    flagged += 1;
                }
                SteamGridDbVerdict::Failed => {
                    unasked.insert(g.id.clone());
                    // A refused key, the PC offline: not one failing request per game of the library, on every start.
                    failures += 1;
                    if failures >= RECHECK_SGDB_FAILURES_MAX {
                        self.log.info(
                            "match re-check: SteamGridDB is not answering; the rest is asked next start",
                        );
                        break;
                    }
                }
                SteamGridDbVerdict::Unasked => {
                    unasked.insert(g.id.clone());
                }
                SteamGridDbVerdict::Fine => {
                    let _turn = self.turn.lock();
                    if self.library.get_game(&g.id).is_some() && !self.has_job(&g.id) {
                        self.library.apply_metadata(
                            &g.id,
                            update_of(GameMetadata {
                                name_match_rules: Some(NAME_MATCH_RULES),
                                ..Default::default()
                            }),
                            apply_options(true, true),
                        )?;
                        checked += 1;
                    }
                }
            }
        }
        self.log.info(format!(
            "match re-check: {} ROM game(s) matched by older rules: {flagged} scraped again, {checked} kept, {} asked \
             next start",
            stale.len(),
            unasked.len()
        ));
        Ok(())
    }

    // --- live Steam data ---------------------------------------------------------

    async fn refresh_live(&self, game_id: &str) -> anyhow::Result<()> {
        let Some(game) = self.library.get_game(game_id) else {
            return Ok(());
        };
        let Some(app_id) = steam_app_id_of(&game) else {
            return Ok(());
        };
        {
            let mut refreshed = self.live_refreshed_at.lock();
            if refreshed
                .get(game_id)
                .is_some_and(|at| at.elapsed() < Duration::from_millis(LIVE_TTL_MS))
            {
                return Ok(());
            }
            refreshed.insert(game_id.to_string(), Instant::now());
        }
        let peak_due = game
            .metadata
            .peak_players
            .as_ref()
            .and_then(|peak| date_parse_ms(&peak.updated_at))
            .is_none_or(|at| now_ms() - at >= PEAK_TTL_MS);
        let (count, peak) = tokio::try_join!((self.fetch_current_players)(app_id), async {
            if peak_due {
                (self.fetch_peak_players)(app_id).await
            } else {
                Ok(None)
            }
        })?;
        let now = now_iso();
        let record = |count: i64| GameMetadataCurrentPlayers {
            count,
            updated_at: now.clone(),
        };
        if (count.is_some() || peak.is_some()) && self.library.get_game(game_id).is_some() {
            self.library.apply_metadata(
                game_id,
                update_of(GameMetadata {
                    current_players: count.map(record),
                    peak_players: peak.map(record),
                    ..Default::default()
                }),
                apply_options(true, false),
            )?;
        }
        Ok(())
    }

    // --- the user's search and choice ----------------------------------------------

    async fn search(&self, game_id: &str, query: &str) -> anyhow::Result<Vec<MetadataCandidate>> {
        let game = self.library.require_game(game_id)?;
        let settings = self.settings.get();
        let query = Some(js_trim(query)).filter(|query| !query.is_empty());
        let chain = self.configured(&SEARCH_ORDER, &settings, None);
        let settled = futures::future::join_all(
            chain
                .iter()
                .map(|scraper| scraper.search(&game, &settings, query)),
        )
        .await;
        let mut out = Vec::new();
        for (scraper, outcome) in chain.iter().zip(settled) {
            match outcome {
                Ok(found) => out.extend(found.into_iter().take(MAX_CANDIDATES_PER_SCRAPER).map(
                    |candidate| MetadataCandidate {
                        scraper: scraper.id(),
                        ..candidate
                    },
                )),
                Err(err) => self.log.warn(format!(
                    "{}: search failed: {}",
                    scraper.id(),
                    describe_error(&err)
                )),
            }
        }
        Ok(out)
    }

    /// The scraper ids of the art `apply` landed, announced at once.
    fn write_sources(
        &self,
        game_id: &str,
        sources: IndexMap<String, String>,
    ) -> anyhow::Result<()> {
        if !sources.is_empty() && self.library.get_game(game_id).is_some() {
            self.library.apply_metadata(
                game_id,
                update_sources(sources),
                apply_options(true, false),
            )?;
        }
        Ok(())
    }

    async fn apply(&self, game_id: &str, candidate: MetadataCandidate) -> anyhow::Result<Game> {
        let game = self.library.require_game(game_id)?;
        let Some(scraper) = self.scrapers.get(&candidate.scraper) else {
            return Err(anyhow!("Unknown metadata source \"{}\"", candidate.scraper));
        };
        let settings = self.settings.get();
        let result = match scraper.fetch(&game, &candidate, &settings, None).await {
            Ok(result) => result,
            Err(err) => {
                let reason = describe_error(&err);
                self.log.warn(format!(
                    "{}: fetch failed for \"{}\": {reason}",
                    scraper.id(),
                    candidate.title
                ));
                return Err(err.context(format!("{}: {reason}", scraper.id())));
            }
        };
        {
            let _turn = self.turn.lock();
            // A run of this game still queued or in flight (a scan's, the forced one of `recheck_console_matches`)
            // must not put its own match over this one: it is not forced any more and writes nothing.
            {
                let mut guard = self.q.lock();
                let q = &mut *guard;
                if let Some(job) = q.jobs.get_mut(game_id) {
                    job.force = false;
                    q.user_picked.insert(game_id.to_string());
                    q.forced.remove(game_id);
                    q.rerun.remove(game_id);
                }
            }
            // The user picked this match: the previous match's source ids go, not just its text.
            let mut metadata = result.metadata.clone();
            metadata
                .sources
                .get_or_insert_with(IndexMap::new)
                .insert(USER_MATCH_SOURCE.to_string(), scraper.id().to_string());
            self.library.apply_metadata(
                game_id,
                ApplyMetadataUpdate {
                    title: result.title.clone(),
                    metadata: Some(metadata),
                    status: Some(GameMetadataStatus::Done),
                    ..Default::default()
                },
                ApplyMetadataOptions {
                    overwrite: Some(true),
                    replace_sources: Some(true),
                    ..Default::default()
                },
            )?;
            self.clear_rematch(game_id);
        }
        let cache = ResultCache::default();
        cache.lock().insert(
            scraper.id(),
            CachedResult {
                result: Some(result),
                candidate: Some(candidate),
                ..Default::default()
            },
        );
        // The chosen source replaces what it has; everything else still on the game came from the previous match and is
        // dropped before the chain fills the gaps, now searching by the corrected title. The local caches and direct
        // sources are keyed by store ids, which the previous match may have got wrong too, so only the scrapers run
        // here. The user is waiting on this call, so every write is announced at once.
        let supplied = self
            .fill_art(
                game_id,
                &settings,
                std::slice::from_ref(scraper),
                &cache,
                FillArtOptions {
                    overwrite: true,
                    ..Default::default()
                },
            )
            .await?;
        self.write_sources(game_id, supplied.sources)?;
        self.clear_stale_art(game_id, &supplied.filled).await?;
        let chain = self.art_chain(&settings, None);
        let rest = self
            .fill_art(
                game_id,
                &settings,
                &chain,
                &cache,
                FillArtOptions::default(),
            )
            .await?;
        self.write_sources(game_id, rest.sources)?;
        let hltb = self
            .fetch_hltb(game_id, &settings, true, None, None)
            .await?;
        if hltb.is_some() {
            self.library.apply_metadata(
                game_id,
                update_of(GameMetadata {
                    hltb,
                    ..Default::default()
                }),
                apply_options(true, false),
            )?;
        }
        self.batcher.flush();
        // The user's own match is a good one: offered to the PlayOut database when it lacks the game.
        if let Some(picked) = self.library.get_game(game_id) {
            if let Some(database) = self
                .database_for(&picked, &settings)
                .filter(|database| database.lookup_cached(&picked).is_none())
            {
                database.note_scraped(game_id);
            }
        }
        self.library.require_game(game_id)
    }

    // --- HowLongToBeat times looked up again -------------------------------------------

    /// Whether the start-up pass looks the game's times up again: times found before Solo times were read (`combined`
    /// absent), and scraped games with no times (an older matcher missed them: a port released years after HLTB's
    /// entry), except those HLTB answered "no match" for within the month. `years_by_title`: the years of the
    /// library's games by title (two games of one title years apart: "SSX" on two consoles).
    fn hltb_due(g: &Game, years_by_title: &HashMap<String, Vec<i64>>) -> bool {
        let Some(hltb) = &g.metadata.hltb else {
            return g.metadata_status == GameMetadataStatus::Done;
        };
        let title = title_of_game(g);
        // What is recorded says another game has this one's name: only then HLTB tags one of them with its year.
        let shares_name = |year: i64| {
            let website = g
                .metadata
                .links
                .as_ref()
                .and_then(|links| links.website.as_deref())
                .unwrap_or("");
            IGDB_SHARED_NAME_RE.is_match(website)
                || years_by_title
                    .get(&same_title_key(&title))
                    .is_some_and(|years| years.iter().any(|y| (y - year).abs() > YEAR_MATCH_WINDOW))
        };
        let rules = hltb.rules.unwrap_or(1);
        let missed_at = hltb.missed_at.as_deref().filter(|at| !at.is_empty());
        // Rule 5 only changed which entry a short title with a year is ("SSX" of 2012: HLTB's "SSX (2012)"): a miss by
        // it for any game (a miss says little, and such titles are few); another game's times only for a ROM known to
        // share its name with another game (most titles are short enough for `year_tag_hidden`, and nearly all of their
        // times are right: they are not all asked for again).
        let by_year_tag = rules < HLTB_MATCH_RULES
            && year_of(g.metadata.release_date.as_deref()).is_some_and(|year| {
                if missed_at.is_some() {
                    year_tag_hidden(&title, year, true)
                } else {
                    g.source == SourceId::Rom
                        && year_tag_hidden(&title, year, None)
                        && shares_name(year)
                }
            });
        if let Some(missed_at) = missed_at {
            return rules < 4
                || by_year_tag
                || date_parse_ms(missed_at).is_some_and(|at| now_ms() - at >= HLTB_MISS_RETRY_MS);
        }
        (rules < 4 && bundle_base(&title).is_some()) || by_year_tag || hltb.combined.is_none()
    }

    async fn backfill_hltb(&self) -> anyhow::Result<()> {
        if !self.settings.get().scrapers.hltb.enabled {
            return Ok(());
        }
        let games = self.library.games();
        let mut years_by_title: HashMap<String, Vec<i64>> = HashMap::new();
        for g in &games {
            if let Some(year) = year_of(g.metadata.release_date.as_deref()) {
                years_by_title
                    .entry(same_title_key(&title_of_game(g)))
                    .or_default()
                    .push(year);
            }
        }
        let mut stale: Vec<String> = games
            .into_iter()
            .filter(|g| Self::hltb_due(g, &years_by_title))
            .map(|g| g.id)
            .collect();
        // A different order each run: games HLTB cannot answer for cannot hold up the same rest every time.
        stale.shuffle(&mut rand::thread_rng());
        if stale.is_empty() {
            return Ok(());
        }
        self.log
            .info(format!("hltb: looking up {} game(s) again", stale.len()));
        let updated = self.backfill_games(&stale, &years_by_title).await;
        // The pass is over, however it ended.
        if !self.disposed() {
            self.events
                .emit(PlayOutEvent::HltbProgress(HltbProgress::default()));
        }
        self.log.info(format!(
            "hltb: {} of {} game(s) have times after looking again",
            updated?,
            stale.len()
        ));
        Ok(())
    }

    /// The lookups of `backfill_hltb`; how many games got times. The bottom bar ('hltb:progress') shows the games
    /// looked at of the pass's total and the one being matched.
    async fn backfill_games(
        &self,
        stale: &[String],
        years_by_title: &HashMap<String, Vec<i64>>,
    ) -> anyhow::Result<usize> {
        let mut updated = 0;
        let mut failed_in_row = 0;
        let mut last_report: Option<Instant> = None;
        let mut report = |done: usize, current: Option<String>, force: bool| {
            let interval = Duration::from_millis(HLTB_PROGRESS_INTERVAL_MS);
            if !force && last_report.is_some_and(|at| at.elapsed() < interval) {
                return;
            }
            last_report = Some(Instant::now());
            if !self.disposed() {
                self.events.emit(PlayOutEvent::HltbProgress(HltbProgress {
                    done: done.min(stale.len()) as i64,
                    total: stale.len() as i64,
                    current: current.filter(|title| !title.is_empty()),
                    source: None,
                }));
            }
        };
        report(0, None, true);
        for (index, game_id) in stale.iter().enumerate() {
            if self.disposed() || !self.settings.get().scrapers.hltb.enabled {
                break;
            }
            // Looked up again meanwhile (a refresh, the full lane), or gone.
            let Some(game) = self
                .library
                .get_game(game_id)
                .filter(|game| Self::hltb_due(game, years_by_title))
            else {
                continue;
            };
            let title = title_of_game(&game);
            // The first game's name shows at once; later ones at most twice a second.
            report(index, Some(title.clone()), index == 0);
            if index > 0 && index % HLTB_PROGRESS_LOG_EVERY == 0 {
                self.log.info(format!(
                    "hltb: {index} of {} game(s) looked up again, {updated} with times",
                    stale.len()
                ));
            }
            let year = year_of(game.metadata.release_date.as_deref());
            let outcome = (self.lookup_hltb_outcome)(title, year, hltb_consoles_of(&game))
                .await
                .unwrap_or(HltbTimesOutcome {
                    times: None,
                    failed: true,
                });
            if self.disposed() {
                break;
            }
            if outcome.failed {
                // HLTB not answering (or paused after failures): the rest waits for the next run.
                failed_in_row += 1;
                if failed_in_row >= 5 {
                    self.log
                        .info("hltb: lookups are not answering; the rest is looked up next run");
                    break;
                }
                continue;
            }
            failed_in_row = 0;
            let _turn = self.turn.lock();
            let Some(latest) = self.library.get_game(game_id) else {
                continue;
            };
            let bundle = bundle_base(&title_of_game(&latest)).is_some();
            let recorded = latest
                .metadata
                .hltb
                .filter(|hltb| hltb.missed_at.as_deref().is_none_or(str::is_empty));
            let (hltb, quiet) = match (outcome.times, recorded) {
                (Some(times), _) => {
                    updated += 1;
                    (hltb_record(&times, now_iso()), false)
                }
                // Times found before that HLTB no longer matches: kept, and not asked again. For a "Game + Add-on"
                // game they may be the add-on's: that game is recorded as having none.
                (None, Some(_)) if bundle => (hltb_miss(now_iso()), false),
                (None, Some(recorded)) => (
                    GameMetadataHltb {
                        combined: Some(false),
                        rules: Some(HLTB_MATCH_RULES),
                        ..recorded
                    },
                    true,
                ),
                // No match: recorded, so the next runs skip it for a month.
                (None, None) => (hltb_miss(now_iso()), true),
            };
            self.library.apply_metadata(
                game_id,
                update_of(GameMetadata {
                    hltb: Some(hltb),
                    ..Default::default()
                }),
                apply_options(true, quiet),
            )?;
        }
        Ok(updated)
    }

    // --- start and end ---------------------------------------------------------------

    /// Games left 'pending' by a crash or a quit mid-queue would otherwise never be picked up again: they were
    /// explicitly requested, so they resume even with auto-scrape off; without it they are only unstuck.
    fn resume(&self) {
        let _turn = self.turn.lock();
        self.q.lock().resume_timer = None;
        if self.disposed() {
            return;
        }
        let games = self.library.games();
        let stale: Vec<String> = games
            .iter()
            .filter(|g| g.metadata_status == GameMetadataStatus::Pending && !self.has_job(&g.id))
            .map(|g| g.id.clone())
            .collect();
        let auto_scrape = self.settings.get().scrapers.auto_scrape;
        // Matched games without a cover whose back-off has run out, or that never had one (no coverMissing marker:
        // scraped before 0.9.82): their missing art only (enqueue decides per game; the queue's own concurrency paces a
        // long list).
        let coverless: Vec<String> = games
            .iter()
            .filter(|g| {
                auto_scrape
                    && g.metadata_status == GameMetadataStatus::Done
                    && g.remote.is_none()
                    && !self.has_job(&g.id)
                    && missing_art_kinds(g)
                        .into_iter()
                        .any(|kind| ArtKind::from(kind) == ArtKind::Cover)
                    && !cover_missing_recently(g, None)
            })
            .map(|g| g.id.clone())
            .collect();
        if !coverless.is_empty() {
            self.log.info(format!(
                "looking again for the missing covers of {} game(s)",
                coverless.len()
            ));
            self.enqueue(&coverless, EnqueueOptions::default());
        }
        if stale.is_empty() {
            return;
        }
        if auto_scrape {
            self.log
                .info(format!("resuming {} pending metadata job(s)", stale.len()));
            // One enqueue: the lanes run COVER_CONCURRENCY / FULL_CONCURRENCY at a time, however long the list.
            self.enqueue(&stale, EnqueueOptions::default());
        } else {
            self.log.info(format!(
                "resetting {} interrupted metadata job(s) (auto-scrape is off)",
                stale.len()
            ));
            self.library
                .set_metadata_status_batch(&stale, GameMetadataStatus::None);
        }
    }

    fn dispose(&self) {
        let _turn = self.turn.lock();
        self.disposed.store(true, Ordering::SeqCst);
        self.active_players.dispose();
        self.hltb_times.dispose();
        // Jobs that never got through stay 'pending' (dispose runs before the library store is flushed), so the next
        // start's resume pass finishes an import the quit cut off. A game that was 'done' when it was queued (a forced
        // Refresh, the match re-check) has its metadata still: it is 'done' again (a re-checked game's mark,
        // `metadata.rematch`, has the next start run it). Art-only jobs never left 'done'.
        let waiting: Vec<(String, bool)> = {
            let q = self.q.lock();
            q.full_queue
                .iter()
                .filter(|id| !q.full_active.contains(*id))
                .map(|id| (id.clone(), q.jobs.get(id).is_some_and(|job| job.was_done)))
                .collect()
        };
        for (game_id, was_done) in waiting {
            let Some(game) = self.library.get_game(&game_id) else {
                continue;
            };
            if game.metadata_status == GameMetadataStatus::Pending
                && (was_done || is_flagged(&game))
            {
                // Fails only for a game that left the library.
                let _ = self.library.apply_metadata(
                    &game_id,
                    update_status(GameMetadataStatus::Done),
                    ApplyMetadataOptions::default(),
                );
            }
        }
        {
            let mut q = self.q.lock();
            q.cover_queue.clear();
            q.network_queue.clear();
            q.full_queue.clear();
            q.art_pending.clear();
        }
        self.art_progress.dispose();
        {
            let mut q = self.q.lock();
            q.jobs.clear();
            q.forced.clear();
            q.rerun.clear();
            q.results.clear();
            if let Some(timer) = q.progress_timer.take() {
                timer.task.abort();
            }
            if let Some(timer) = q.resume_timer.take() {
                timer.abort();
            }
            if let Some(timer) = q.full_wait_timer.take() {
                timer.abort();
            }
        }
        self.batcher.dispose();
        self.changed.flush();
        self.cover_lane.reset();
    }
}

/// Runs a one-per-run pass now, whether or not anyone awaits it.
fn start_pass(
    pass: impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
) -> MetadataPass {
    let task = spawn_awaited(pass);
    async move {
        task.await
            .unwrap_or_else(|err| Err(err.into()))
            .map_err(Arc::new)
    }
    .boxed()
    .shared()
}

/// The metadata scraping of the library (its contract: types.rs `MetadataService`). Clones are the same service.
#[derive(Clone)]
pub struct MetadataService {
    inner: Arc<Inner>,
}

impl MetadataService {
    /// Queue games for scraping (skips games already done unless force or a seed names them). Returns how many games
    /// were accepted now (a game already queued is not counted again).
    pub fn enqueue(&self, game_ids: &[String], options: Option<EnqueueOptions>) -> usize {
        self.inner.enqueue(game_ids, options.unwrap_or_default())
    }

    /// Candidates of every source that is set up, for the user to choose from. An empty `query`: the game's title.
    pub async fn search(
        &self,
        game_id: &str,
        query: &str,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        self.inner.search(game_id, query).await
    }

    /// Make the candidate the user chose the game's match; the game as it is then.
    pub async fn apply(&self, game_id: &str, candidate: MetadataCandidate) -> anyhow::Result<Game> {
        self.inner.apply(game_id, candidate).await
    }

    /// Refresh live values (Steam current players); cheap and cached.
    pub async fn refresh_live(&self, game_id: &str) -> anyhow::Result<()> {
        self.inner.refresh_live(game_id).await
    }

    /// The Active Players sort is shown: read the counts that are due (active_players.rs).
    pub async fn refresh_active_players(&self) -> anyhow::Result<()> {
        self.inner.active_players.refresh().await;
        Ok(())
    }

    /// The H.L.T.B. sort is shown: look up the times of the games without any (hltb_times.rs).
    pub async fn refresh_hltb_times(&self) -> anyhow::Result<()> {
        self.inner.hltb_times.refresh().await;
        Ok(())
    }

    /// The H.L.T.B. sort is no longer shown: its run stops after the lookup in progress.
    pub fn stop_hltb_times(&self) {
        self.inner.hltb_times.stop();
    }

    /// Look up again, one game at a time, the HowLongToBeat times older versions found or missed. Once per run; it runs
    /// from this call on, awaited or not.
    pub fn backfill_hltb(&self) -> MetadataPass {
        let _turn = self.inner.turn.lock();
        if let Some(pass) = self.inner.q.lock().hltb_backfill.clone() {
            return pass;
        }
        let inner = self.inner.clone();
        let (started, active) = tokio::sync::oneshot::channel::<()>();
        // Resolves when the pass is through (its sender is dropped), however it ended.
        let active: HltbTimesRun = async move {
            let _ = active.await;
        }
        .boxed()
        .shared();
        // After the H.L.T.B. sort's lookups if they run: two passes never interleave their progress.
        // PORT-NOTE: a run of the sort reads `busy` in its own task here, not at once as in JavaScript. So the pass
        // shows as busy only after the wait for that run; else each could wait for the other forever.
        let running = self.inner.hltb_times.running();
        if running.is_none() {
            self.inner.q.lock().hltb_backfill_active = Some(active.clone());
        }
        let pass = start_pass(async move {
            let _started = started;
            if let Some(running) = running {
                running.await;
                inner.q.lock().hltb_backfill_active = Some(active);
            }
            let outcome = catch_panic_async(inner.backfill_hltb())
                .await
                .unwrap_or_else(|panic| Err(panic_error(panic)));
            inner.q.lock().hltb_backfill_active = None;
            outcome
        });
        self.inner.q.lock().hltb_backfill = Some(pass.clone());
        pass
    }

    /// Once per run, and in effect once per library: the ROM games matched before a ROM's console counted whose
    /// recorded match is another game are scraped again. It runs from this call on, awaited or not.
    pub fn recheck_console_matches(&self) -> MetadataPass {
        let _turn = self.inner.turn.lock();
        if let Some(pass) = self.inner.q.lock().console_recheck.clone() {
            return pass;
        }
        let inner = self.inner.clone();
        let pass = start_pass(async move { inner.recheck_console_matches().await });
        self.inner.q.lock().console_recheck = Some(pass.clone());
        pass
    }

    pub fn dispose(&self) {
        self.inner.dispose();
    }
}

/// Call it inside a tokio runtime: the lanes and the resume pass run as tasks.
pub fn create_metadata_service(
    deps: MetadataDeps,
    options: MetadataServiceOptions,
) -> MetadataService {
    let MetadataDeps {
        settings,
        library,
        image_cache,
        events,
        resources_dir,
        log,
        game_database,
    } = deps;
    let scrapers: IndexMap<ScraperId, Arc<dyn Scraper>> = options
        .scrapers
        .unwrap_or_else(|| {
            vec![
                STEAM_STORE_SCRAPER.clone(),
                GOG_SCRAPER.clone(),
                SCREEN_SCRAPER_SCRAPER.clone(),
                IGDB_SCRAPER.clone(),
                THE_GAMES_DB_SCRAPER.clone(),
                STEAM_GRID_DB_SCRAPER.clone(),
            ]
        })
        .into_iter()
        .map(|scraper| (scraper.id(), scraper))
        .collect();
    let given_lookup = options.hltb_lookup;
    let lookup_hltb_outcome: HltbTimesLookup =
        options
            .hltb_lookup_outcome
            .unwrap_or_else(|| match given_lookup.clone() {
                Some(lookup) => Arc::new(move |title, year, consoles| {
                    let times = lookup(title, year, consoles);
                    async move {
                        Ok(HltbTimesOutcome {
                            times: times.await?,
                            failed: false,
                        })
                    }
                    .boxed()
                }),
                None => Arc::new(|title: String, year, consoles: Option<Vec<String>>| {
                    async move {
                        let outcome = hltb_lookup_outcome(&title, year, consoles.as_deref()).await;
                        Ok(HltbTimesOutcome {
                            times: outcome.times,
                            failed: outcome.failed,
                        })
                    }
                    .boxed()
                }),
            });
    let lookup_hltb: HltbLookupFn = given_lookup.unwrap_or_else(|| {
        Arc::new(|title: String, year, consoles: Option<Vec<String>>| {
            async move { Ok(hltb_lookup(&title, year, consoles.as_deref()).await) }.boxed()
        })
    });
    let fetch_current_players: SteamPlayersFn =
        options.steam_current_players.unwrap_or_else(|| {
            Arc::new(|app_id| async move { Ok(steam_current_players(app_id).await) }.boxed())
        });
    let fetch_peak_players: SteamPlayersFn = options.steam_peak_players.unwrap_or_else(|| {
        Arc::new(|app_id| async move { Ok(steam_charts_peak(app_id).await) }.boxed())
    });
    // IGDB / ScreenScraper / TheGamesDB platform ids live in resources/systems/platform-ids.json.
    if !resources_dir.as_os_str().is_empty() {
        configure_platform_ids(&resources_dir);
    }

    let disposed = Arc::new(AtomicBool::new(false));
    let changed = Arc::new_cyclic(|weak| Changed {
        weak: weak.clone(),
        events: events.clone(),
        interval: Duration::from_millis(options.changed_interval_ms.unwrap_or(CHANGED_INTERVAL_MS)),
        disposed: disposed.clone(),
        state: Mutex::default(),
    });
    let batch = options.batch.unwrap_or_default();
    let batcher = Arc::new(create_media_batcher(
        Arc::new(BatchSink {
            library: library.clone(),
            changed: changed.clone(),
        }),
        Some(MediaBatcherOptions {
            interval_ms: batch.interval_ms,
            max_items: batch.max_items,
            on_flush: None,
        }),
    ));
    /// Announces the games a background run of a sort wrote, until the service is disposed.
    fn announce(
        events: &Arc<EventBus>,
        disposed: &Arc<AtomicBool>,
    ) -> Arc<dyn Fn(Vec<String>) + Send + Sync> {
        let (events, disposed) = (events.clone(), disposed.clone());
        Arc::new(move |game_ids| {
            if !disposed.load(Ordering::SeqCst) {
                events.emit(PlayOutEvent::LibraryChanged(LibraryChangedPayload {
                    reason: LibraryChangedReason::Metadata,
                    game_ids: Some(game_ids),
                    moved_to: None,
                }));
            }
        })
    }

    let active_players = create_active_players(ActivePlayersDeps {
        library: library.clone(),
        on_changed: announce(&events, &disposed),
        log: log.clone(),
        fetch_chart: options.steam_charts_players,
        now: None,
        batch_interval_ms: options.active_players_batch_ms,
        max_failures: None,
    });

    let inner = Arc::new_cyclic(|weak: &Weak<Inner>| {
        let hltb_times = create_hltb_times(HltbTimesDeps {
            library: library.clone(),
            enabled: {
                let settings = settings.clone();
                Arc::new(move || settings.get().scrapers.hltb.enabled)
            },
            lookup: lookup_hltb_outcome.clone(),
            paused: options
                .hltb_paused
                .unwrap_or_else(|| Arc::new(|| hltb_paused(None))),
            query_of: Arc::new(|game| HltbTimesQuery {
                title: title_of_game(game),
                year: year_of(game.metadata.release_date.as_deref()),
                consoles: hltb_consoles_of(game),
            }),
            match_rules: HLTB_MATCH_RULES,
            miss_retry_ms: HLTB_MISS_RETRY_MS,
            busy: Some({
                let weak = weak.clone();
                Arc::new(move || {
                    let active = weak.upgrade()?.q.lock().hltb_backfill_active.clone();
                    active.map(|active| active.boxed())
                })
            }),
            on_changed: announce(&events, &disposed),
            on_progress: {
                let (events, disposed) = (events.clone(), disposed.clone());
                Arc::new(move |progress| {
                    if !disposed.load(Ordering::SeqCst) {
                        events.emit(PlayOutEvent::HltbProgress(progress));
                    }
                })
            },
            log: log.clone(),
            now: None,
            batch_interval_ms: options.hltb_times_batch_ms,
            progress_interval_ms: Some(HLTB_PROGRESS_INTERVAL_MS as i64),
            max_failures: None,
        });

        let steam_grid_db: SteamGridDbCover = {
            let weak = weak.clone();
            Arc::new(move |game: Game, settings: Settings| {
                let inner = weak.upgrade();
                async move {
                    let Some(inner) = inner else {
                        return Ok(None);
                    };
                    let sgdb =
                        inner.configured(&[ScraperId::Steamgriddb], &settings, Some(&game.id));
                    let Some(sgdb) = sgdb.first() else {
                        return Ok(None);
                    };
                    // The grid only: the full lane fetches the other kinds later, and only the ones still missing.
                    let cache = inner.results_for(&game.id);
                    Ok(inner
                        .scrape_with(
                            sgdb.as_ref(),
                            &game,
                            &settings,
                            &cache,
                            Some(&[ArtKind::Cover]),
                        )
                        .await)
                }
                .boxed()
            })
        };
        let local_art: Arc<dyn LocalArtLookup> = options.local_art.unwrap_or_else(|| {
            Arc::new(create_local_art_registry(LocalArtRegistryDeps {
                settings: settings.clone(),
                log: log.clone(),
                sources: None,
            }))
        });
        let cover_lane = create_cover_lane(CoverLaneDeps {
            library: library.clone(),
            image_cache: image_cache.clone(),
            settings: settings.clone(),
            local_art,
            direct_sources: options.direct_sources.unwrap_or_else(|| {
                create_direct_art_sources(CreateDirectArtSourcesOptions { log: log.clone() })
            }),
            batcher: batcher.clone(),
            log: log.clone(),
            steam_grid_db: Some(steam_grid_db),
        });

        // 'art:progress' (art_progress.rs): the cover lane's games, then the full lane's art steps.
        let art_progress = create_art_progress(ArtProgressOptions {
            remaining: {
                let weak = weak.clone();
                Arc::new(move |stage| weak.upgrade().map_or(0, |inner| inner.art_remaining(stage)))
            },
            emit: {
                let events = events.clone();
                Arc::new(move |progress| events.emit(PlayOutEvent::ArtProgress(progress)))
            },
            interval_ms: options.art_progress_interval_ms,
            now: None,
        });

        Inner {
            weak: weak.clone(),
            settings,
            library,
            image_cache,
            events,
            log,
            game_database,
            scrapers,
            lookup_hltb,
            lookup_hltb_outcome,
            fetch_current_players,
            fetch_peak_players,
            max_screenshots: options.max_screenshots.unwrap_or(DEFAULT_MAX_SCREENSHOTS),
            full_lane_wait_max: Duration::from_millis(
                options
                    .full_lane_wait_max_ms
                    .unwrap_or(FULL_LANE_WAIT_MAX_MS),
            ),
            changed,
            batcher,
            cover_lane,
            art_progress,
            active_players,
            hltb_times,
            disposed,
            turn: ReentrantMutex::new(()),
            q: Mutex::default(),
            live_refreshed_at: Mutex::default(),
        }
    });

    if options.resume_pending != Some(false) {
        let weak = inner.weak.clone();
        let delay = Duration::from_millis(options.resume_delay_ms.unwrap_or(RESUME_DELAY_MS));
        let timer = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(inner) = weak.upgrade() {
                inner.resume();
            }
        });
        inner.q.lock().resume_timer = Some(timer);
    }

    MetadataService { inner }
}
