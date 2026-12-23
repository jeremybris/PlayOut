// Review scores for the library, in the background: Steam's user reviews first, IGDB's user rating as the backup; for
// ROM games Game Mag Ratings' Final Score (period magazine reviews, gmr.rs) first, then Steam (rare) and IGDB.
//
// Game Mag Ratings (ROM games of the platforms it covers): one public data file, downloaded and indexed only when a
// pass has ROM games to look up (gmr.rs). A GMR score is static like an IGDB one (read again only on Refresh or
// "Refresh all metadata"); a miss is asked again after a month, and IGDB scores the game meanwhile. ROM games read
// before GMR was used (an IGDB score or a miss, no `gmr_at`) get one GMR lookup: a GMR score replaces the IGDB one,
// else it stays.
//
// Steam: the store's IStoreBrowseService/GetItems Web API (no key) answers the review summary of up to 100 apps per
// request, as the store page shows it to an English reader: the English reviews' summary (percent positive, how many
// reviews, Steam's label), else all languages' when Steam has no English one. A whole library's Steam games take a
// few seconds. Games of other stores use the Steam app found for them by the Steam tags or the install-size match. A
// Steam score is taken when Steam shows one (it needs about ten reviews).
//
// IGDB, for the rest (needs the IGDB credentials of Settings > Metadata): its `rating` (users' score, 0-100). A game
// is found by its Steam app (IGDB's external_games links), the IGDB id the metadata scrape recorded (both 400 per
// query), else a title search (one request each; only a close title match from the right year is taken). Every
// IGDB request shares the IGDB scraper's token and its 4 requests / second limiter.
//
// Stored in `metadata.review_score`. A Steam score is read again after a month (people keep reviewing). An IGDB score
// is static: once a game has one it is never read again in the background (not by its age, nor when its Steam app or
// IGDB match changes), only when the user asks: "Refresh all metadata" (every game's) or the game's own Refresh. A
// refresh that finds no score, or cannot reach IGDB, keeps the old one; so does IGDB being off or refusing the login.
// The IGDB scores are also shared with the paired PCs (streaming/review_scores_sync.rs): a game without a score here
// takes another PC's, as static as one read here. A game without a score is looked up again after a month.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataReviewScore, GameMetadataReviewScoreSource, GameMetadataStatus,
    GameMetadataStorageHow, RatingsProgress, RatingsProgressStage, Settings,
};
use regex::Regex;
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::sync::watch;

use super::art_ids::art_ids_of;
use super::gmr::{gmr_eligible, gmr_score_record, match_gmr, GmrSource};
use super::hltb::{normalize_title, strip_edition, title_similarity};
use super::http::{http_json, HttpError, HttpOptions, Limiter, RateLimiter};
use super::igdb::{apicalypse_string, is_igdb_login_rejected, IGDB_SCRAPER};
use super::platform_ids::{platform_id_for, platform_key_for_game, PlatformScraper};
use super::steam_store::describe_error;
use super::types::Scraper as _;
use crate::game_database::files::date_parse_ms;
use crate::logger::Logger;
use crate::main_process::catch_panic_async;
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};
use crate::store::settings_store::SettingsStore;
use crate::util::google_drive::encode_uri_component;
use crate::util::text::js_trim;

pub const STEAM_ITEMS_URL: &str = "https://api.steampowered.com/IStoreBrowseService/GetItems/v1/";
/// Apps per Steam GetItems request.
pub const STEAM_REVIEWS_BATCH: usize = 100;
/// Games per IGDB id / Steam-id query (IGDB returns at most 500 rows; one Steam id can map to two games).
pub const IGDB_RATINGS_BATCH: usize = 400;
/// A Steam score is read again after this long (people keep reviewing); a game without a score is asked again after
/// this long. Never an IGDB score: that one is read again only on Refresh (rating_due).
pub const RATING_REFRESH_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const PAUSE_AFTER_FAILURES_MS: u64 = 15 * 60 * 1000;
const FAILURES_BEFORE_PAUSE: u32 = 3;
/// 'ratings:progress' at most this often (plus the first and last report of a pass).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);
/// A progress line in the log every this many IGDB title searches (about every half minute).
const PROGRESS_LOG_EVERY: usize = 100;
/// IGDB's external_game_source (formerly `category`) for Steam.
const STEAM_SOURCE: i64 = 1;
const SEARCH_LIMIT: usize = 10;
const MIN_SIMILARITY: f64 = 0.6;
const MIN_SCORE: f64 = 0.8;
/// The title is the IGDB name without its subtitle: enough only for a main game with the year bonus (0.1) on top.
const SUBTITLE_SIMILARITY: f64 = 0.75;
/// Main game, remake, remaster, expanded game, port: preferred over DLC, bundles and mods.
const PRIMARY_GAME_TYPES: [i64; 5] = [0, 8, 9, 10, 11];

const IGDB_FIELDS: &str = "id,rating,rating_count,game_type";

/// Steam's store API: a couple of requests a second is plenty (a library is a few dozen).
pub static STEAM_REVIEWS_LIMITER: LazyLock<Arc<RateLimiter>> =
    LazyLock::new(|| Arc::new(RateLimiter::new(2.0, Some(2.0))));

pub type ReviewScoreRecord = GameMetadataReviewScore;
use GameMetadataReviewScoreSource as Source;

/// Steam's review summary of one app. `score` 0: Steam shows no score yet (too few reviews).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SteamReviewSummary {
    pub percent: f64,
    pub count: i64,
    pub score: i64,
    pub label: Option<String>,
}

/// An IGDB game as far as its rating goes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IgdbRatedGame {
    pub id: i64,
    pub name: Option<String>,
    pub rating: Option<f64>,
    pub rating_count: Option<i64>,
    pub first_release_date: Option<i64>,
    pub game_type: Option<i64>,
    /// The names of IGDB's `alternative_names` rows.
    pub alternative_names: Vec<String>,
}

impl IgdbRatedGame {
    /// A row of IGDB's games endpoint; `None` without a numeric id (every reader skipped such a row).
    fn from_value(row: &Value) -> Option<Self> {
        let int = |field: &str| row.get(field).and_then(js_int);
        Some(IgdbRatedGame {
            id: int("id")?,
            name: row.get("name").and_then(Value::as_str).map(str::to_string),
            rating: row.get("rating").and_then(Value::as_f64),
            rating_count: int("rating_count"),
            first_release_date: int("first_release_date"),
            game_type: int("game_type"),
            alternative_names: row
                .get("alternative_names")
                .and_then(Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .filter_map(|a| a.get("name")?.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    fn primary(&self) -> bool {
        self.game_type
            .is_none_or(|game_type| PRIMARY_GAME_TYPES.contains(&game_type))
    }
}

/// A row of IGDB's external_games endpoint: one store link of one game.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgdbExternalLink {
    pub uid: Option<String>,
    pub game: Option<i64>,
}

impl IgdbExternalLink {
    fn from_value(row: &Value) -> Self {
        IgdbExternalLink {
            uid: match row.get("uid") {
                Some(Value::String(uid)) => Some(uid.clone()),
                Some(Value::Number(uid)) => Some(uid.to_string()),
                _ => None,
            },
            game: row.get("game").and_then(js_int),
        }
    }
}

/// A JSON number that is a whole one.
fn js_int(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0)
            .map(|f| f as i64)
    })
}

/// `Math.round`.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// `new Date(ms).toISOString()`.
fn iso_of(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_time(iso: Option<&str>) -> Option<i64> {
    iso.and_then(date_parse_ms)
}

/// IGDB (or Twitch, for the token) refused the credentials: wrong or revoked client id / secret.
fn is_auth_error(err: &anyhow::Error) -> bool {
    if is_igdb_login_rejected(err) {
        return true;
    }
    err.downcast_ref::<HttpError>().is_some_and(|http| {
        http.status == 401
            || http.status == 403
            || http
                .message
                .to_lowercase()
                .contains("invalid client id or secret")
    })
}

fn title_of(game: &Game) -> &str {
    game.user
        .title_override
        .as_deref()
        .map(js_trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(&game.title)
}

fn year_of(release_date: Option<&str>) -> Option<i64> {
    let year = release_date?.get(..4)?;
    year.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| year.parse().ok())?
}

fn year_of_unix(seconds: Option<i64>) -> Option<i64> {
    let seconds = seconds.filter(|s| *s > 0)?;
    DateTime::<Utc>::from_timestamp(seconds, 0).map(|at| i64::from(at.year()))
}

/// The IGDB id the metadata scrape matched, if any.
fn scraped_igdb_id(game: &Game) -> Option<i64> {
    let raw = game.metadata.sources.as_ref()?.get("igdb")?;
    (!raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit())).then(|| raw.parse().ok())?
}

fn has_user_score(game: &Game) -> bool {
    game.user
        .metadata_edits
        .as_ref()
        .is_some_and(|edits| edits.review_score.is_some())
}

/// The Steam app of a game: its own (Steam games, store links), else the one the Steam tags or the install-size
/// lookup matched for another store's game.
pub fn steam_app_for(game: &Game) -> Option<i64> {
    let positive = |id: &i64| *id > 0;
    if let Some(own) = art_ids_of(game).steam_app_id {
        return Some(own);
    }
    let tags = game.metadata.steam_tags.as_ref().and_then(|t| t.app_id);
    if let Some(app) = tags.filter(positive) {
        return Some(app);
    }
    let storage = game.metadata.storage.as_ref()?;
    if storage.how != Some(GameMetadataStorageHow::SteamMatch) {
        return None;
    }
    storage.steam_app_id.filter(positive)
}

/// What a game's score is looked up by: its Steam app and the IGDB game its metadata was matched to, else its title;
/// and whether IGDB could be asked. Stored with the score (`via`), so a game matched to another Steam app or IGDB
/// game, retitled, or missed while IGDB was not set up, is read again.
pub fn rating_lookup_key(game: &Game, igdb_on: bool) -> String {
    let steam = steam_app_for(game);
    let scraped = scraped_igdb_id(game);
    let text = |id: Option<i64>| id.map(|id| id.to_string()).unwrap_or_default();
    let key = if steam.is_some() || scraped.is_some_and(|id| id != 0) {
        format!("steam:{}|igdb:{}", text(steam), text(scraped))
    } else {
        format!("title:{}", title_of(game))
    };
    if igdb_on {
        key
    } else {
        format!("{key}|no-igdb")
    }
}

/// The IGDB game a lookup key was made with (the metadata scrape's match), if any.
fn via_igdb_id(via: Option<&str>) -> Option<i64> {
    static VIA: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^steam:[0-9]*\|igdb:([0-9]+)(?:\||$)").expect("static regex")
    });
    VIA.captures(via?)?[1].parse().ok()
}

