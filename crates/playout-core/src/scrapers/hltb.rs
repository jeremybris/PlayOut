// HowLongToBeat: the completion times of a game title. The site has no public API; this speaks to the route its own
// front end uses (a session token, then a POST search), at one request a second, and pauses after repeated failures.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use unicode_normalization::UnicodeNormalization;

#[cfg(not(test))]
use super::http::RateLimiter;
use super::http::{http_json, http_text, HttpError, HttpOptions, RequestInit};
use super::steam_store::describe_error;
use crate::logger::{create_logger, Logger};
use crate::util::text::{is_js_whitespace, js_trim};

/// What [`hltb_lookup_outcome`] answers: `failed` when HLTB did not answer (`times` is then None too).
pub use super::hltb_times::HltbTimesOutcome as HltbLookupOutcome;

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("scrapers:hltb"));

const BASE_URL: &str = "https://howlongtobeat.com";
const DEFAULT_SEARCH_PATH: &str = "/api/search/site";
const SESSION_INIT_SUFFIX: &str = "/init";
// HLTB's firewall answers tool-style User-Agents with 403, and the session token it mints is bound to the
// User-Agent (and public IP) that requested it, so every call must send this same browser string.
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const TIMEOUT_MS: u64 = 15_000;
const RATE_LIMIT_BACKOFF_MS: u64 = 2_000;
const DISCOVERY_MIN_INTERVAL_MS: i64 = 60 * 60 * 1000;
const MAX_CHUNKS_TO_SCAN: usize = 20;
const COOLDOWN_AFTER_FAILURES: u32 = 3;
const COOLDOWN_MS: i64 = 30 * 60 * 1000;
const HIT_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const MISS_TTL_MS: i64 = 60 * 60 * 1000;
const CACHE_MAX: usize = 500;
const MIN_SIMILARITY: f64 = 0.6;
const MIN_SCORE: f64 = 0.8;
const MAX_SEARCHES_PER_LOOKUP: usize = 3;

#[cfg(not(test))]
static LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(1.0, 1.0));

#[cfg(not(test))]
async fn limiter_take() {
    LIMITER.take().await;
}

/// Never waits in tests (the original tests mocked the RateLimiter class the same way).
#[cfg(test)]
async fn limiter_take() {}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HltbTimes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completionist: Option<f64>,
    /// HLTB's "Solo" time: for a game whose play styles HLTB combines (an endless, multiplayer or compilation entry:
    /// its page shows Solo / Co-Op / Vs. instead of Main Story), and for any game without a Main Story time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solo: Option<f64>,
    /// HLTB shows this game's single-player time as "Solo" rather than "Main Story" (`comp_lvl_combine`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combined: Option<bool>,
}

/// A search result's `release_world`: a year, or a date text that starts with one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ReleaseWorld {
    Number(f64),
    Text(String),
}

/// One `data[]` item of the search response (only the fields we read).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct HltbSearchResult {
    pub game_id: i64,
    pub game_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comp_main: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comp_plus: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comp_100: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comp_all: Option<f64>,
    /// 1: HLTB combines the play styles and shows "Solo" (`comp_all`) instead of Main Story / Extras / Completionist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comp_lvl_combine: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_world: Option<ReleaseWorld>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_steam: Option<f64>,
    /// The platforms HLTB lists the entry on, comma separated ("Nintendo Switch, PC").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_platform: Option<String>,
}

#[derive(Debug, Clone)]
struct HltbSession {
    token: String,
    /// The honeypot pair (`hpKey`, `hpVal`), when the site sent one.
    hp: Option<(String, String)>,
}

struct CacheEntry {
    at: i64,
    ttl: i64,
    value: Option<HltbTimes>,
}

struct State {
    session: Option<HltbSession>,
    search_path: String,
    last_discovery_at: i64,
    consecutive_failures: u32,
    disabled_until: i64,
    cache: IndexMap<String, CacheEntry>,
}

impl State {
    fn new() -> Self {
        State {
            session: None,
            search_path: DEFAULT_SEARCH_PATH.to_string(),
            last_discovery_at: 0,
            consecutive_failures: 0,
            disabled_until: 0,
            cache: IndexMap::new(),
        }
    }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::new()));

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

// ---------------------------------------------------------------------------
// Title normalisation and matching
// ---------------------------------------------------------------------------

