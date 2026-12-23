//! ScreenScraper API v2 (docs/research/metadata-apis.md section 3): ROM identification by hash, region-aware media.
//! Port of `src/main/scrapers/screenscraper.ts`.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::{ArtKind, Game, GameMetadata, MetadataCandidate, ScraperId, Settings};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::http::{
    build_url, http_json, service_error, Gate, HttpError, HttpErrorInfo, HttpOptions, Limiter,
    QueryValue, RateLimiter,
};
use super::platform_ids::{
    platform_id_for, platform_key_for_game, search_name_for, PlatformScraper,
};
use super::types::{MediaPolicy, ScrapedMedia, ScrapedResult, Scraper};
use crate::logger::{create_logger, Logger};
use crate::util::fs::stat_safe;
use crate::util::google_drive::encode_uri_component;
use crate::util::hash::{hash_file, FileHashes, HashFileOptions};
use crate::util::text::js_trim;

pub const SCREENSCRAPER_BASE_URL: &str = "https://api.screenscraper.fr/api2";
/// Identifies the software to ScreenScraper; must not contain spaces (they break the media URLs it returns).
pub const SCREENSCRAPER_SOFTNAME: &str = "PlayOut-1.0";
/// ROMs larger than this are identified by name only.
pub const MAX_HASH_BYTES: u64 = 128 * 1024 * 1024;
const SERVICE: &str = "ScreenScraper";
const MAX_CANDIDATES: usize = 15;
const MAX_SCREENSHOTS: usize = 6;
const MAX_THREADS: f64 = 4.0;
const CACHE_SIZE: usize = 200;
/// ScreenScraper's region codes in fallback order after the user's region (ES-DE order).
const NAME_REGIONS: [&str; 5] = ["wor", "us", "ss", "eu", "jp"];
const MEDIA_REGIONS: [&str; 6] = ["wor", "us", "eu", "jp", "cus", "ss"];
const LANGUAGES: [&str; 2] = ["en", "wor"];

static FULL_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{4}(-[0-9]{2}(-[0-9]{2})?)?$").expect("static regex"));
static YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)([0-9]{4})(?-u:\b)").expect("static regex"));
static HTTP_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https?://").expect("static regex"));
static HAS_SSID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[?&]ssid=").expect("static regex"));
static HAS_SSPASSWORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[?&]sspassword=").expect("static regex"));
static DEVELOPER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)d[eé]veloppeur").expect("static regex"));
static USER_OR_MEMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)utilisateur|membre").expect("static regex"));
static LOGIN_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)erreur de login").expect("static regex"));
static NOT_FOUND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)non trouv").expect("static regex"));
static NOT_GAME_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^ZZZ\(notgame\)").expect("static regex"));

// ---------------------------------------------------------------------------
// JavaScript semantics the mapping depends on
// ---------------------------------------------------------------------------