/// Whether a game's IGDB score is of another IGDB game than the one the game is matched to now: the user picked
/// another match (the game page's Fix match), or a wrong match was dropped. Such a score is wrong, not merely old: it
/// is read again (and not kept when the new game has none). A score found without a match (by title or Steam app) is
/// the game's own until a match names another IGDB game.
pub fn igdb_score_of_other_game(game: &Game, record: &ReviewScoreRecord) -> bool {
    if record.source != Some(Source::Igdb) || record.score.is_none() {
        return false;
    }
    let current = scraped_igdb_id(game);
    let keyed = via_igdb_id(record.via.as_deref());
    // Read with today's match: its own.
    if keyed.is_some() && keyed == current {
        return false;
    }
    if current.is_some() {
        return if record.igdb_id.is_some() {
            record.igdb_id != current
        } else {
            keyed.is_some()
        };
    }
    // The match it was read with is gone.
    keyed.is_some() && (record.igdb_id.is_none() || record.igdb_id == keyed)
}

/// When a record was last read (its score's or its miss's time), in milliseconds; 0 when unknown.
fn read_at(record: &ReviewScoreRecord) -> i64 {
    parse_time(record.updated_at.as_deref().or(record.missed_at.as_deref())).unwrap_or(0)
}

/// Whether a Refresh asked for a record to be read again and it was not read since: the game's own Refresh
/// (`refresh_at`, an IGDB score or a miss), or "Refresh all metadata" (`refresh_all_at`, every IGDB score; default 0).
pub fn refresh_asked(record: &ReviewScoreRecord, refresh_all_at: impl Into<Option<i64>>) -> bool {
    let at = read_at(record);
    if parse_time(record.refresh_at.as_deref()).is_some_and(|asked| asked > at) {
        return true;
    }
    matches!(record.source, Some(Source::Igdb | Source::Gmr))
        && record.score.is_some()
        && refresh_all_at.into().unwrap_or(0) > at
}

/// Whether a ROM game may be looked up yet: its metadata scrape is over, or it gave a release year already (which of
/// several same-titled GMR rows is the game). Until then neither GMR nor IGDB is asked (IGDB's score would only be
/// replaced by GMR's a minute later).
pub fn gmr_ready(game: &Game) -> bool {
    game.metadata_status != GameMetadataStatus::Pending
        || year_of(game.metadata.release_date.as_deref()).is_some()
}

/// Whether Game Mag Ratings should be asked for a game now: a ROM game of a GMR platform never asked (also one scored
/// by IGDB before: one lookup), a Refresh or "Refresh all metadata" since it was asked (once its scrape is over), or a
/// GMR miss a month old (no score, or IGDB's score meanwhile). A GMR score is static, and so is an IGDB score whose one
/// lookup (it was scored before GMR was used) missed (`gmr_once`). The user's own score is never looked up.
pub fn gmr_due(game: &Game, now: i64, refresh_all_at: impl Into<Option<i64>>) -> bool {
    if !gmr_eligible(game) || has_user_score(game) {
        return false;
    }
    let Some(record) = &game.metadata.review_score else {
        return gmr_ready(game);
    };
    let Some(at) = parse_time(record.gmr_at.as_deref()) else {
        return gmr_ready(game);
    };
    let settled = game.metadata_status != GameMetadataStatus::Pending;
    if parse_time(record.refresh_at.as_deref()).is_some_and(|asked| asked > at) {
        return settled;
    }
    if record.score.is_some()
        && matches!(record.source, Some(Source::Gmr | Source::Igdb))
        && refresh_all_at.into().unwrap_or(0) > at
    {
        return settled;
    }
    // A miss, or an IGDB score GMR had none for (a game GMR may add later), is asked again after a month; not the one
    // lookup of an IGDB score from before GMR was used (gmr_once), nor a GMR score.
    if record.score.is_none()
        || (record.source == Some(Source::Igdb) && record.gmr_once != Some(true))
    {
        return now - at >= RATING_REFRESH_MS;
    }
    false
}

/// Whether a game's score should be read now: never read; a Steam score or a miss read a month ago, or looked up by
/// another key since; any score a Refresh asked for again. An IGDB score is static: only a Refresh makes it due, and
/// only once the refresh's own scrape is over (so its new match is the one asked) and while IGDB can be asked (a
/// refresh asked meanwhile waits for it). Games still waiting in the metadata queue are read too (a refresh can keep
/// most of a library waiting for hours); a scrape that matches a game without an IGDB score to IGDB changes its key, so
/// it is read again by that match. `refresh_all_at`: when "Refresh all metadata" was last pressed (ms, 0 never).
pub fn rating_due(
    game: &Game,
    now: i64,
    igdb_on: bool,
    refresh_all_at: impl Into<Option<i64>>,
) -> bool {
    let refresh_all_at = refresh_all_at.into();
    // The user's own score (the game page's Edit sheet) is what the game shows: nothing to read for it.
    if title_of(game).is_empty() || has_user_score(game) {
        return false;
    }
    let record = game.metadata.review_score.as_ref();
    // A fresh ROM game waits for its release year (GMR first, gmr_due), so IGDB is not searched for nothing meanwhile.
    let gmr_asked = record
        .and_then(|r| r.gmr_at.as_deref())
        .is_some_and(|at| !at.is_empty());
    if !gmr_asked && gmr_eligible(game) && !gmr_ready(game) {
        return false;
    }
    let Some(record) = record else { return true };
    let settled = game.metadata_status != GameMetadataStatus::Pending;
    // A GMR score is as static as an IGDB one (gmr_due reads it again on Refresh); a Refresh asks IGDB too (when GMR no
    // longer has it), keeping the GMR score when IGDB has none.
    if record.source == Some(Source::Gmr) && record.score.is_some() {
        return igdb_on && settled && refresh_asked(record, refresh_all_at);
    }
    // An IGDB score stays as it is: neither its age nor a new Steam app or IGDB match reads it again, only a Refresh,
    // and never while IGDB cannot be asked (not set up, or the login refused): it is kept meanwhile.
    if record.source == Some(Source::Igdb) && record.score.is_some() {
        return igdb_on
            && settled
            && (refresh_asked(record, refresh_all_at) || igdb_score_of_other_game(game, record));
    }
    if settled && refresh_asked(record, refresh_all_at) {
        return true;
    }
    // A Steam score does not depend on IGDB: only a miss is read again when IGDB is set up.
    let key = rating_lookup_key(game, record.source == Some(Source::Steam) || igdb_on);
    if record.via.as_deref() != Some(key.as_str()) {
        return true;
    }
    parse_time(record.missed_at.as_deref().or(record.updated_at.as_deref()))
        .is_none_or(|at| now - at >= RATING_REFRESH_MS)
}