static EDITION_RE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\b(?:the )?(?:enhanced|definitive|complete|deluxe|ultimate|remastered|special|gold|collector s|collectors|anniversary|legendary|premium|standard|digital|game of the year|goty|director s cut|directors cut|royal|final|extended|limited|platinum|hd) edition\b",
    )
});
// Edition markers that appear without the word "edition" ("Director's Cut", "GOTY"); stripped repeatedly from the end.
static TRAILING_VARIANT_RE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\s+(?:goty|game of the year|remastered|remaster|hd|redux|definitive|enhanced|complete|director s cut|directors cut|anniversary|ultimate|deluxe|edition)$",
    )
});
// JavaScript's `\s`: U+FEFF is one, U+0085 is not.
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| regex(r"[[\s\x{FEFF}]&&[^\x{85}]]+"));
static NOT_WORDS: LazyLock<Regex> = LazyLock::new(|| regex(r"[^a-z0-9]+"));

/// Lower-case ASCII words only: accents, punctuation and trademark symbols removed, '&' spelled out.
pub fn normalize_title(title: &str) -> String {
    let text: String = title
        .nfkd()
        .filter(|c| !('\u{0300}'..='\u{036F}').contains(c))
        .collect();
    let text = text.to_lowercase().replace('&', " and ");
    NOT_WORDS.replace_all(&text, " ").trim().to_string()
}

/// Remove "... Edition" / "GOTY" / "Remastered" style suffixes from a normalised title.
pub fn strip_edition(normalized: &str) -> String {
    let without = EDITION_RE.replace_all(normalized, " ");
    let mut stripped = js_trim(&WHITESPACE.replace_all(&without, " ")).to_string();
    loop {
        let next = js_trim(&TRAILING_VARIANT_RE.replace(&stripped, "")).to_string();
        if next == stripped {
            break;
        }
        stripped = next;
    }
    if stripped.is_empty() {
        normalized.to_string()
    } else {
        stripped
    }
}

fn bigrams(text: &[u16]) -> HashMap<[u16; 2], usize> {
    let mut out = HashMap::new();
    for pair in text.windows(2) {
        *out.entry([pair[0], pair[1]]).or_insert(0) += 1;
    }
    out
}

fn dice_coefficient(a: &str, b: &str) -> f64 {
    let a: Vec<u16> = a.encode_utf16().collect();
    let b: Vec<u16> = b.encode_utf16().collect();
    if a.len() < 2 || b.len() < 2 {
        return if a == b { 1.0 } else { 0.0 };
    }
    let ga = bigrams(&a);
    let gb = bigrams(&b);
    let shared: usize = ga
        .iter()
        .map(|(g, n)| *n.min(gb.get(g).unwrap_or(&0)))
        .sum();
    (2 * shared) as f64 / (a.len() - 1 + (b.len() - 1)) as f64
}

/// Similarity in [0, 1] between two normalised titles: half character bigrams (typos, punctuation), half whole
/// tokens (so "Portal" is clearly not "Portal 2").
pub fn title_similarity(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let ta: HashSet<&str> = a.split(' ').collect();
    let tb: HashSet<&str> = b.split(' ').collect();
    let shared = ta.intersection(&tb).count();
    let jaccard = shared as f64 / (ta.len() + tb.len() - shared) as f64;
    0.5 * dice_coefficient(a, b) + 0.5 * jaccard
}

fn year_in_range(value: f64) -> Option<f64> {
    (value > 1900.0 && value < 2100.0).then_some(value)
}

fn year_of_text(text: &str) -> Option<f64> {
    let digits = text.get(..4)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    year_in_range(digits.parse().ok()?)
}

fn release_year(value: Option<&ReleaseWorld>) -> Option<f64> {
    match value? {
        ReleaseWorld::Number(year) => year_in_range(*year),
        ReleaseWorld::Text(text) => year_of_text(text),
    }
}

static YEAR_TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"^(.*\S)\s*\(([0-9]{4})\)\s*$"));

/// The year HLTB puts in an entry's name to tell it from an older game of the same name ("SSX (2012)", "The Legend of
/// Zelda: Link's Awakening (2019)"), and the name without it; None for a name without one.
fn year_tag_of(name: &str) -> Option<(&str, f64)> {
    let caps = YEAR_TAG.captures(name)?;
    let year = year_of_text(caps.get(2)?.as_str())?;
    Some((caps.get(1)?.as_str(), year))
}