/// `value?.trim()` that is then tested for truthiness: the trimmed text, `None` when absent or empty.
fn trimmed(text: Option<&str>) -> Option<String> {
    text.map(js_trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// `Number(text)` for a string.
fn js_number(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, radix) in [
        ("0x", 16u32),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = t.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |acc, c| {
                acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
            });
        }
    }
    // Rust's parser also takes "inf" and "nan"; JavaScript's decimal literal does not.
    if !t
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'))
    {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Number.parseInt(text, 10)`; `None` for NaN.
fn js_parse_int(text: &str) -> Option<i64> {
    let t = js_trim(text);
    let (negative, rest) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let digits = &rest[..end];
    if digits.is_empty() {
        return None;
    }
    // More digits than an i64 holds: saturate (JavaScript would answer a float of that size).
    let n = digits.parse::<i64>().unwrap_or(i64::MAX);
    Some(if negative { -n } else { n })
}

/// `text.slice(0, max)`: at most `max` UTF-16 units, never splitting a character.
fn utf16_prefix(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &text[..index];
        }
    }
    text
}

// ---------------------------------------------------------------------------
// Response shapes (only the fields we read)
// ---------------------------------------------------------------------------

/// Lenient readers: ScreenScraper's JSON gives a number or a string for the same field depending on the endpoint,
/// and a list may hold placeholders. A field of an unexpected type reads as absent, never as a failure.
mod lenient {
    use serde::de::DeserializeOwned;
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    pub trait Lenient: Sized {
        fn read(value: Value) -> Option<Self>;
    }

    /// A string; a number or a boolean as `String(value)`.
    impl Lenient for String {
        fn read(value: Value) -> Option<Self> {
            match value {
                Value::String(s) => Some(s),
                Value::Number(n) => Some(match n.as_f64() {
                    // A whole float prints without its fraction in JavaScript.
                    Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 1e15 => {
                        (f as i64).to_string()
                    }
                    _ => n.to_string(),
                }),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            }
        }
    }

    /// A list, keeping its objects only (`.filter((i) => i && typeof i === 'object')`).
    impl<T: DeserializeOwned> Lenient for Vec<T> {
        fn read(value: Value) -> Option<Self> {
            match value {
                Value::Array(items) => Some(
                    items
                        .into_iter()
                        .filter(Value::is_object)
                        .filter_map(|item| serde_json::from_value(item).ok())
                        .collect(),
                ),
                _ => None,
            }
        }
    }

    pub fn field<'de, D: Deserializer<'de>, T: Lenient>(d: D) -> Result<Option<T>, D::Error> {
        Ok(T::read(Value::deserialize(d)?))
    }
}

/// A record of optional fields, each read by `lenient::field`.
macro_rules! ss_record {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $( $(#[$fmeta:meta])* $field:ident : $ty:ty ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
        $vis struct $name {
            $(
                $(#[$fmeta])*
                #[serde(
                    default,
                    deserialize_with = "lenient::field",
                    skip_serializing_if = "Option::is_none"
                )]
                pub $field: Option<$ty>,
            )*
        }

        impl lenient::Lenient for $name {
            fn read(value: Value) -> Option<Self> {
                if value.is_object() {
                    serde_json::from_value(value).ok()
                } else {
                    None
                }
            }
        }
    };
}

ss_record! {
    pub struct SsText {
        text: String,
    }
}

ss_record! {
    pub struct SsRegionText {
        region: String,
        text: String,
    }
}

ss_record! {
    pub struct SsLangText {
        langue: String,
        text: String,
    }
}

ss_record! {
    pub struct SsMedia {
        #[serde(rename = "type")]
        type_: String,
        parent: String,
        url: String,
        region: String,
        format: String,
    }
}

ss_record! {
    pub struct SsGenre {
        id: String,
        principale: String,
        noms: Vec<SsLangText>,
    }
}

ss_record! {
    /// `SsGame.systeme`.
    pub struct SsSysteme {
        id: String,
        text: String,
    }
}

ss_record! {
    /// One entry of `SsGame.classifications`.
    pub struct SsClassification {
        #[serde(rename = "type")]
        type_: String,
        text: String,
    }
}

ss_record! {
    /// `SsGame.rom`.
    pub struct SsRom {
        romcrc: String,
        rommd5: String,
        romsha1: String,
        romfilename: String,
    }
}

ss_record! {
    pub struct SsGame {
        /// `string | number` in the API's JSON; kept as `String(id)`.
        id: String,
        /// `string | boolean` in the API's JSON; kept as `String(notgame)`.
        notgame: String,
        noms: Vec<SsRegionText>,
        systeme: SsSysteme,
        editeur: SsText,
        developpeur: SsText,
        joueurs: SsText,
        /// Out of 20.
        note: SsText,
        synopsis: Vec<SsLangText>,
        classifications: Vec<SsClassification>,
        dates: Vec<SsRegionText>,
        genres: Vec<SsGenre>,
        medias: Vec<SsMedia>,
        rom: SsRom,
    }
}

ss_record! {
    struct SsUser {
        id: String,
        niveau: String,
        maxthreads: String,
        requeststoday: String,
        maxrequestsperday: String,
    }
}

ss_record! {
    struct SsResponseBody {
        ssuser: SsUser,
        jeu: SsGame,
        jeux: Vec<SsGame>,
    }
}

ss_record! {
    struct SsResponse {
        response: SsResponseBody,
    }
}

#[derive(Clone, Default)]
pub struct ScreenScraperOptions {
    pub base_url: Option<String>,
    pub softname: Option<String>,
    pub limiter: Option<Arc<RateLimiter>>,
    pub log: Option<Logger>,
}

// ---------------------------------------------------------------------------
// Picking by region and language
// ---------------------------------------------------------------------------

/// An item that may carry a ScreenScraper region code (`{ region?: string }`).
pub trait HasRegion {
    fn region(&self) -> Option<&str>;
}

/// An item that may carry a ScreenScraper language code (`{ langue?: string }`).
pub trait HasLangue {
    fn langue(&self) -> Option<&str>;
}

impl HasRegion for SsRegionText {
    fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }
}

impl HasRegion for SsMedia {
    fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }
}

impl<T: HasRegion + ?Sized> HasRegion for &T {
    fn region(&self) -> Option<&str> {
        (**self).region()
    }
}

impl HasLangue for SsLangText {
    fn langue(&self) -> Option<&str> {
        self.langue.as_deref()
    }
}

fn chain(preferred: &str, base: &[&str]) -> Vec<String> {
    let p = preferred.to_lowercase();
    if p.is_empty() {
        return base.iter().map(|r| r.to_string()).collect();
    }
    let rest: Vec<String> = base
        .iter()
        .filter(|r| **r != p.as_str())
        .map(|r| r.to_string())
        .collect();
    std::iter::once(p).chain(rest).collect()
}

/// First item whose region appears earliest in the chain; items without a region, then any item, as fallbacks.
pub fn pick_by_region<'a, T: HasRegion, R: AsRef<str>>(
    items: Option<&'a [T]>,
    regions: &[R],
) -> Option<&'a T> {
    // The TS filtered out entries that are not objects; a typed list has none (the reader drops them).
    let list = items.unwrap_or(&[]);
    for region in regions {
        let hit = list
            .iter()
            .find(|i| i.region().map(str::to_lowercase).as_deref() == Some(region.as_ref()));
        if hit.is_some() {
            return hit;
        }
    }
    list.iter()
        .find(|i| i.region().is_none_or(str::is_empty))
        .or_else(|| list.first())
}

pub fn pick_by_language<'a, T: HasLangue, L: AsRef<str>>(
    items: Option<&'a [T]>,
    languages: &[L],
) -> Option<&'a T> {
    let list = items.unwrap_or(&[]);
    for lang in languages {
        let hit = list
            .iter()
            .find(|i| i.langue().map(str::to_lowercase).as_deref() == Some(lang.as_ref()));
        if hit.is_some() {
            return hit;
        }
    }
    list.first()
}

/// The URL of the picked media (the TS returned the media; every caller reads its `url`, which is never empty here).
fn pick_media<'a>(
    medias: Option<&'a [SsMedia]>,
    types: &[&str],
    regions: &[String],
) -> Option<&'a str> {
    let medias = medias.unwrap_or(&[]);
    for type_ in types {
        let of_type: Vec<&'a SsMedia> = medias
            .iter()
            .filter(|m| m.type_.as_deref() == Some(*type_))
            .filter(|m| m.url.as_deref().is_some_and(|url| !url.is_empty()))
            .collect();
        let hit: Option<&'a SsMedia> = pick_by_region(Some(of_type.as_slice()), regions).copied();
        if let Some(hit) = hit {
            return hit.url.as_deref();
        }
    }
    None
}

fn normalize_date(text: Option<&str>) -> Option<String> {
    let t = trimmed(text)?;
    if FULL_DATE.is_match(&t) {
        return Some(t);
    }
    YEAR.captures(&t)
        .and_then(|year| year.get(1))
        .map(|year| year.as_str().to_string())
}

fn text_of(value: Option<&SsText>) -> Option<String> {
    trimmed(value.and_then(|v| v.text.as_deref()))
}

fn region_text(items: Option<&[SsRegionText]>, regions: &[String]) -> Option<String> {
    trimmed(pick_by_region(items, regions).and_then(|i| i.text.as_deref()))
}

fn language_text(items: Option<&[SsLangText]>, languages: &[String]) -> Option<String> {
    trimmed(pick_by_language(items, languages).and_then(|i| i.text.as_deref()))
}

/// Media URLs come back with spaces unescaped; encode them and attach the user's credentials so the download counts
/// against the user's own quota. The query is appended as-is rather than re-serialized, to keep the server's format.
fn media_url(url: &str, prefs: &MapScreenScraperGameOptions) -> String {
    let ssid = prefs.ssid.as_deref().unwrap_or("");
    let sspassword = prefs.sspassword.as_deref().unwrap_or("");
    let mut out = js_trim(url).replace(' ', "%20");
    if !ssid.is_empty() && !sspassword.is_empty() && HTTP_URL.is_match(&out) {
        let mut extra: Vec<String> = Vec::new();
        if !HAS_SSID.is_match(&out) {
            extra.push(format!("ssid={}", encode_uri_component(ssid)));
        }
        if !HAS_SSPASSWORD.is_match(&out) {
            extra.push(format!("sspassword={}", encode_uri_component(sspassword)));
        }
        if !extra.is_empty() {
            out.push(if out.contains('?') { '&' } else { '?' });
            out.push_str(&extra.join("&"));
        }
    }
    out
}

fn is_not_game(jeu: &SsGame) -> bool {
    jeu.notgame
        .as_deref()
        .is_some_and(|notgame| notgame.to_lowercase() == "true")
}

/// The preferences [`map_screen_scraper_game`] maps a record with
/// (`{ region: string; language: string; ssid?: string; sspassword?: string }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MapScreenScraperGameOptions {
    pub region: String,
    pub language: String,
    pub ssid: Option<String>,
    pub sspassword: Option<String>,
}

/// Map a ScreenScraper game record to PlayOut metadata and media URLs.
pub fn map_screen_scraper_game(jeu: &SsGame, prefs: &MapScreenScraperGameOptions) -> ScrapedResult {
    let name_regions = chain(&prefs.region, &NAME_REGIONS);
    let media_regions = chain(&prefs.region, &MEDIA_REGIONS);
    let languages = chain(&prefs.language, &LANGUAGES);

    let genres: IndexSet<String> = jeu
        .genres
        .iter()
        .flatten()
        .filter_map(|g| language_text(g.noms.as_deref(), &languages))
        .collect();
    let tags: IndexSet<String> = jeu
        .classifications
        .iter()
        .flatten()
        .filter_map(|c| {
            let parts: Vec<&str> = [c.type_.as_deref(), c.text.as_deref()]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
                .collect();
            trimmed(Some(&parts.join(" ")))
        })
        .collect();
    // `Number(undefined)` is NaN: no rating.
    let rating = text_of(jeu.note.as_ref())
        .map(|text| js_number(&text))
        .filter(|note| note.is_finite() && *note > 0.0)
        // Math.round rounds a half up.
        .map(|note| ((note / 20.0) * 100.0 + 0.5).floor().clamp(0.0, 100.0));
    let metadata = GameMetadata {
        sources: Some(IndexMap::from([(
            "screenscraper".to_string(),
            // `String(jeu.id)` of a record without an id.
            jeu.id.clone().unwrap_or_else(|| "undefined".to_string()),
        )])),
        description: language_text(jeu.synopsis.as_deref(), &languages),
        release_date: normalize_date(region_text(jeu.dates.as_deref(), &name_regions).as_deref()),
        developers: text_of(jeu.developpeur.as_ref()).map(|developer| vec![developer]),
        publishers: text_of(jeu.editeur.as_ref()).map(|publisher| vec![publisher]),
        genres: (!genres.is_empty()).then(|| genres.into_iter().collect()),
        rating,
        players: text_of(jeu.joueurs.as_ref()),
        tags: (!tags.is_empty()).then(|| tags.into_iter().collect()),
        ..Default::default()
    };

    let pick = |types: &[&str]| {
        pick_media(jeu.medias.as_deref(), types, &media_regions).map(|url| media_url(url, prefs))
    };
    let screenshots: IndexSet<String> = ["ss", "sstitle"]
        .into_iter()
        .filter_map(|type_| pick(&[type_]))
        .collect();
    let media = ScrapedMedia {
        cover: pick(&["box-2D", "steamgrid"]),
        hero: pick(&["fanart", "mixrbv2"]),
        logo: pick(&["wheel-hd", "wheel", "wheel-carbon", "wheel-steel"]),
        screenshots: (!screenshots.is_empty())
            .then(|| screenshots.into_iter().take(MAX_SCREENSHOTS).collect()),
        ..Default::default()
    };

    ScrapedResult {
        title: region_text(jeu.noms.as_deref(), &name_regions),
        metadata,
        media,
    }
}

fn describe(err: &HttpError) -> Option<String> {
    let body = err.body.as_deref().unwrap_or("");
    // The live API writes "développeur" with the accent (some endpoints without it).
    if DEVELOPER.is_match(body) {
        return Some("invalid developer credentials".to_string());
    }
    if USER_OR_MEMBER.is_match(body) && LOGIN_ERROR.is_match(body) {
        return Some("invalid user name or password".to_string());
    }
    if NOT_FOUND.is_match(body) || err.status == 404 {
        return Some("not found".to_string());
    }
    let text = match err.status {
        400 if body.is_empty() => "bad request".to_string(),
        400 => format!("bad request ({})", utf16_prefix(body, 120)),
        401 => "API temporarily closed to non-members (server busy)".to_string(),
        403 => "invalid developer credentials".to_string(),
        423 => "API closed for maintenance".to_string(),
        426 => "this PlayOut version is blacklisted by ScreenScraper".to_string(),
        429 => "thread limit reached, try again later".to_string(),
        430 => "daily request quota exceeded".to_string(),
        431 => "too many unrecognised ROMs today".to_string(),
        200 => "unreadable response".to_string(),
        _ => return None,
    };
    Some(text)
}

fn is_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HttpError>().is_some_and(|http| {
        http.status == 404 || NOT_FOUND.is_match(http.body.as_deref().unwrap_or(""))
    })
}