/// The record of a Steam score.
pub fn steam_score_record(
    app_id: i64,
    summary: &SteamReviewSummary,
    now_iso: &str,
    via: &str,
) -> ReviewScoreRecord {
    ReviewScoreRecord {
        source: Some(Source::Steam),
        score: Some(js_round(summary.percent).clamp(0.0, 100.0)),
        count: Some(summary.count),
        label: summary.label.clone().filter(|label| !label.is_empty()),
        steam_app_id: Some(app_id),
        via: Some(via.to_string()),
        updated_at: Some(now_iso.to_string()),
        ..Default::default()
    }
}

/// The record of an IGDB rating, or a miss (no Steam score, and no IGDB game or rating either).
pub fn igdb_score_record(
    game: Option<&IgdbRatedGame>,
    now_iso: &str,
    via: &str,
    steam_app_id: Option<i64>,
) -> ReviewScoreRecord {
    let miss = ReviewScoreRecord {
        igdb_id: game.map(|game| game.id),
        steam_app_id: steam_app_id.filter(|id| *id != 0),
        via: Some(via.to_string()),
        missed_at: Some(now_iso.to_string()),
        ..Default::default()
    };
    let Some(game) = game else { return miss };
    let rating = game.rating.filter(|r| r.is_finite() && *r > 0.0);
    match rating {
        Some(rating) if game.rating_count.is_none_or(|count| count > 0) => ReviewScoreRecord {
            source: Some(Source::Igdb),
            score: Some(js_round(rating).min(100.0)),
            count: game.rating_count,
            missed_at: None,
            updated_at: Some(now_iso.to_string()),
            ..miss
        },
        _ => miss,
    }
}

/// Whether a game may take another PC's IGDB score: no score of its own (none read, or a miss) and none the user set.
pub fn accepts_synced_igdb_score(game: &Game) -> bool {
    !has_user_score(game)
        && game
            .metadata
            .review_score
            .as_ref()
            .is_none_or(|record| record.score.is_none())
}

/// An IGDB score another PC read, as far as a record here needs it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncedIgdbEntry {
    pub score: f64,
    pub count: Option<i64>,
    pub igdb_id: Option<i64>,
    /// When the other PC read it (ms).
    pub at: i64,
}

/// One of [`fill_synced_igdb_scores`]' fills: a game here and the score it takes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncedIgdbFill {
    pub game_id: String,
    pub entry: SyncedIgdbEntry,
}

/// The record of an IGDB score another PC read (streaming/review_scores_sync.rs), for this PC's copy of the game: keyed
/// by this PC's own lookup key and dated when this PC took it (`now`), not when the other PC read it: a "Refresh all
/// metadata" pressed here before covers the scores this PC had then, so an old score taken afterwards is not read
/// again for it. It is as static as one read here.
pub fn synced_igdb_record(game: &Game, entry: &SyncedIgdbEntry, now: i64) -> ReviewScoreRecord {
    ReviewScoreRecord {
        source: Some(Source::Igdb),
        score: Some(js_round(entry.score).clamp(0.0, 100.0)),
        count: entry.count,
        igdb_id: entry.igdb_id,
        steam_app_id: steam_app_for(game),
        via: Some(rating_lookup_key(game, true)),
        updated_at: Some(iso_of(now)),
        ..Default::default()
    }
}

/// `applyMetadata`'s options, as the review scores pass them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReviewScoresApplyOptions {
    pub overwrite: Option<bool>,
    pub quiet: Option<bool>,
}

/// The part of the library the review scores use (`ReviewScoresDeps.library`).
pub trait ReviewScoresLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    /// Only the metadata fields to write are set.
    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: ReviewScoresApplyOptions);
}

impl ReviewScoresLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: ReviewScoresApplyOptions) {
        // The result (the game as written) is not used; a game that left the library meanwhile has nothing to write to.
        let _ = LibraryService::apply_metadata(
            self,
            id,
            ApplyMetadataUpdate {
                metadata: Some(metadata),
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

impl<T: ReviewScoresLibrary + ?Sized> ReviewScoresLibrary for Arc<T> {
    fn games(&self) -> Vec<Game> {
        (**self).games()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        (**self).get_game(id)
    }

    fn apply_metadata(&self, id: &str, metadata: GameMetadata, options: ReviewScoresApplyOptions) {
        (**self).apply_metadata(id, metadata, options)
    }
}

/// `library.applyMetadata(id, { metadata: { reviewScore } }, { overwrite: true, quiet })`.
fn apply_record(
    library: &(impl ReviewScoresLibrary + ?Sized),
    id: &str,
    record: ReviewScoreRecord,
    quiet: bool,
) {
    library.apply_metadata(
        id,
        GameMetadata {
            review_score: Some(record),
            ..Default::default()
        },
        ReviewScoresApplyOptions {
            overwrite: Some(true),
            quiet: Some(quiet),
        },
    );
}

/// Fill this PC's games with other PCs' IGDB scores (each only when it still takes one: accepts_synced_igdb_score, as
/// it is now). Written without `library:changed`; returns the games filled (the caller says it once).
pub fn fill_synced_igdb_scores(
    library: &(impl ReviewScoresLibrary + ?Sized),
    fills: impl AsRef<[SyncedIgdbFill]>,
    now: i64,
) -> Vec<String> {
    let mut done: Vec<String> = Vec::new();
    for SyncedIgdbFill { game_id, entry } in fills.as_ref() {
        let Some(game) = library.get_game(game_id) else {
            continue;
        };
        if !accepts_synced_igdb_score(&game) || done.contains(game_id) {
            continue;
        }
        apply_record(
            library,
            game_id,
            synced_igdb_record(&game, entry, now),
            true,
        );
        done.push(game_id.clone());
    }
    done
}

/// The GetItems request for Steam apps' review summaries.
pub fn steam_items_url(app_ids: &[i64]) -> String {
    let ids: Vec<Value> = app_ids.iter().map(|id| json!({ "appid": id })).collect();
    let input = json!({
        "ids": ids,
        "context": { "language": "english", "country_code": "US" },
        "data_request": { "include_reviews": true }
    });
    format!(
        "{STEAM_ITEMS_URL}?input_json={}",
        encode_uri_component(&input.to_string())
    )
}

/// App id -> review summary, from a GetItems answer: the English reviews' (`summary_language_specific`, the request
/// asks in English), which is what the store page shows first to an English reader; all languages'
/// (`summary_filtered`) when Steam has no English summary. The two can differ a lot (a game review-bombed in one
/// language), and the store page is what players compare with.
pub fn parse_steam_items(answer: &Value) -> HashMap<i64, SteamReviewSummary> {
    let mut out = HashMap::new();
    let items = answer
        .pointer("/response/store_items")
        .and_then(Value::as_array);
    for item in items.into_iter().flatten() {
        let app_id = [item.get("appid"), item.get("id")]
            .into_iter()
            .flatten()
            .find(|id| !id.is_null())
            .and_then(js_int);
        let review_count =
            |summary: &Value| summary.get("review_count").and_then(js_int).unwrap_or(0);
        let summary = item
            .pointer("/reviews/summary_language_specific")
            .filter(|english| review_count(english) > 0)
            .or_else(|| item.pointer("/reviews/summary_filtered"));
        let (Some(app_id), Some(s)) = (app_id, summary) else {
            continue;
        };
        if item.get("success").and_then(js_int) != Some(1) {
            continue;
        }
        let count = review_count(s);
        let Some(percent) = s.get("percent_positive").and_then(Value::as_f64) else {
            continue;
        };
        if count <= 0 {
            continue;
        }
        out.insert(
            app_id,
            SteamReviewSummary {
                percent,
                count,
                score: s.get("review_score").and_then(js_int).unwrap_or(0),
                label: s
                    .get("review_score_label")
                    .and_then(Value::as_str)
                    .filter(|label| !label.is_empty())
                    .map(str::to_string),
            },
        );
    }
    out
}

/// Steam's review summaries of up to STEAM_REVIEWS_BATCH apps.
async fn fetch_steam_reviews(
    app_ids: Vec<i64>,
) -> anyhow::Result<HashMap<i64, SteamReviewSummary>> {
    let answer = http_json::<Value>(
        &steam_items_url(&app_ids),
        None,
        HttpOptions {
            limiter: Some(Arc::clone(&*STEAM_REVIEWS_LIMITER) as Arc<dyn Limiter>),
            ..Default::default()
        },
    )
    .await?;
    Ok(parse_steam_items(&answer))
}

/// The game a Steam app stands for when IGDB links it to several (the main game and an edition or bundle): a main
/// game first, then one with a rating, then the most ratings.
pub fn best_of_linked(games: &[IgdbRatedGame]) -> Option<&IgdbRatedGame> {
    games.iter().min_by_key(|g| {
        (
            !g.primary(),
            !g.rating.is_some_and(|rating| rating > 0.0),
            -g.rating_count.unwrap_or(0),
            g.id,
        )
    })
}

/// The search result that is the game: its name or an alternative name close to the title (editions ignored), the
/// release year within one (a store copy years later is likely a port, a small doubt; IGDB's game years later is
/// likely a remake, a large one), main games before DLC and bundles. `None` when nothing is convincing.
///
/// A title that is the IGDB name without its subtitle ("Mercenaries" for "Mercenaries: Playground of Destruction",
/// the ROM's or the box's short name) counts as close only for a main game (never a DLC or a bundle) and only together
/// with a release year within one of IGDB's (regions release a year apart): SUBTITLE_SIMILARITY alone is below
/// MIN_SCORE, so "Doom" never becomes "Doom: The Dark Ages".
pub fn pick_igdb_match<'a>(
    title: &str,
    year: Option<i64>,
    games: &'a [IgdbRatedGame],
) -> Option<&'a IgdbRatedGame> {
    static SUBTITLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(":| - | – ").expect("static regex"));
    let wanted = normalize_title(title);
    if wanted.is_empty() {
        return None;
    }
    let wanted_base = strip_edition(&wanted);
    let mut best: Option<(&IgdbRatedGame, f64)> = None;
    for game in games {
        let Some(game_name) = &game.name else {
            continue;
        };
        let raw: Vec<&str> = std::iter::once(game_name)
            .chain(&game.alternative_names)
            .map(String::as_str)
            .collect();
        let mut similarity: f64 = 0.0;
        // Only for a main game: a DLC or a bundle named "<title>: <subtitle>" is never the game of that title.
        let primary = game.primary();
        if primary {
            for name in &raw {
                let main = SUBTITLE.split(name).next().unwrap_or("");
                if !main.is_empty() && main != *name && normalize_title(main) == wanted {
                    similarity = similarity.max(SUBTITLE_SIMILARITY);
                }
            }
        }
        for name in raw.iter().map(|name| normalize_title(name)) {
            if name.is_empty() {
                continue;
            }
            similarity = similarity
                .max(title_similarity(&wanted, &name))
                .max(title_similarity(&wanted_base, &strip_edition(&name)) - 0.01);
        }
        if similarity < MIN_SIMILARITY {
            continue;
        }
        let mut score = similarity;
        let igdb_year = year_of_unix(game.first_release_date);
        if let (Some(year), Some(igdb_year)) = (year.filter(|y| *y != 0), igdb_year) {
            let gap = year - igdb_year;
            score += if gap.abs() <= 1 {
                0.1
            } else if gap > 1 {
                -0.05
            } else {
                -0.15
            };
        }
        if !primary {
            score -= 0.05;
        }
        if score >= MIN_SCORE - 1e-9 && best.is_none_or(|(_, top)| score > top) {
            best = Some((game, score));
        }
    }
    best.map(|(game, _)| game)
}