/// Whether the matching before HLTB's year tags were read could have taken another entry for a game of this title and
/// year, or none: it compared "SSX" with "SSX (2012)" as it stands, which only a long title is still close to. True of
/// most titles of up to three or four words, and it only matters where HLTB has two entries of that name, so the caller
/// (metadata_service.rs `backfill_hltb`) looks up again a recorded miss (`missed`, default false) of such a game, and
/// recorded times only where another game is known to have the name; no other game's.
pub fn year_tag_hidden(title: &str, year: i64, missed: impl Into<Option<bool>>) -> bool {
    let missed = missed.into().unwrap_or(false);
    let wanted = normalize_title(title);
    // What the entry of the game's own year scored then (+0.1 for the year): under an older same-named one's 0.95 it
    // lost to that one, under the acceptance score it was no match at all.
    let scored = title_similarity(&wanted, &format!("{wanted} {year}")) + 0.1;
    !wanted.is_empty() && scored < if missed { MIN_SCORE } else { 0.95 }
}

static CONSOLE_MAKER_RE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(?:sony|microsoft|nintendo|sega|nec|snk|atari|bandai|commodore)\s+"));

/// A console's name as two lists of platforms can share it: "Sony PlayStation 3" is HLTB's "PlayStation 3".
fn console_key(name: &str) -> String {
    let normalized = normalize_title(name);
    let key = CONSOLE_MAKER_RE.replace(&normalized, "").into_owned();
    if key.is_empty() {
        normalized
    } else {
        key
    }
}

/// HLTB's names of the consoles it does not call by the platform table's name less its maker.
fn hltb_console_names(platform_key: &str) -> &'static [&'static str] {
    match platform_key {
        "psx" => &["PlayStation"],
        "psp" => &["PSP"],
        "psvita" => &["PlayStation Vita", "PS Vita"],
        "nes" | "famicom" => &["NES"],
        "snes" | "snesna" | "sfc" => &["Super Nintendo", "SNES"],
        "gc" => &["Nintendo GameCube", "GameCube"],
        "genesis" | "megadrive" | "megadrivejp" => &["Sega Mega Drive/Genesis"],
        "pcengine" | "tg16" => &["TurboGrafx-16"],
        _ => &[],
    }
}

/// The names HLTB may list a console by, for a platform key (`platform-ids.json`) and its name there: an entry on the
/// console a ROM was found on is preferred among same-named ones (`pick_best_hltb_match`).
pub fn hltb_consoles_for(platform_key: &str, name: Option<&str>) -> Vec<String> {
    let key = js_trim(platform_key).to_lowercase();
    name.filter(|name| !name.is_empty())
        .into_iter()
        .chain(hltb_console_names(&key).iter().copied())
        .map(str::to_string)
        .collect()
}

/// An entry HLTB lists on one of these consoles earns this: less than a year's worth, more than a year tag's cost.
const CONSOLE_BONUS: f64 = 0.05;

fn seconds_to_hours(seconds: Option<f64>) -> Option<f64> {
    seconds
        .filter(|s| *s > 0.0)
        .map(|s| (s / 360.0 + 0.5).floor() / 10.0)
}

/// Completion times in hours (one decimal), or None when HLTB has none for the entry.
pub fn hltb_times_of(result: &HltbSearchResult) -> Option<HltbTimes> {
    let combined = result.comp_lvl_combine == Some(1.0);
    let main = seconds_to_hours(result.comp_main);
    let extra = seconds_to_hours(result.comp_plus);
    let completionist = seconds_to_hours(result.comp_100);
    // HLTB's "Solo" (all single-player styles): what its page shows for a combined game, and the only single-player
    // figure of a game without a Main Story time.
    let solo = if combined || main.is_none() {
        seconds_to_hours(result.comp_all)
    } else {
        None
    };
    // The first time there is decides, and one that rounds to 0 hours is none (as the original's `??` chain had it).
    let first = main.or(extra).or(completionist).or(solo)?;
    (first != 0.0).then_some(HltbTimes {
        main,
        extra,
        completionist,
        solo,
        combined: Some(combined),
    })
}

/// The options of [`pick_best_hltb_match`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PickBestHltbMatchOptions {
    pub no_dlc: bool,
    pub consoles: Option<Vec<String>>,
}

/// The entry [`pick_best_hltb_match`] chose.
#[derive(Debug, Clone, PartialEq)]
pub struct HltbMatch {
    pub result: HltbSearchResult,
    pub score: f64,
}