/// `game.romPath ? basename(game.romPath) : undefined`.
fn rom_file_name(game: &Game) -> Option<String> {
    let rom_path = game.rom_path.as_deref().filter(|path| !path.is_empty())?;
    Path::new(rom_path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

struct Creds {
    dev_id: String,
    dev_password: String,
    user: String,
    password: String,
}

/// The ScreenScraper scraper (the object `createScreenScraperScraper` returns in TS).
pub struct ScreenScraperScraper {
    base_url: String,
    softname: String,
    limiter: Arc<RateLimiter>,
    log: Logger,
    /// One slot until ssuser.maxthreads says otherwise; mediaJeu.php downloads share it (docs/research 3.6: 429).
    gate: Arc<Gate>,
    /// The records of the last searches by game id, oldest first.
    cache: Mutex<IndexMap<String, SsGame>>,
}

pub fn create_screen_scraper_scraper(options: ScreenScraperOptions) -> ScreenScraperScraper {
    ScreenScraperScraper {
        base_url: options
            .base_url
            .as_deref()
            .unwrap_or(SCREENSCRAPER_BASE_URL)
            .trim_end_matches('/')
            .to_string(),
        softname: options
            .softname
            .unwrap_or_else(|| SCREENSCRAPER_SOFTNAME.to_string()),
        limiter: options
            .limiter
            .unwrap_or_else(|| Arc::new(RateLimiter::new(1.0, 1.0))),
        log: options
            .log
            .unwrap_or_else(|| create_logger("scrapers:screenscraper")),
        gate: Arc::new(Gate::new(1)),
        cache: Mutex::new(IndexMap::new()),
    }
}

impl ScreenScraperScraper {
    fn remember(&self, id: &str, jeu: &SsGame) {
        let mut cache = self.cache.lock();
        cache.shift_remove(id);
        cache.insert(id.to_string(), jeu.clone());
        if cache.len() > CACHE_SIZE {
            cache.shift_remove_index(0);
        }
    }

    fn creds(settings: &Settings) -> Creds {
        let s = &settings.scrapers.screenscraper;
        Creds {
            dev_id: js_trim(&s.dev_id).to_string(),
            dev_password: js_trim(&s.dev_password).to_string(),
            user: js_trim(&s.user).to_string(),
            password: s.password.clone(),
        }
    }

    fn prefs(settings: &Settings) -> MapScreenScraperGameOptions {
        let c = Self::creds(settings);
        let (ssid, sspassword) = if !c.user.is_empty() && !c.password.is_empty() {
            (Some(c.user), Some(c.password))
        } else {
            (None, None)
        };
        MapScreenScraperGameOptions {
            region: settings.scrapers.region.as_str().to_string(),
            language: settings.scrapers.language.as_str().to_string(),
            ssid,
            sspassword,
        }
    }

    async fn call(
        &self,
        settings: &Settings,
        endpoint: &str,
        params: Vec<(&'static str, QueryValue)>,
    ) -> anyhow::Result<SsResponseBody> {
        let c = Self::creds(settings);
        if c.dev_id.is_empty() || c.dev_password.is_empty() {
            return Err(HttpError::new(
                format!("{SERVICE}: developer credentials not configured"),
                HttpErrorInfo {
                    status: 403,
                    url: self.base_url.clone(),
                    ..Default::default()
                },
            )
            .into());
        }
        let mut query: Vec<(&str, QueryValue)> = vec![
            ("devid", c.dev_id.into()),
            ("devpassword", c.dev_password.into()),
            ("softname", self.softname.as_str().into()),
            ("output", "json".into()),
        ];
        if !c.user.is_empty() && !c.password.is_empty() {
            query.push(("ssid", c.user.as_str().into()));
            query.push(("sspassword", c.password.into()));
        }
        query.extend(params);
        let url = build_url(&format!("{}/{endpoint}", self.base_url), &query)?;
        let options = HttpOptions {
            limiter: Some(self.limiter.clone() as Arc<dyn Limiter>),
            gate: Some(self.gate.clone()),
            log: Some(self.log.clone()),
            timeout_ms: Some(30_000),
            ..Default::default()
        };
        let raw = match http_json::<Value>(&url, None, options).await {
            Ok(raw) => raw,
            Err(err) => {
                return Err(match err.downcast::<HttpError>() {
                    Ok(http) => service_error(SERVICE, &http, Some(&describe)).into(),
                    Err(other) => other,
                })
            }
        };
        // PORT-NOTE: a body that is JSON but no object reads as an empty response (a `null` one threw in TS).
        let body = <SsResponse as lenient::Lenient>::read(raw)
            .and_then(|body| body.response)
            .unwrap_or_default();
        if let Some(ssuser) = &body.ssuser {
            if !c.user.is_empty() && ssuser.niveau.as_deref() == Some("0") {
                return Err(HttpError::new(
                    format!("{SERVICE}: invalid user name or password"),
                    HttpErrorInfo {
                        status: 401,
                        url,
                        ..Default::default()
                    },
                )
                .into());
            }
            let threads = ssuser.maxthreads.as_deref().map_or(f64::NAN, js_number);
            if threads >= 1.0 {
                self.gate.set_capacity(threads.min(MAX_THREADS) as usize);
            }
            self.log.debug(format!(
                "ScreenScraper quota: {}/{} requests today, {} threads",
                ssuser.requeststoday.as_deref().unwrap_or("?"),
                ssuser.maxrequestsperday.as_deref().unwrap_or("?"),
                ssuser.maxthreads.as_deref().unwrap_or("?")
            ));
        }
        Ok(body)
    }

    fn to_candidate(&self, jeu: &SsGame, settings: &Settings) -> Option<MetadataCandidate> {
        let id = jeu.id.as_deref().filter(|id| !id.is_empty())?;
        if is_not_game(jeu) {
            return None;
        }
        let p = Self::prefs(settings);
        let name_regions = chain(&p.region, &NAME_REGIONS);
        let title = region_text(jeu.noms.as_deref(), &name_regions)?;
        if NOT_GAME_TITLE.is_match(&title) {
            return None;
        }
        self.remember(id, jeu);
        let systeme = jeu.systeme.as_ref();
        Some(MetadataCandidate {
            scraper: ScraperId::Screenscraper,
            external_id: id.to_string(),
            title,
            by_id: None,
            alt_titles: None,
            release_date: normalize_date(
                region_text(jeu.dates.as_deref(), &name_regions).as_deref(),
            ),
            platform: systeme
                .and_then(|s| s.text.clone())
                .filter(|text| !text.is_empty()),
            platform_ids: systeme
                .and_then(|s| s.id.as_deref())
                .and_then(js_parse_int)
                .map(|system_id| vec![system_id]),
            cover: pick_media(
                jeu.medias.as_deref(),
                &["box-2D"],
                &chain(&p.region, &MEDIA_REGIONS),
            )
            .map(|url| media_url(url, &p)),
        })
    }

    /// Hashes of the ROM file when it is a regular file of at most MAX_HASH_BYTES (m3u playlists are never hashed).
    async fn rom_identity(&self, game: &Game) -> Option<FileHashes> {
        let rom_path = game.rom_path.as_deref().filter(|path| !path.is_empty())?;
        let is_playlist = Path::new(rom_path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("m3u"));
        if is_playlist {
            return None;
        }
        let st = stat_safe(rom_path).await?;
        if !st.is_file() || st.len() == 0 || st.len() > MAX_HASH_BYTES {
            return None;
        }
        let hashes = hash_file(
            rom_path,
            HashFileOptions {
                max_bytes: Some(MAX_HASH_BYTES),
            },
        )
        .await;
        if hashes.is_none() {
            self.log.warn(format!("could not hash {rom_path}"));
        }
        hashes
    }

    /// The game ScreenScraper knows this very file as; `None`: none, or the file has no hashes to ask with.
    async fn search_by_hash(
        &self,
        game: &Game,
        settings: &Settings,
        systemeid: Option<i64>,
    ) -> anyhow::Result<Option<MetadataCandidate>> {
        let Some(identity) = self.rom_identity(game).await else {
            return Ok(None);
        };
        let Some(romnom) = rom_file_name(game) else {
            return Ok(None);
        };
        let params = vec![
            ("systemeid", systemeid.into()),
            ("romtype", "rom".into()),
            ("romnom", romnom.as_str().into()),
            ("romtaille", identity.size.into()),
            ("crc", identity.crc32.into()),
            ("md5", identity.md5.as_str().into()),
            ("sha1", identity.sha1.into()),
        ];
        let body = match self.call(settings, "jeuInfos.php", params).await {
            Ok(body) => body,
            Err(err) if is_not_found(&err) => {
                self.log.debug(format!(
                    "no ScreenScraper game for {romnom} by hash; searching by name"
                ));
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let Some(jeu) = body.jeu else {
            return Ok(None);
        };
        let Some(mut candidate) = self.to_candidate(&jeu, settings) else {
            return Ok(None);
        };
        let exact = jeu
            .rom
            .and_then(|rom| rom.rommd5)
            .is_some_and(|md5| md5.to_lowercase() == identity.md5);
        self.log.debug(format!(
            "ScreenScraper identified {romnom} as game {} ({})",
            candidate.external_id,
            if exact { "hash match" } else { "name match" }
        ));
        // A name match (no hash) is still ScreenScraper's pick for this very file.
        candidate.by_id = Some(true);
        Ok(Some(candidate))
    }
}

#[async_trait]
impl Scraper for ScreenScraperScraper {
    fn id(&self) -> ScraperId {
        ScraperId::Screenscraper
    }

    fn is_configured(&self, settings: &Settings) -> bool {
        let c = Self::creds(settings);
        !c.dev_id.is_empty() && !c.dev_password.is_empty()
    }

    fn media_policy(&self) -> Option<MediaPolicy> {
        Some(MediaPolicy {
            gate: Some(self.gate.clone()),
            limiter: Some(self.limiter.clone()),
            ..Default::default()
        })
    }

    async fn search(
        &self,
        game: &Game,
        settings: &Settings,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        let systemeid =
            platform_id_for(PlatformScraper::Screenscraper, &platform_key_for_game(game));
        if query.is_none_or(str::is_empty) {
            if let Some(candidate) = self.search_by_hash(game, settings, systemeid).await? {
                return Ok(vec![candidate]);
            }
        }
        let name = search_name_for(game, query);
        if name.is_empty() {
            return Ok(Vec::new());
        }
        let params = vec![("recherche", name.into()), ("systemeid", systemeid.into())];
        match self.call(settings, "jeuRecherche.php", params).await {
            Ok(body) => {
                // Every record is mapped (and so remembered) before the list is cut.
                let mut candidates: Vec<MetadataCandidate> = body
                    .jeux
                    .iter()
                    .flatten()
                    .filter_map(|jeu| self.to_candidate(jeu, settings))
                    .collect();
                candidates.truncate(MAX_CANDIDATES);
                Ok(candidates)
            }
            Err(err) if is_not_found(&err) => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    async fn fetch(
        &self,
        game: &Game,
        candidate: &MetadataCandidate,
        settings: &Settings,
        _kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        let id = candidate.external_id.as_str();
        let cached = self.cache.lock().get(id).cloned();
        let jeu = match cached {
            Some(jeu) => jeu,
            None => {
                let systemeid =
                    platform_id_for(PlatformScraper::Screenscraper, &platform_key_for_game(game));
                let params = vec![
                    ("gameid", id.into()),
                    ("systemeid", systemeid.into()),
                    ("romnom", rom_file_name(game).into()),
                ];
                let body = self.call(settings, "jeuInfos.php", params).await?;
                let Some(jeu) = body.jeu.filter(|jeu| jeu.id.is_some()) else {
                    return Err(HttpError::new(
                        format!("{SERVICE}: game {id} not found"),
                        HttpErrorInfo {
                            status: 404,
                            url: self.base_url.clone(),
                            ..Default::default()
                        },
                    )
                    .into());
                };
                self.remember(id, &jeu);
                jeu
            }
        };
        Ok(map_screen_scraper_game(&jeu, &Self::prefs(settings)))
    }
}

pub static SCREEN_SCRAPER_SCRAPER: LazyLock<Arc<ScreenScraperScraper>> = LazyLock::new(|| {
    Arc::new(create_screen_scraper_scraper(
        ScreenScraperOptions::default(),
    ))
});