fn join<T: ToString>(items: &[T]) -> String {
    items.iter().map(T::to_string).collect::<Vec<_>>().join(",")
}

/// The Apicalypse query for IGDB games by id.
pub fn by_id_query(ids: &[i64]) -> String {
    format!(
        "fields {IGDB_FIELDS}; where id = ({}); limit 500;",
        join(ids)
    )
}

/// The Apicalypse query for the Steam links of Steam app ids (IGDB's external_games endpoint: one row per link, so
/// the uid and the store are checked on the same link).
pub fn steam_links_query(app_ids: &[i64]) -> String {
    let uids: Vec<String> = app_ids.iter().map(|id| format!("\"{id}\"")).collect();
    format!(
        "fields uid,game; where uid = ({}) & external_game_source = {STEAM_SOURCE}; limit 500;",
        join(&uids)
    )
}

/// `Number.parseInt(text, 10)`, as far as a store id goes.
fn parse_int(text: &str) -> Option<i64> {
    let text = js_trim(text);
    let digits = text.strip_prefix('+').unwrap_or(text);
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse().ok()
}

/// Steam app id -> the IGDB games linked to it, from a steam_links_query answer.
pub fn links_by_app(rows: &[IgdbExternalLink]) -> IndexMap<i64, Vec<i64>> {
    let mut out: IndexMap<i64, Vec<i64>> = IndexMap::new();
    for row in rows {
        let app_id = row.uid.as_deref().and_then(parse_int).filter(|id| *id > 0);
        let (Some(app_id), Some(game)) = (app_id, row.game) else {
            continue;
        };
        let list = out.entry(app_id).or_default();
        if !list.contains(&game) {
            list.push(game);
        }
    }
    out
}

/// The settings as the review scores read them (TS `{ get(): Settings }`): the settings store, or a test's own.
pub trait ReviewScoresSettings: Send + Sync {
    fn get(&self) -> Settings;
}

impl ReviewScoresSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }
}

/// Steam's review summaries of a batch of apps.
pub type SteamReviewsFn = Arc<
    dyn Fn(Vec<i64>) -> BoxFuture<'static, anyhow::Result<HashMap<i64, SteamReviewSummary>>>
        + Send
        + Sync,
>;
/// `query(settings, endpoint, body)`: one Apicalypse query, its JSON answer.
pub type IgdbQueryFn = Arc<
    dyn Fn(Settings, String, String) -> BoxFuture<'static, anyhow::Result<Value>> + Send + Sync,
>;
pub type SettingsCheck = Arc<dyn Fn(&Settings) -> bool + Send + Sync>;

pub struct ReviewScoresDeps {
    pub library: Arc<dyn ReviewScoresLibrary>,
    pub settings: Arc<dyn ReviewScoresSettings>,
    pub log: Logger,
    /// The pass's progress, for the bottom bar ('ratings:progress'); total 0 when no pass runs.
    pub on_progress: Option<Arc<dyn Fn(RatingsProgress) + Send + Sync>>,
    /// Tests.
    pub steam_reviews: Option<SteamReviewsFn>,
    pub query: Option<IgdbQueryFn>,
    pub is_configured: Option<SettingsCheck>,
    /// Whether Twitch refused these credentials (igdb_login.rs): IGDB is then off without a request.
    pub login_rejected: Option<SettingsCheck>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub sleep: Option<Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>>,
    /// Where "Refresh all metadata"'s time is kept (userData/review-scores.json), so every IGDB score it asked for is
    /// still read after a restart. Absent: in memory only (tests).
    pub state_file: Option<PathBuf>,
    /// Game Mag Ratings' data (gmr.rs), for ROM games' Final Score. Absent: never read (as a failed download: ROM games
    /// go to IGDB unmarked, and those only due for GMR wait).
    pub gmr: Option<Arc<dyn GmrSource>>,
}

/// The IGDB credentials as one string: a change means a new pass (and lifts a refusal).
pub fn igdb_credentials_key(settings: &Settings) -> String {
    let igdb = &settings.scrapers.igdb;
    format!(
        "{}\n{}",
        js_trim(&igdb.client_id),
        js_trim(&igdb.client_secret)
    )
}

/// Why part of a pass ended early (the TS threw these).
enum Halt {
    /// The pass ends: disposed, IGDB off or refusing, or a service that keeps failing.
    Stop,
    /// IGDB could not read a query (HTTP 400 that is not about the credentials): asking again will not help.
    BadQuery(String),
    /// Steam's store API kept failing, or refused the request: the pass goes on with IGDB.
    SteamDown(String),
    Other(anyhow::Error),
}

#[derive(Default)]
struct State {
    running: bool,
    again: bool,
    disposed: bool,
    /// The credentials IGDB refused: IGDB is not asked until they change.
    refused: Option<String>,
    /// The (incomplete) credentials the "IGDB backup is off" line was logged for.
    noted_unconfigured: Option<String>,
    /// When "Refresh all metadata" was last pressed (ms; 0 never): every IGDB score read before is read again.
    refresh_all_at: i64,
}

struct Inner {
    library: Arc<dyn ReviewScoresLibrary>,
    settings: Arc<dyn ReviewScoresSettings>,
    log: Logger,
    on_progress: Option<Arc<dyn Fn(RatingsProgress) + Send + Sync>>,
    steam_reviews: SteamReviewsFn,
    query: IgdbQueryFn,
    is_configured: SettingsCheck,
    login_rejected: SettingsCheck,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    sleep: Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>,
    state_file: Option<PathBuf>,
    gmr: Option<Arc<dyn GmrSource>>,
    state: Mutex<State>,
    /// Whether a pass runs, for `idle` (follows `State::running`).
    running: watch::Sender<bool>,
    /// The runtime the service was made in: a kick can come from a thread outside it.
    runtime: Option<Handle>,
}

pub struct ReviewScoresService {
    inner: Arc<Inner>,
}