/// Pick the search result that best matches a title (and release year when known). Aliases count as names,
/// a matching year is rewarded, a year more than one apart is penalised, DLC entries lose a little and entries
/// without any completion time are ignored (they have nothing to offer). A year HLTB put in an entry's name ("SSX
/// (2012)") is not part of the name: it is the entry's year when HLTB gives no other, and the entry is nearly as good
/// a match as one named without it (so the year, or the console, decides between the two). `consoles`: the names of
/// the console the game was found on; an entry HLTB lists on it is preferred (never required: HLTB's lists have gaps).
/// Returns None when nothing reaches the acceptance score.
pub fn pick_best_hltb_match(
    title: &str,
    year: Option<i64>,
    results: &[HltbSearchResult],
    options: impl Into<Option<PickBestHltbMatchOptions>>,
) -> Option<HltbMatch> {
    let options = options.into().unwrap_or_default();
    let wanted = normalize_title(title);
    if wanted.is_empty() {
        return None;
    }
    let wanted_base = strip_edition(&wanted);
    let year = year.filter(|year| *year != 0).map(|year| year as f64);
    let consoles: HashSet<String> = options
        .consoles
        .iter()
        .flatten()
        .map(|name| console_key(name))
        .filter(|key| !key.is_empty())
        .collect();
    let mut best: Option<(&HltbSearchResult, f64)> = None;
    for result in results {
        if hltb_times_of(result).is_none() {
            continue;
        }
        let game_type = result.game_type.as_deref().unwrap_or("");
        // A store's "Game + Add-on" is the game with its add-on, never the add-on alone.
        if options.no_dlc && game_type == "dlc" {
            continue;
        }
        let aliases = result.game_alias.as_deref().unwrap_or("").split(',');
        let mut similarity: f64 = 0.0;
        for name in std::iter::once(result.game_name.as_str())
            .chain(aliases)
            .map(normalize_title)
            .filter(|name| !name.is_empty())
        {
            similarity = similarity
                .max(title_similarity(&wanted, &name))
                // An edition-less match is nearly as good; the exact title still wins ties.
                .max(title_similarity(&wanted_base, &strip_edition(&name)) - 0.01);
        }
        let tagged = year_tag_of(&result.game_name);
        if let Some((name, _)) = tagged {
            let name = normalize_title(name);
            similarity = similarity
                .max(title_similarity(&wanted, &name) - 0.01)
                .max(title_similarity(&wanted_base, &strip_edition(&name)) - 0.02);
        }
        if similarity < MIN_SIMILARITY {
            continue;
        }
        let mut score = similarity;
        let result_year =
            release_year(result.release_world.as_ref()).or(tagged.map(|(_, year)| year));
        if let (Some(year), Some(result_year)) = (year, result_year) {
            let gap = year - result_year;
            // Within a year: the same release. The store's copy years after HLTB's entry: usually a port or re-release
            // of that game (Phoenix Wright: Ace Attorney Trilogy: 2014 on HLTB, 2019 on Steam), a small doubt. HLTB's
            // entry years after the store's: another game of that name (a remake), a large one. An entry of the right
            // year still wins over both.
            score += if gap.abs() <= 1.0 {
                0.1
            } else if gap > 1.0 {
                -0.05
            } else {
                -0.15
            };
        }
        if !consoles.is_empty()
            && result
                .profile_platform
                .as_deref()
                .is_some_and(|list| list.split(',').any(|p| consoles.contains(&console_key(p))))
        {
            score += CONSOLE_BONUS;
        }
        if !game_type.is_empty() && game_type != "game" {
            score -= 0.05;
        }
        // Rounding: 1 - 0.15 - 0.05 must not land a hair under a threshold it meets.
        if score >= MIN_SCORE - 1e-9 && best.is_none_or(|(_, top)| score > top) {
            best = Some((result, score));
        }
    }
    best.map(|(result, score)| HltbMatch {
        result: result.clone(),
        score,
    })
}