pub fn create_review_scores(deps: ReviewScoresDeps) -> ReviewScoresService {
    let refresh_all_at = deps
        .state_file
        .as_ref()
        .and_then(|file| {
            // None saved yet (never pressed), or unreadable: no refresh pending.
            let saved: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
            date_parse_ms(saved.get("igdbRefreshAllAt")?.as_str()?)
        })
        .filter(|at| *at > 0)
        .unwrap_or(0);
    let inner = Inner {
        library: deps.library,
        settings: deps.settings,
        log: deps.log,
        on_progress: deps.on_progress,
        steam_reviews: deps
            .steam_reviews
            .unwrap_or_else(|| Arc::new(|app_ids| fetch_steam_reviews(app_ids).boxed())),
        query: deps.query.unwrap_or_else(|| {
            Arc::new(|settings, endpoint, body| {
                async move {
                    let answer: Value = IGDB_SCRAPER.query(&settings, &endpoint, &body).await?;
                    Ok(answer)
                }
                .boxed()
            })
        }),
        is_configured: deps
            .is_configured
            .unwrap_or_else(|| Arc::new(|settings| IGDB_SCRAPER.is_configured(settings))),
        login_rejected: deps
            .login_rejected
            .unwrap_or_else(|| Arc::new(|settings| IGDB_SCRAPER.login_rejected(settings))),
        now: deps
            .now
            .unwrap_or_else(|| Arc::new(|| Utc::now().timestamp_millis())),
        sleep: deps.sleep.unwrap_or_else(|| {
            Arc::new(|ms| tokio::time::sleep(Duration::from_millis(ms)).boxed())
        }),
        state_file: deps.state_file,
        gmr: deps.gmr,
        state: Mutex::new(State {
            refresh_all_at,
            ..Default::default()
        }),
        running: watch::Sender::new(false),
        runtime: Handle::try_current().ok(),
    };
    ReviewScoresService {
        inner: Arc::new(inner),
    }
}

impl ReviewScoresService {
    /// Read the score of every game that is due; a call while a pass runs makes it look again when it ends.
    pub fn kick(&self) {
        self.inner.kick();
    }

    /// The IGDB credentials work again (a token, or Settings' check): a refusal noted by this service is lifted and
    /// the games without a score are read (one pass; the same as after a credentials change).
    pub fn igdb_accepted(&self) {
        {
            let mut state = self.inner.state.lock();
            if state.disposed {
                return;
            }
            state.refused = None;
        }
        self.inner.kick();
    }

    /// The user's Refresh: the IGDB and Game Mag Ratings review scores (and the misses) of these games are read again,
    /// or every game's for "Refresh all metadata" (`None`), each once its refresh's scrape is over (IGDB: while it can
    /// be asked). Steam scores keep their monthly re-read.
    pub fn refresh_igdb(&self, game_ids: Option<&[String]>) {
        let inner = &self.inner;
        if inner.disposed() {
            return;
        }
        let at = (inner.now)();
        match game_ids {
            None => {
                inner.state.lock().refresh_all_at = at;
                inner.save_state(at);
            }
            Some(game_ids) => {
                let stamp = iso_of(at);
                for id in game_ids {
                    let record = inner
                        .library
                        .get_game(id)
                        .and_then(|g| g.metadata.review_score);
                    // A Steam score keeps its monthly re-read; a game never read is read anyway.
                    let Some(record) = record else { continue };
                    if record.source == Some(Source::Steam) && record.score.is_some() {
                        continue;
                    }
                    inner.ask_refresh(id, record, &stamp);
                }
            }
        }
        inner.kick();
    }

    /// "Refresh missing": every game without a review score (its last lookup a miss) is looked up again now, not a
    /// month later; games never read are read anyway. Games with a score, and the user's own scores, are left as they
    /// are.
    pub fn refresh_missing(&self) {
        let inner = &self.inner;
        if inner.disposed() {
            return;
        }
        let stamp = iso_of((inner.now)());
        let mut asked = 0;
        for game in inner.library.games() {
            // Never read: read anyway. A score, or the user's own: kept as it is.
            if has_user_score(&game) {
                continue;
            }
            let Some(record) = game.metadata.review_score.filter(|r| r.score.is_none()) else {
                continue;
            };
            inner.ask_refresh(&game.id, record, &stamp);
            asked += 1;
        }
        if asked > 0 {
            inner.log.info(format!(
                "review scores: {asked} game(s) without a score looked up again (refresh missing)"
            ));
        }
        inner.kick();
    }

    /// Resolves once no pass is running (tests).
    pub async fn idle(&self) {
        // The sender lives in `inner`, so the wait cannot fail.
        let _ = self.inner.running.subscribe().wait_for(|r| !*r).await;
    }

    /// Let the Game Mag Ratings index go now (the window is parked).
    pub fn trim(&self) {
        if let Some(gmr) = &self.inner.gmr {
            gmr.trim();
        }
    }

    pub fn dispose(&self) {
        self.inner.state.lock().disposed = true;
        if let Some(gmr) = &self.inner.gmr {
            gmr.dispose();
        }
    }
}

impl Inner {
    fn disposed(&self) -> bool {
        self.state.lock().disposed
    }

    fn now_iso(&self) -> String {
        iso_of((self.now)())
    }

    fn ask_refresh(&self, id: &str, record: ReviewScoreRecord, stamp: &str) {
        let record = ReviewScoreRecord {
            refresh_at: Some(stamp.to_string()),
            ..record
        };
        apply_record(&*self.library, id, record, true);
    }

    fn save_state(&self, refresh_all_at: i64) {
        let Some(file) = &self.state_file else { return };
        let write = || -> std::io::Result<()> {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut tmp = file.as_os_str().to_os_string();
            tmp.push(".tmp");
            let text = json!({ "igdbRefreshAllAt": iso_of(refresh_all_at) }).to_string();
            std::fs::write(&tmp, text)?;
            std::fs::rename(&tmp, file)
        };
        if let Err(err) = write() {
            self.log
                .warn_with("saving the review scores state failed", err);
        }
    }

    fn kick(self: &Arc<Self>) {
        {
            let mut state = self.state.lock();
            if state.disposed {
                return;
            }
            if state.running {
                state.again = true;
                return;
            }
            state.running = true;
            state.again = false;
            self.running.send_replace(true);
        }
        let Some(runtime) = Handle::try_current().ok().or_else(|| self.runtime.clone()) else {
            self.log.error("review scores: no runtime to read them in");
            self.state.lock().running = false;
            self.running.send_replace(false);
            return;
        };
        let inner = Arc::clone(self);
        runtime.spawn(async move {
            loop {
                match catch_panic_async(inner.pass()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => inner
                        .log
                        .error_with("review scores pass failed", format!("{err:#}")),
                    Err(_) => inner.log.error("review scores pass failed (panic)"),
                }
                let mut state = inner.state.lock();
                if state.again && !state.disposed {
                    state.again = false;
                    continue;
                }
                state.running = false;
                inner.running.send_replace(false);
                break;
            }
        });
    }