static TRADEMARKS: LazyLock<Regex> = LazyLock::new(|| regex(r"[™®©]"));
static SPACED_DASH: LazyLock<Regex> = LazyLock::new(|| regex(r"\s[-–—]\s"));
static SENTENCE_PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| regex(r#"[:;,!?"“”()\[\]+]"#));

/// Words to send as `searchTerms`: trademark symbols and sentence punctuation dropped, hyphenated words kept. HLTB
/// matches each word on its own, so a word must be one the game's name has: dashes that only wrap words go
/// ("KINGDOM HEARTS -HD 1.5+2.5 ReMIX-": "-HD" and "ReMIX-"), and words joined by "+" are split ("1.5+2.5": HLTB's
/// "1.5 + 2.5").
pub fn hltb_search_terms(title: &str) -> Vec<String> {
    let text: String = title.nfkc().collect();
    let text = TRADEMARKS.replace_all(&text, " ");
    let text = SPACED_DASH.replace_all(&text, " ");
    let text = SENTENCE_PUNCTUATION.replace_all(&text, " ");
    text.split(is_js_whitespace)
        .map(|word| word.trim_matches(['-', '–', '—']))
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

// The TS looked ahead for the letter; only the first group is read, so consuming it is the same.
static BUNDLE_BASE: LazyLock<Regex> = LazyLock::new(|| regex(r"^(.*?\S)\s+\+\s+\p{L}"));

/// The game of a store's "Game + Add-on" title ("KINGDOM HEARTS III + Re Mind (DLC)": "KINGDOM HEARTS III"); None
/// for any other title. A "+" between numbers is part of a name ("1.5 + 2.5"), so the add-on must start with a letter.
pub fn bundle_base(title: &str) -> Option<String> {
    let caps = BUNDLE_BASE.captures(title)?;
    let base = js_trim(caps.get(1)?.as_str());
    (normalize_title(base).len() >= 3).then(|| base.to_string())
}

static TITLE_EDITION: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)\s*[-–—:(]?\s*(?-u:\b)(?:the\s+)?(?:enhanced|definitive|complete|deluxe|ultimate|remastered|special|gold|collector'?s|anniversary|legendary|premium|standard|digital|game of the year|goty|director'?s cut|royal|final|extended|limited|platinum|hd)\s+edition(?-u:\b)\)?",
    )
});
static SUBTITLE_SPLIT: LazyLock<Regex> = LazyLock::new(|| regex(r"\s*(?::|\s[-–—]\s)\s*"));

/// Progressively broader search strings: as given, without edition suffixes, the game of a "Game + Add-on" title
/// (before the part before a subtitle: it is the better guess), then the part before a subtitle.
pub fn search_variants(title: &str) -> Vec<String> {
    let mut variants: Vec<String> = Vec::new();
    let mut push = |v: &str| {
        let collapsed = WHITESPACE.replace_all(v, " ");
        let t = js_trim(&collapsed);
        if !t.is_empty()
            && !variants
                .iter()
                .any(|x| normalize_title(x) == normalize_title(t))
        {
            variants.push(t.to_string());
        }
    };
    push(title);
    push(&TITLE_EDITION.replace_all(title, ""));
    if let Some(base) = bundle_base(title) {
        push(&base);
    }
    let parts: Vec<&str> = SUBTITLE_SPLIT.split(title).collect();
    let head = parts.first().copied().unwrap_or("");
    let head_length = head.encode_utf16().count();
    if !head.is_empty() && head != title && (head_length >= 5 || head.contains(' ')) {
        push(head);
    }
    // A short series label before the name ("007: From Russia with Love", "007 - Nightfire"): HLTB often lists the
    // game by its name alone ("From Russia with Love") and matches every search word, so the label finds nothing.
    // Results are still scored against the whole title, so this only widens the search.
    let tail = parts.get(1..).unwrap_or(&[]).join(": ");
    let tail = js_trim(&tail);
    if !head.is_empty()
        && head_length < 5
        && !head.contains(' ')
        && normalize_title(tail).len() >= 3
    {
        push(tail);
    }
    variants
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

pub fn build_search_payload(terms: &[String]) -> Value {
    json!({
        "searchType": "games",
        "searchTerms": terms,
        "searchPage": 1,
        "size": 20,
        "searchOptions": {
            "games": {
                "userId": 0,
                "platform": "",
                "sortCategory": "popular",
                "rangeCategory": "main",
                "rangeTime": { "min": null, "max": null },
                "gameplay": { "perspective": "", "flow": "", "genre": "" },
                "year": "",
                "modifier": ""
            },
            "users": { "sortCategory": "postcount" },
            "lists": { "sortCategory": "follows" },
            "filter": "",
            "sort": 0,
            "randomizer": 0
        },
        "useCache": true
    })
}

static SEARCH_ROUTE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"fetch\(\s*["'`](/api/[^"'`]+)["'`]\s*,\s*\{\s*method\s*:\s*["']POST["']\s*,\s*headers\s*:\s*\{\s*["']Content-Type["']\s*:\s*["']application/json["']\s*,\s*["']x-auth-token["']"#,
    )
});
static SCRIPT_CHUNK: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"src="(/_next/static/chunks/[^"]+\.js)""#));

/// Find the POST search route in one of the site's own script chunks.
pub fn extract_search_path(js: &str) -> Option<String> {
    SEARCH_ROUTE
        .captures(js)
        .and_then(|caps| caps.get(1))
        .map(|path| path.as_str().to_string())
}

fn http_options() -> HttpOptions {
    HttpOptions {
        timeout_ms: Some(TIMEOUT_MS),
        retries: Some(0),
        ..HttpOptions::default()
    }
}

fn header_map(headers: &[(&str, &str)]) -> IndexMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

fn get_init(headers: &[(&str, &str)]) -> RequestInit {
    RequestInit {
        headers: header_map(headers),
        ..RequestInit::default()
    }
}

async fn mint_session() -> anyhow::Result<Option<HltbSession>> {
    limiter_take().await;
    let search_path = STATE.lock().search_path.clone();
    let url = format!(
        "{BASE_URL}{search_path}{SESSION_INIT_SUFFIX}?t={}",
        now_ms()
    );
    let referer = format!("{BASE_URL}/");
    let res = http_json::<Value>(
        &url,
        get_init(&[("User-Agent", USER_AGENT), ("Referer", &referer)]),
        http_options(),
    )
    .await?;
    let text = |name: &str| {
        res.get(name)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let Some(token) = text("token") else {
        return Ok(None);
    };
    let session = HltbSession {
        token,
        hp: text("hpKey").zip(text("hpVal")),
    };
    STATE.lock().session = Some(session.clone());
    Ok(Some(session))
}

/// The scan of the site's scripts: whether one of them names the search route (then `search_path` is it).
async fn scan_site_scripts() -> anyhow::Result<bool> {
    limiter_take().await;
    let home = http_text(
        &format!("{BASE_URL}/"),
        get_init(&[("User-Agent", USER_AGENT)]),
        http_options(),
    )
    .await?;
    let chunks: Vec<String> = SCRIPT_CHUNK
        .captures_iter(&home)
        .take(MAX_CHUNKS_TO_SCAN)
        .map(|caps| caps[1].to_string())
        .collect();
    for src in chunks {
        limiter_take().await;
        let js = http_text(
            &format!("{BASE_URL}{src}"),
            get_init(&[("User-Agent", USER_AGENT)]),
            http_options(),
        )
        .await?;
        if let Some(found) = extract_search_path(&js) {
            let previous = std::mem::replace(&mut STATE.lock().search_path, found.clone());
            if found != previous {
                LOG.info(format!("search endpoint is now {found}"));
            }
            return Ok(true);
        }
    }
    LOG.warn("could not find the search endpoint in the site scripts");
    Ok(false)
}

/// HLTB renames its search route now and then; the current one is in the site's Next.js chunks.
async fn discover_search_path() -> bool {
    {
        let now = now_ms();
        let mut state = STATE.lock();
        if now - state.last_discovery_at < DISCOVERY_MIN_INTERVAL_MS {
            return false;
        }
        state.last_discovery_at = now;
    }
    match scan_site_scripts().await {
        Ok(found) => found,
        Err(err) => {
            LOG.debug(format!(
                "endpoint discovery failed: {}",
                describe_error(&err)
            ));
            false
        }
    }
}

/// An item of the answer's `data`; None for one without a numeric `game_id` and a `game_name`. Any other field of an
/// unexpected type counts as absent.
fn search_result_of(value: &Value) -> Option<HltbSearchResult> {
    let id = value.get("game_id").filter(|id| id.is_number())?;
    let text = |name: &str| value.get(name).and_then(Value::as_str).map(str::to_string);
    let number = |name: &str| value.get(name).and_then(Value::as_f64);
    Some(HltbSearchResult {
        game_id: id.as_i64().or_else(|| id.as_f64().map(|id| id as i64))?,
        game_name: text("game_name")?,
        game_alias: text("game_alias"),
        game_type: text("game_type"),
        game_image: text("game_image"),
        comp_main: number("comp_main"),
        comp_plus: number("comp_plus"),
        comp_100: number("comp_100"),
        comp_all: number("comp_all"),
        comp_lvl_combine: number("comp_lvl_combine"),
        release_world: number("release_world")
            .map(ReleaseWorld::Number)
            .or_else(|| text("release_world").map(ReleaseWorld::Text)),
        profile_steam: number("profile_steam"),
        profile_platform: text("profile_platform"),
    })
}

/// One search; renews a rejected session, backs off once on 429, re-discovers a renamed route on 404.
pub async fn search_hltb(terms: &[String]) -> anyhow::Result<Vec<HltbSearchResult>> {
    let mut renewed = false;
    let mut backed_off = false;
    let mut rediscovered = false;
    loop {
        let current = STATE.lock().session.clone();
        let session = match current {
            Some(session) => session,
            None => match mint_session().await? {
                Some(session) => session,
                None => anyhow::bail!("HowLongToBeat did not issue a search session"),
            },
        };
        let mut headers = header_map(&[
            ("Content-Type", "application/json"),
            ("User-Agent", USER_AGENT),
            ("Referer", &format!("{BASE_URL}/")),
            ("Origin", BASE_URL),
            ("x-auth-token", &session.token),
        ]);
        let mut payload = build_search_payload(terms);
        if let Some((key, value)) = &session.hp {
            headers.insert("x-hp-key".to_string(), key.clone());
            headers.insert("x-hp-val".to_string(), value.clone());
            payload[key.as_str()] = Value::from(value.clone());
        }
        limiter_take().await;
        let search_path = STATE.lock().search_path.clone();
        let answer = http_json::<Value>(
            &format!("{BASE_URL}{search_path}"),
            RequestInit {
                method: Some("POST".to_string()),
                headers,
                body: Some(payload.to_string().into_bytes()),
                ..RequestInit::default()
            },
            http_options(),
        )
        .await;
        let err = match answer {
            Ok(res) => {
                return Ok(res
                    .get("data")
                    .and_then(Value::as_array)
                    .map(|data| data.iter().filter_map(search_result_of).collect())
                    .unwrap_or_default())
            }
            Err(err) => err,
        };
        let status = err.downcast_ref::<HttpError>().map(|http| http.status);
        if status == Some(403) && !renewed {
            renewed = true;
            STATE.lock().session = None;
            LOG.debug("search session rejected, renewing it");
            continue;
        }
        if status == Some(429) && !backed_off {
            backed_off = true;
            LOG.debug(format!(
                "rate limited, retrying in {RATE_LIMIT_BACKOFF_MS} ms"
            ));
            super::http::sleep(RATE_LIMIT_BACKOFF_MS).await;
            continue;
        }
        if status == Some(404) && !rediscovered {
            rediscovered = true;
            if discover_search_path().await {
                STATE.lock().session = None;
                continue;
            }
        }
        return Err(err);
    }
}

fn remember(key: String, value: Option<HltbTimes>, ttl: i64) {
    let mut state = STATE.lock();
    if state.cache.len() >= CACHE_MAX {
        state.cache.shift_remove_index(0);
    }
    state.cache.insert(
        key,
        CacheEntry {
            at: now_ms(),
            ttl,
            value,
        },
    );
}

/// Main / Main + Extra / Completionist (and Solo) hours for a game title, or None when HLTB has no convincing match.
/// Never fails: failures are logged at debug level, and after repeated failures lookups pause for a while.
pub async fn hltb_lookup(
    title: &str,
    year: Option<i64>,
    consoles: Option<&[String]>,
) -> Option<HltbTimes> {
    hltb_lookup_outcome(title, year, consoles).await.times
}

static DLC_WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)(?-u:\b)dlc(?-u:\b)"));

/// The searches of a lookup: the first convincing match's times, or None when HLTB answered but has none.
async fn look_up(
    trimmed: &str,
    year: Option<i64>,
    consoles: Option<&[String]>,
) -> anyhow::Result<Option<HltbTimes>> {
    // A "Game + Add-on" title: no DLC entry is its match, and its game's own name is matched by that name.
    let base = bundle_base(trimmed);
    // The game's own name is searched only when the part after "+" is an add-on: the title says so ("+ Re Mind
    // (DLC)"), or HLTB lists the whole title as a DLC entry. "Bayonetta + Vanquish" names two games: never only the
    // first one's times.
    let mut addon = base.is_some() && DLC_WORD.is_match(trimmed);
    for variant in search_variants(trimmed)
        .into_iter()
        .take(MAX_SEARCHES_PER_LOOKUP)
    {
        let is_base = base.as_deref() == Some(variant.as_str());
        if is_base && !addon {
            continue;
        }
        let terms = hltb_search_terms(&variant);
        if terms.is_empty() {
            continue;
        }
        let results = search_hltb(&terms).await?;
        STATE.lock().consecutive_failures = 0;
        if results.is_empty() {
            LOG.debug(format!("no results for \"{variant}\""));
            continue;
        }
        if base.is_some() && !addon && !is_base {
            let dlc: Vec<HltbSearchResult> = results
                .iter()
                .filter(|r| r.game_type.as_deref() == Some("dlc"))
                .cloned()
                .collect();
            addon = pick_best_hltb_match(trimmed, year, &dlc, None).is_some();
        }
        let best = pick_best_hltb_match(
            if is_base { &variant } else { trimmed },
            year,
            &results,
            PickBestHltbMatchOptions {
                no_dlc: base.is_some(),
                consoles: consoles.map(<[String]>::to_vec),
            },
        );
        let Some(best) = best else {
            LOG.debug(format!(
                "no acceptable match for \"{variant}\" among {} results",
                results.len()
            ));
            continue;
        };
        let Some(times) = hltb_times_of(&best.result) else {
            continue;
        };
        LOG.debug(format!(
            "\"{trimmed}\" -> \"{}\" (#{}, score {:.2})",
            best.result.game_name, best.result.game_id, best.score
        ));
        return Ok(Some(times));
    }
    Ok(None)
}

/// hltb_lookup, telling a failure (HLTB unreachable, paused after failures) from an answer of "no match"
/// (`failed` false, `times` None): only an answer may be recorded as such. `consoles`: the names of the console a ROM
/// was found on (`hltb_consoles_for`), to choose among same-named entries.
pub async fn hltb_lookup_outcome(
    title: &str,
    year: Option<i64>,
    consoles: Option<&[String]>,
) -> HltbLookupOutcome {
    let answer = |times: Option<HltbTimes>| HltbLookupOutcome {
        times,
        failed: false,
    };
    let failure = || HltbLookupOutcome {
        times: None,
        failed: true,
    };
    let trimmed = js_trim(title);
    if trimmed.is_empty() {
        return answer(None);
    }
    let key = format!(
        "{}|{}|{}",
        normalize_title(trimmed),
        year.map(|year| year.to_string()).unwrap_or_default(),
        consoles.unwrap_or(&[]).join(",")
    );
    let paused = {
        let now = now_ms();
        let state = STATE.lock();
        if let Some(hit) = state.cache.get(&key).filter(|hit| now - hit.at < hit.ttl) {
            return answer(hit.value.clone());
        }
        now < state.disabled_until
    };
    if paused {
        LOG.debug(format!(
            "paused after repeated failures; skipping \"{trimmed}\""
        ));
        return failure();
    }
    match look_up(trimmed, year, consoles).await {
        Ok(times) => {
            let ttl = if times.is_some() {
                HIT_TTL_MS
            } else {
                MISS_TTL_MS
            };
            remember(key, times.clone(), ttl);
            answer(times)
        }
        Err(err) => {
            let pausing = {
                let mut state = STATE.lock();
                state.consecutive_failures += 1;
                let pausing = state.consecutive_failures >= COOLDOWN_AFTER_FAILURES;
                if pausing {
                    state.consecutive_failures = 0;
                    state.disabled_until = now_ms() + COOLDOWN_MS;
                }
                pausing
            };
            if pausing {
                LOG.warn(format!(
                    "pausing lookups for {} min after repeated failures: {}",
                    COOLDOWN_MS / 60_000,
                    describe_error(&err)
                ));
            } else {
                LOG.debug(format!(
                    "lookup failed for \"{trimmed}\": {}",
                    describe_error(&err)
                ));
            }
            failure()
        }
    }
}

/// Whether lookups are paused after repeated failures (COOLDOWN_MS from the last of them): a lookup now answers
/// `failed` without asking HLTB. The H.L.T.B. sort's lookups (hltb_times.rs) stop then. `now`: ms (default: now).
pub fn hltb_paused(now: Option<i64>) -> bool {
    now.unwrap_or_else(now_ms) < STATE.lock().disabled_until
}

/// Test hook: forget the session, the discovered route, the cooldown and cached lookups.
pub fn reset_hltb_state() {
    *STATE.lock() = State::new();
}