    async fn pass(&self) -> anyhow::Result<()> {
        if self.disposed() {
            return Ok(());
        }
        let current = self.settings.get();
        let key = igdb_credentials_key(&current);
        let configured = (self.is_configured)(&current);
        let rejected = (self.login_rejected)(&current);
        let (igdb_on, refresh_all_at, note) = {
            let mut state = self.state.lock();
            let note = !configured && state.noted_unconfigured.as_ref() != Some(&key);
            if note {
                state.noted_unconfigured = Some(key.clone());
            }
            let igdb_on = configured && state.refused.as_ref() != Some(&key) && !rejected;
            (igdb_on, state.refresh_all_at, note)
        };
        if note {
            // Said once per credential state: games without a Steam score get none until IGDB is set up.
            self.log.info(
                "IGDB review scores (the backup for games without a Steam score) are off: Settings > Metadata > IGDB needs both the client ID and the client secret",
            );
        }
        // Installed games first: those are the ones being looked at. Due for Steam / IGDB (rating_due), for Game Mag
        // Ratings (gmr_due), or both.
        let now0 = (self.now)();
        let mut igdb_due = HashSet::new();
        let mut gmr_wanted = HashSet::new();
        let mut due = self.library.games();
        due.retain(|g| {
            let for_igdb = rating_due(g, now0, igdb_on, refresh_all_at);
            let for_gmr = gmr_due(g, now0, refresh_all_at);
            if for_igdb {
                igdb_due.insert(g.id.clone());
            }
            if for_gmr {
                gmr_wanted.insert(g.id.clone());
            }
            for_igdb || for_gmr
        });
        due.sort_by_key(|g| !g.installed);
        if due.is_empty() {
            return Ok(());
        }
        self.log
            .info(format!("reading the review score of {} game(s)", due.len()));
        let mut pass = Pass {
            svc: self,
            key,
            igdb_on,
            looked_up_by: due
                .iter()
                .map(|g| (g.id.clone(), rating_lookup_key(g, true)))
                .collect(),
            igdb_due,
            progress: RatingsProgress {
                done: 0,
                total: due.len() as i64,
                stage: if gmr_wanted.is_empty() {
                    RatingsProgressStage::Steam
                } else {
                    RatingsProgressStage::Gmr
                },
                paused: None,
                current: None,
            },
            gmr_wanted,
            gmr_loaded: false,
            gmr_stamp: HashMap::new(),
            from_steam: 0,
            from_igdb: 0,
            from_gmr: 0,
            failed_in_row: 0,
            pauses: 0,
            last_report: None,
            due,
        };
        pass.report(true);
        // A panic ends the pass as an error thrown in the TS did: the last report below still says no pass runs.
        let ended = catch_panic_async(pass.run())
            .await
            .unwrap_or_else(|_| Err(Halt::Other(anyhow::anyhow!("the pass panicked"))));
        let total = pass.due.len();
        let sources = format!(
            "{}{} from Steam, {} from IGDB",
            if pass.gmr_wanted.is_empty() {
                String::new()
            } else {
                format!("{} from Game Mag Ratings, ", pass.from_gmr)
            },
            pass.from_steam,
            pass.from_igdb
        );
        let result = match ended {
            Ok(()) => {
                pass.finish();
                self.log.info(format!(
                    "review scores: {} of {total} game(s) have one now ({sources})",
                    pass.from_gmr + pass.from_steam + pass.from_igdb
                ));
                return Ok(());
            }
            Err(Halt::BadQuery(message)) => {
                self.log
                    .warn(format!("IGDB could not read a rating query: {message}"));
                Ok(())
            }
            Err(Halt::Stop) => {
                self.log.info(format!(
                    "review scores stopped after {} of {total} game(s) ({sources}){}",
                    pass.progress.done,
                    if self.disposed() {
                        ""
                    } else {
                        "; the rest are read at the next library change or start"
                    }
                ));
                Ok(())
            }
            Err(Halt::SteamDown(message)) => Err(anyhow::anyhow!(message)),
            Err(Halt::Other(err)) => Err(err),
        };
        pass.finish();
        result
    }
}

/// What an IGDB answer must be: a list of rows.
fn rows_of(answer: Value) -> Result<Vec<Value>, Halt> {
    match answer {
        Value::Array(rows) => Ok(rows),
        _ => Err(Halt::Other(anyhow::anyhow!("IGDB's answer is not a list"))),
    }
}

/// One pass over the due games.
struct Pass<'a> {
    svc: &'a Inner,
    /// The IGDB credentials the pass began with.
    key: String,
    igdb_on: bool,
    /// The due games as they were when the pass sorted them, installed first.
    due: Vec<Game>,
    igdb_due: HashSet<String>,
    gmr_wanted: HashSet<String>,
    /// Whether the Game Mag Ratings data was read this pass (games due for GMR were asked).
    gmr_loaded: bool,
    /// Games Game Mag Ratings answered this pass (a hit or a miss): when.
    gmr_stamp: HashMap<String, String>,
    /// Each due game's lookup key when the pass sorted it (without the IGDB part): what its answer was looked up by.
    looked_up_by: HashMap<String, String>,
    from_steam: usize,
    from_igdb: usize,
    from_gmr: usize,
    failed_in_row: u32,
    pauses: u32,
    /// What the bottom bar shows: games looked at of the pass's total, and the one being searched for.
    progress: RatingsProgress,
    last_report: Option<Instant>,
}

impl Pass<'_> {
    /// Due only for GMR (an IGDB or GMR score asked once / again): a GMR miss leaves an IGDB score as it is.
    fn gmr_only(&self, id: &str) -> bool {
        self.gmr_wanted.contains(id) && !self.igdb_due.contains(id)
    }

    /// A game that waits for GMR this pass: due only for GMR, or (the data could not be read) a GMR score a Refresh
    /// asked for again: IGDB never replaces a GMR score GMR was not asked about; it stays due for both.
    fn gmr_waits(&self, id: &str) -> bool {
        if self.gmr_only(id) {
            return true;
        }
        if self.gmr_loaded || !self.gmr_wanted.contains(id) {
            return false;
        }
        self.svc
            .library
            .get_game(id)
            .and_then(|g| g.metadata.review_score)
            .is_some_and(|had| had.source == Some(Source::Gmr) && had.score.is_some())
    }

    fn report(&mut self, force: bool) {
        if !force
            && self
                .last_report
                .is_some_and(|at| at.elapsed() < PROGRESS_INTERVAL)
        {
            return;
        }
        self.last_report = Some(Instant::now());
        let Some(on_progress) = &self.svc.on_progress else {
            return;
        };
        let p = &self.progress;
        on_progress(if p.total > 0 {
            RatingsProgress {
                done: p.done.min(p.total),
                total: p.total,
                stage: p.stage,
                paused: p.paused.filter(|paused| *paused),
                current: p.current.clone().filter(|current| !current.is_empty()),
            }
        } else {
            RatingsProgress {
                done: 0,
                total: 0,
                stage: RatingsProgressStage::Steam,
                paused: None,
                current: None,
            }
        });
    }

    /// The last report: no pass runs.
    fn finish(&mut self) {
        self.progress.total = 0;
        self.report(true);
    }

    /// Whether IGDB may still be asked this pass (credentials unchanged and not refused).
    fn igdb_still(&self) -> bool {
        let s = self.svc.settings.get();
        let refused = self.svc.state.lock().refused.as_ref() == Some(&self.key);
        self.igdb_on
            && !refused
            && (self.svc.is_configured)(&s)
            && igdb_credentials_key(&s) == self.key
            && !(self.svc.login_rejected)(&s)
    }

    /// A failure that is not about the credentials or the query: pauses after three in a row, Stop after two pauses.
    async fn failed(&mut self, err: &anyhow::Error, what: &str) -> Result<(), Halt> {
        let log = &self.svc.log;
        log.debug(format!("{what} failed: {}", describe_error(err)));
        self.failed_in_row += 1;
        if self.failed_in_row < FAILURES_BEFORE_PAUSE {
            return Ok(());
        }
        self.failed_in_row = 0;
        self.pauses += 1;
        if self.pauses > 2 {
            log.info(format!(
                "{what} is still not answering; scores are read again at the next library change"
            ));
            return Err(Halt::Stop);
        }
        log.info(format!(
            "{what} is not answering; scores are read again in {} min",
            PAUSE_AFTER_FAILURES_MS / 60_000
        ));
        self.progress.paused = Some(true);
        self.report(true);
        (self.svc.sleep)(PAUSE_AFTER_FAILURES_MS).await;
        self.progress.paused = None;
        self.report(true);
        Ok(())
    }

    /// One Steam GetItems request; retried after pauses while Steam does not answer. SteamDown when Steam keeps
    /// failing or refuses the request (an HTTP 4xx other than 429: asking again will not help), Stop when disposed.
    async fn ask_steam(
        &mut self,
        app_ids: &[i64],
    ) -> Result<HashMap<i64, SteamReviewSummary>, Halt> {
        loop {
            if self.svc.disposed() {
                return Err(Halt::Stop);
            }
            let err = match (self.svc.steam_reviews)(app_ids.to_vec()).await {
                Ok(out) => {
                    self.failed_in_row = 0;
                    return Ok(out);
                }
                Err(err) => err,
            };
            let refused = err
                .downcast_ref::<HttpError>()
                .is_some_and(|http| (400..500).contains(&http.status) && http.status != 429);
            if refused {
                return Err(Halt::SteamDown(describe_error(&err)));
            }
            match self.failed(&err, "Steam").await {
                Err(Halt::Stop) if !self.svc.disposed() => {
                    return Err(Halt::SteamDown(describe_error(&err)))
                }
                other => other?,
            }
        }
    }

    /// One IGDB query; retried after pauses while IGDB does not answer. Stop to end the pass.
    async fn ask(&mut self, endpoint: &str, body: &str) -> Result<Vec<Value>, Halt> {
        loop {
            if self.svc.disposed() || !self.igdb_still() {
                return Err(Halt::Stop);
            }
            let asked = (self.svc.query)(
                self.svc.settings.get(),
                endpoint.to_string(),
                body.to_string(),
            );
            let err = match asked.await {
                Ok(answer) => {
                    self.failed_in_row = 0;
                    return rows_of(answer);
                }
                Err(err) => err,
            };
            if is_auth_error(&err) {
                self.svc.state.lock().refused = Some(self.key.clone());
                // The scraper already said a refused login once (scrapers:igdb); a 401 / 403 of the API itself is news.
                if is_igdb_login_rejected(&err) {
                    self.svc
                        .log
                        .info("IGDB login rejected; IGDB review scores wait for new credentials");
                } else {
                    self.svc
                        .log
                        .warn("IGDB refused the credentials; IGDB review scores wait for new ones");
                }
                return Err(Halt::Stop);
            }
            if err
                .downcast_ref::<HttpError>()
                .is_some_and(|http| http.status == 400)
            {
                return Err(Halt::BadQuery(describe_error(&err)));
            }
            self.failed(&err, "IGDB").await?;
        }
    }

    /// Store a record, unless the game changed key while this pass ran (it stays due, read by its new key). A Steam
    /// score is keyed without the IGDB part, an IGDB score or a miss with it.
    fn write(&mut self, game_id: &str, steam: bool, make: impl FnOnce(&str) -> ReviewScoreRecord) {
        let Some(current) = self.svc.library.get_game(game_id) else {
            return;
        };
        let base = rating_lookup_key(&current, true);
        if self.looked_up_by.get(game_id) != Some(&base) {
            return;
        }
        let mut record = if steam {
            make(&base)
        } else {
            make(&rating_lookup_key(&current, self.igdb_on))
        };
        // An IGDB score is never lost to a lookup that finds none (IGDB no longer rating the game, or not finding it by
        // its title again): it is kept, and the refresh counts as done. Not one of another IGDB game than the game's
        // match now (the user picked another match): that one was wrong. Nor a GMR score: one reaches here only when GMR
        // was asked again and no longer matches the game (a new title): another game's score is worse than none.
        let had = current.metadata.review_score.as_ref();
        if !steam && record.score.is_none() {
            if let Some(had) = had.filter(|had| {
                had.source == Some(Source::Igdb)
                    && had.score.is_some()
                    && !igdb_score_of_other_game(&current, had)
            }) {
                record = ReviewScoreRecord {
                    updated_at: Some(self.svc.now_iso()),
                    refresh_at: None,
                    ..had.clone()
                };
            }
        }
        // Game Mag Ratings was asked (this pass, or before): said on every record, so the one lookup is not made again.
        // A game GMR was due for but not asked about (its data could not be read) carries no old stamp: it is asked
        // next time, not left with what Steam or IGDB wrote meanwhile.
        let stamp = self.gmr_stamp.get(game_id).cloned();
        let gmr_at = if self.gmr_wanted.contains(game_id) && stamp.is_none() {
            None
        } else {
            stamp
                .or_else(|| record.gmr_at.clone())
                .or_else(|| had.and_then(|had| had.gmr_at.clone()))
                .filter(|at| !at.is_empty())
        };
        if gmr_at.is_none() {
            record.gmr_once = None;
        }
        record.gmr_at = gmr_at;
        match record.source {
            Some(Source::Steam) => self.from_steam += 1,
            Some(Source::Igdb) => self.from_igdb += 1,
            Some(Source::Gmr) => self.from_gmr += 1,
            None => {}
        }
        let quiet = record.score.is_none();
        apply_record(&*self.svc.library, game_id, record, quiet);
    }

    /// IGDB games by id, any number (400 per query).
    async fn games_by_id(&mut self, ids: &[i64]) -> Result<HashMap<i64, IgdbRatedGame>, Halt> {
        let mut out = HashMap::new();
        for batch in ids.chunks(IGDB_RATINGS_BATCH) {
            let rows = self.ask("games", &by_id_query(batch)).await?;
            out.extend(
                rows.iter()
                    .filter_map(IgdbRatedGame::from_value)
                    .map(|game| (game.id, game)),
            );
        }
        Ok(out)
    }

    /// The IGDB games linked to Steam apps. An answer that fills the 500-row limit may have left links out (an app
    /// linked to several games): the batch is split and asked again.
    fn steam_links<'b>(
        &'b mut self,
        app_ids: &'b [i64],
    ) -> BoxFuture<'b, Result<IndexMap<i64, Vec<i64>>, Halt>> {
        async move {
            let rows = self
                .ask("external_games", &steam_links_query(app_ids))
                .await?;
            if rows.len() < 500 || app_ids.len() < 2 {
                let links: Vec<IgdbExternalLink> =
                    rows.iter().map(IgdbExternalLink::from_value).collect();
                return Ok(links_by_app(&links));
            }
            let (first, second) = app_ids.split_at(app_ids.len().div_ceil(2));
            let mut out = self.steam_links(first).await?;
            out.extend(self.steam_links(second).await?);
            Ok(out)
        }
        .boxed()
    }

    async fn run(&mut self) -> Result<(), Halt> {
        // 0. Game Mag Ratings for ROM games (one data file, no request per game).
        let mut gmr_scored: HashSet<String> = HashSet::new();
        if !self.gmr_wanted.is_empty() {
            self.gmr_phase(&mut gmr_scored).await?;
        }
        // The games left for Steam and IGDB.
        let rest: Vec<Game> = self
            .due
            .iter()
            .filter(|g| !gmr_scored.contains(&g.id) && !self.gmr_waits(&g.id))
            .cloned()
            .collect();
        let looked = if self.gmr_loaded {
            self.due.len() as i64
        } else {
            self.progress.total
        };
        self.progress.stage = RatingsProgressStage::Steam;

        // 1. Steam, 100 apps a request.
        let mut by_steam: IndexMap<i64, Vec<String>> = IndexMap::new();
        for game in &rest {
            if let Some(app) = steam_app_for(game) {
                by_steam.entry(app).or_default().push(game.id.clone());
            }
        }
        let mut steam_scored: HashSet<String> = HashSet::new();
        // Apps Steam answered for (all of them unless Steam went down part way).
        let mut steam_asked: HashSet<i64> = HashSet::new();
        let mut steam_down = false;
        match self
            .steam_phase(&by_steam, &mut steam_scored, &mut steam_asked)
            .await
        {
            Err(Halt::SteamDown(message)) => {
                // The games Steam was not asked about stay due (read from Steam next time); the rest go on to IGDB.
                steam_down = true;
                self.failed_in_row = 0;
                self.pauses = 0;
                self.svc.log.warn(format!(
                    "Steam's review scores are not answering ({message}); IGDB carries on for the games Steam cannot help"
                ));
            }
            other => other?,
        }
        // Games without a Steam score, for IGDB, in `due` order (installed first).
        let for_igdb: Vec<String> = rest
            .iter()
            .filter(|game| {
                !steam_scored.contains(&game.id)
                    && !(steam_down
                        && steam_app_for(game).is_some_and(|app| !steam_asked.contains(&app)))
            })
            .map(|game| game.id.clone())
            .collect();
        // Games left for Steam next time count as looked at; the IGDB phase counts the rest as it goes.
        self.progress.done = looked - for_igdb.len() as i64;
        self.svc.log.info(format!(
            "review scores: {} of {} game(s) from Steam ({} Steam app(s) in {} request(s)); {} for IGDB",
            self.from_steam,
            rest.len(),
            steam_asked.len(),
            steam_asked.len().div_ceil(STEAM_REVIEWS_BATCH),
            for_igdb.len()
        ));

        // 2. IGDB for the rest, or a miss for each while IGDB is not set up.
        self.progress.stage = RatingsProgressStage::Igdb;
        self.report(true);
        if self.igdb_on {
            return self.igdb_phase(&for_igdb).await;
        }
        for game_id in &for_igdb {
            let game = self.svc.library.get_game(game_id);
            // An IGDB score read earlier is kept while IGDB cannot be asked (not set up, or the login refused): it is
            // read again once IGDB works, never replaced by a miss meanwhile.
            let kept = game
                .as_ref()
                .and_then(|g| g.metadata.review_score.as_ref())
                .is_some_and(|had| {
                    matches!(had.source, Some(Source::Igdb | Source::Gmr)) && had.score.is_some()
                });
            if kept {
                continue;
            }
            let now_iso = self.svc.now_iso();
            let app = game.as_ref().and_then(steam_app_for);
            self.write(game_id, false, |via| {
                igdb_score_record(None, &now_iso, via, app)
            });
        }
        self.progress.done = looked;
        Ok(())
    }

    async fn gmr_phase(&mut self, scored: &mut HashSet<String>) -> Result<(), Halt> {
        let index = match &self.svc.gmr {
            Some(gmr) => gmr.get().await,
            None => None,
        };
        if self.svc.disposed() {
            return Err(Halt::Stop);
        }
        let Some(index) = index else {
            // Not read: nothing is marked as asked. Games due only for GMR wait for the next pass; the rest go on.
            self.progress.total = self.due.iter().filter(|g| !self.gmr_waits(&g.id)).count() as i64;
            self.report(true);
            return Ok(());
        };
        self.gmr_loaded = true;
        let at = self.svc.now_iso();
        let wanted: Vec<String> = self
            .due
            .iter()
            .filter(|g| self.gmr_wanted.contains(&g.id))
            .map(|g| g.id.clone())
            .collect();
        for id in wanted {
            let Some(cur) = self.svc.library.get_game(&id) else {
                continue;
            };
            self.gmr_stamp.insert(id.clone(), at.clone());
            if let Some(row) = match_gmr(&cur, &index) {
                self.write(&id, false, |via| gmr_score_record(&row, &at, via));
                self.progress.done += 1;
                scored.insert(id);
                continue;
            }
            // Also due for Steam / IGDB: it goes on after this, and the record written there says GMR was asked.
            if !self.gmr_only(&id) {
                continue;
            }
            if let Some(had) = &cur.metadata.review_score {
                if had.source == Some(Source::Gmr) && had.score.is_some() {
                    // A GMR score GMR no longer has for the game (a Refresh after a new title, or the row gone):
                    // another game's score is worse than none. A miss (IGDB not asked: it is off or refused the login).
                    let app = steam_app_for(&cur);
                    self.write(&id, false, |via| igdb_score_record(None, &at, via, app));
                } else {
                    // No GMR row for a game scored before (its one lookup, a month-old miss, or a Refresh while IGDB
                    // cannot be asked): the record stays as it is, marked as asked. Its refresh_at is kept (an IGDB
                    // refresh still waits for IGDB). The one lookup of an IGDB score from before GMR was used is not
                    // repeated by age (gmr_once); a later miss is asked again after a month.
                    let once = had.gmr_once == Some(true)
                        || (had.source == Some(Source::Igdb)
                            && had.score.is_some()
                            && had.gmr_at.as_deref().is_none_or(str::is_empty));
                    let record = ReviewScoreRecord {
                        gmr_at: Some(at.clone()),
                        gmr_once: if once { Some(true) } else { had.gmr_once },
                        ..had.clone()
                    };
                    apply_record(&*self.svc.library, &id, record, true);
                }
            }
            self.progress.done += 1;
        }
        self.svc.log.info(format!(
            "review scores: {} of {} ROM game(s) from Game Mag Ratings",
            self.from_gmr,
            self.gmr_wanted.len()
        ));
        self.report(true);
        Ok(())
    }

    async fn steam_phase(
        &mut self,
        by_steam: &IndexMap<i64, Vec<String>>,
        scored: &mut HashSet<String>,
        asked: &mut HashSet<i64>,
    ) -> Result<(), Halt> {
        let apps: Vec<i64> = by_steam.keys().copied().collect();
        for batch in apps.chunks(STEAM_REVIEWS_BATCH) {
            let summaries = self.ask_steam(batch).await?;
            for app in batch {
                asked.insert(*app);
                // Steam shows a score from about ten reviews; with fewer, IGDB's may say more.
                let Some(summary) = summaries.get(app).filter(|s| s.score > 0) else {
                    continue;
                };
                for game_id in by_steam.get(app).into_iter().flatten() {
                    let now_iso = self.svc.now_iso();
                    self.write(game_id, true, |via| {
                        steam_score_record(*app, summary, &now_iso, via)
                    });
                    scored.insert(game_id.clone());
                    self.progress.done += 1;
                }
            }
            self.report(false);
        }
        Ok(())
    }

    async fn igdb_phase(&mut self, for_igdb: &[String]) -> Result<(), Halt> {
        // The IGDB game of each: by the Steam app (batched), the scrape's IGDB id (batched), else a title search.
        let mut refs: HashMap<String, IgdbRatedGame> = HashMap::new();
        let mut by_id: IndexMap<i64, Vec<String>> = IndexMap::new();
        let mut by_steam_app: IndexMap<i64, Vec<String>> = IndexMap::new();
        let mut by_search: HashSet<String> = HashSet::new();
        let scraped_of = |game: &Game| scraped_igdb_id(game).filter(|id| *id != 0);
        for game_id in for_igdb {
            let Some(game) = self.svc.library.get_game(game_id) else {
                continue;
            };
            let known = game
                .metadata
                .review_score
                .as_ref()
                .filter(|r| r.via.is_some() && r.via.as_ref() == self.looked_up_by.get(game_id))
                .and_then(|r| r.igdb_id)
                .filter(|id| *id != 0);
            if let Some(id) = known {
                by_id.entry(id).or_default().push(game_id.clone());
            } else if let Some(app) = steam_app_for(&game) {
                by_steam_app.entry(app).or_default().push(game_id.clone());
            } else if let Some(id) = scraped_of(&game) {
                by_id.entry(id).or_default().push(game_id.clone());
            } else {
                by_search.insert(game_id.clone());
            }
        }
        let steam_ids: Vec<i64> = by_steam_app.keys().copied().collect();
        for batch in steam_ids.chunks(IGDB_RATINGS_BATCH) {
            let links = self.steam_links(batch).await?;
            let linked: IndexSet<i64> = links.values().flatten().copied().collect();
            let linked: Vec<i64> = linked.into_iter().collect();
            let games = self.games_by_id(&linked).await?;
            for app_id in batch {
                let candidates: Vec<IgdbRatedGame> = links
                    .get(app_id)
                    .into_iter()
                    .flatten()
                    .filter_map(|id| games.get(id).cloned())
                    .collect();
                let found = best_of_linked(&candidates);
                for game_id in by_steam_app.get(app_id).into_iter().flatten() {
                    if let Some(found) = found {
                        refs.insert(game_id.clone(), found.clone());
                        continue;
                    }
                    // IGDB does not link this Steam app: the scrape's IGDB id, else a title search.
                    let game = self.svc.library.get_game(game_id);
                    match game.as_ref().and_then(scraped_of) {
                        Some(id) => by_id.entry(id).or_default().push(game_id.clone()),
                        None => {
                            by_search.insert(game_id.clone());
                        }
                    }
                }
            }
        }
        let ids: Vec<i64> = by_id.keys().copied().collect();
        let found = self.games_by_id(&ids).await?;
        for (id, game_ids) in &by_id {
            for game_id in game_ids {
                // An id IGDB no longer has is searched by title instead.
                match found.get(id) {
                    Some(game) => {
                        refs.insert(game_id.clone(), game.clone());
                    }
                    None => {
                        by_search.insert(game_id.clone());
                    }
                }
            }
        }
        self.svc.log.info(format!(
            "review scores: IGDB found {} game(s) by Steam app or IGDB id, {} to search by title",
            refs.len(),
            by_search.len()
        ));

        let mut searched = 0;
        for game_id in for_igdb {
            if let Some(game) = self.svc.library.get_game(game_id) {
                let app = steam_app_for(&game);
                if let Some(found) = refs.get(game_id) {
                    let now_iso = self.svc.now_iso();
                    self.write(game_id, false, |via| {
                        igdb_score_record(Some(found), &now_iso, via, app)
                    });
                } else if by_search.contains(game_id) {
                    self.progress.current = Some(title_of(&game).to_string());
                    self.report(false);
                    let found = self.search(&game).await?;
                    let now_iso = self.svc.now_iso();
                    self.write(game_id, false, |via| {
                        igdb_score_record(found.as_ref(), &now_iso, via, app)
                    });
                    searched += 1;
                    if searched % PROGRESS_LOG_EVERY == 0 {
                        self.svc.log.info(format!(
                            "review scores: {searched} of {} IGDB title search(es) done, {} from IGDB so far",
                            by_search.len(),
                            self.from_igdb
                        ));
                    }
                }
            }
            self.progress.done += 1;
        }
        self.progress.current = None;
        Ok(())
    }

    /// A title search on IGDB, one request; the convincing match, if any.
    async fn search(&mut self, game: &Game) -> Result<Option<IgdbRatedGame>, Halt> {
        let title = title_of(game);
        let term = apicalypse_string(title);
        if term.is_empty() {
            return Ok(None);
        }
        let platforms = platform_id_for(PlatformScraper::Igdb, &platform_key_for_game(game))
            .map(|id| format!(" where platforms = ({id});"))
            .unwrap_or_default();
        let body = format!(
            "fields {IGDB_FIELDS},name,first_release_date,alternative_names.name; search \"{term}\";{platforms} limit {SEARCH_LIMIT};"
        );
        let rows = match self.ask("games", &body).await {
            Err(Halt::BadQuery(message)) => {
                // A title IGDB cannot search for: recorded as not found (asked again in a month), the rest carry on.
                self.svc
                    .log
                    .debug(format!("IGDB could not search for \"{title}\": {message}"));
                Vec::new()
            }
            other => other?,
        };
        let games: Vec<IgdbRatedGame> = rows.iter().filter_map(IgdbRatedGame::from_value).collect();
        let year = year_of(game.metadata.release_date.as_deref());
        Ok(pick_igdb_match(title, year, &games).cloned())
    }
}
