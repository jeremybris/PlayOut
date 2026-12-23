// Game Mag Ratings (https://neurocontrarian.github.io/game-mag-ratings/, by neurocontrarian): period magazine review
// scores of console and computer games, from UVL (uvlist.net and its contributors, adapted, CC BY-NC 4.0). Its "Final
// Score" is the review score of ROM games (review_scores.rs), IGDB's rating being the backup when it has none.
//
// The site is one static JSON file (data/uvl.json, about 8 MB). It is downloaded into userData/gmr-cache only when a
// review-scores pass has ROM games to look up, revalidated (ETag / If-Modified-Since) at most once a day, and turned
// into a compact index (platform + normalised title, alternative names included); the file's text and its parsed
// object are let go at once, the index after a quiet spell (or when the window is parked).
//
// The Final Score is the site's own, in its default Metacritic mode ('replace'): a table row is one (platform, name,
// release date); when it has fewer than `minReviews` magazine reviews and a Metacritic one, Metacritic's score alone
// counts, else the magazine reviews alone; Final Score = (average + median) / 2 of the scores counted.
//
// Matching is conservative (a wrong score is worse than none): the game's title (the user's override first), with a
// No-Intro "Name, The - Subtitle" article moved to the front, must equal a name or an alternative name of a row on one
// of the game's GMR platforms once normalised; then with roman numerals read as numbers; then without edition words.
// Two different games sharing that key is no match, nor is a same-named row released more than three years away.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::{
    Game, GameMetadataReviewScore, GameMetadataReviewScoreSource, SourceId,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::task::JoinHandle;

use super::hltb::{normalize_title, strip_edition};
use super::platform_ids::platform_key_for_game;
use crate::logger::Logger;
use crate::recomp::http_cache::{
    cached_fetch, CachedFetchDeps, CachedFetchOptions, CachedFrom, Fetch, Now,
};
use crate::util::text::{clean_rom_title, js_trim};

pub use playout_shared::gmr::{GMR_DATA_URL, GMR_SITE_URL};

/// The data file is revalidated (ETag / If-Modified-Since) at most this often.
pub const GMR_REVALIDATE_MS: i64 = 24 * 60 * 60 * 1000;
/// The index is let go after this long without a lookup.
pub const GMR_IDLE_MS: u64 = 10 * 60 * 1000;
/// No new download attempt this long after one failed.
pub const GMR_RETRY_AFTER_FAILURE_MS: i64 = 30 * 60 * 1000;
/// A same-named row released further from the game's year than this is another game (a remake, a port years later).
pub const GMR_MAX_YEAR_GAP: i64 = 3;
const DOWNLOAD_TIMEOUT_MS: u64 = 180_000;

/// `GmrData.games`: one entry per game, column by column.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GmrDataGames {
    #[serde(deserialize_with = "de_indexes")]
    pub id: Vec<i64>,
    #[serde(deserialize_with = "de_indexes")]
    pub n: Vec<i64>,
    #[serde(deserialize_with = "de_indexes")]
    pub p: Vec<i64>,
    #[serde(deserialize_with = "de_numbers")]
    pub d: Vec<Option<i64>>,
    #[serde(deserialize_with = "de_numbers")]
    pub y: Vec<Option<i64>>,
}

/// `GmrData.reviews`: the reviews of game `i` are `off[i]..off[i + 1]` of `m` (magazine) and `s` (score).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GmrDataReviews {
    #[serde(deserialize_with = "de_offsets")]
    pub off: Vec<i64>,
    #[serde(deserialize_with = "de_indexes")]
    pub m: Vec<i64>,
    /// NaN: no number in the file (not counted).
    #[serde(deserialize_with = "de_scores")]
    pub s: Vec<f64>,
}

/// The part of uvl.json read here (everything else is ignored).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GmrData {
    #[serde(deserialize_with = "de_platforms")]
    pub platforms: Vec<(String, String)>,
    #[serde(deserialize_with = "de_names")]
    pub names: Vec<String>,
    #[serde(deserialize_with = "de_names")]
    pub altnames: Vec<String>,
    pub games: GmrDataGames,
    pub reviews: GmrDataReviews,
    #[serde(
        default,
        deserialize_with = "de_alt",
        skip_serializing_if = "Option::is_none"
    )]
    pub alt: Option<IndexMap<String, Vec<i64>>>,
    #[serde(
        default,
        deserialize_with = "de_aggregators",
        skip_serializing_if = "Option::is_none"
    )]
    pub aggregators: Option<Vec<i64>>,
    #[serde(
        default,
        deserialize_with = "de_min_reviews",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_reviews: Option<i64>,
}

// The original only checked that the columns are arrays (`checkData`): one odd entry (null, 1990.0, a text) spoiled its
// own row at most, never the file. The readers below keep that.

/// A whole number of the file, also when it is written with a fraction (1990.0); None for anything else.
fn whole_number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0)
            .map(|f| f as i64)
    })
}

/// A column that may have gaps.
fn de_numbers<'de, D>(deserializer: D) -> Result<Vec<Option<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<Value>::deserialize(deserializer)?;
    Ok(raw.iter().map(whole_number).collect())
}

/// A column of ids or indexes into another list: an entry that is none reads as -1, which points at nothing.
fn de_indexes<'de, D>(deserializer: D) -> Result<Vec<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<Value>::deserialize(deserializer)?;
    Ok(raw
        .iter()
        .map(|value| whole_number(value).unwrap_or(-1))
        .collect())
}

/// Where each game's reviews begin and end.
/// PORT-NOTE: an entry that is no whole number fails the read (JS gave the games around it a wrong set of reviews).
fn de_offsets<'de, D>(deserializer: D) -> Result<Vec<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<Value>::deserialize(deserializer)?;
    raw.iter()
        .map(|value| {
            whole_number(value)
                .ok_or_else(|| serde::de::Error::custom("a review offset is no number"))
        })
        .collect()
}

/// A list of names: an entry that is no text reads as "", which is never looked up.
fn de_names<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<Value>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|value| match value {
            Value::String(name) => name,
            _ => String::new(),
        })
        .collect())
}

/// `data.alt?.[i] ?? []`: a game's alternative names; a game whose entry is no list has none.
fn de_alt<'de, D>(deserializer: D) -> Result<Option<IndexMap<String, Vec<i64>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Value::Object(raw) = Value::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(Some(
        raw.iter()
            .filter_map(|(game, names)| {
                let names = names.as_array()?;
                Some((
                    game.clone(),
                    names.iter().filter_map(whole_number).collect(),
                ))
            })
            .collect(),
    ))
}

/// `data.aggregators ?? []`.
fn de_aggregators<'de, D>(deserializer: D) -> Result<Option<Vec<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Value::deserialize(deserializer)?;
    Ok(raw
        .as_array()
        .map(|ids| ids.iter().filter_map(whole_number).collect()))
}

/// `data.minReviews`: fewer reviews than 2.5 are fewer than 3.
fn de_min_reviews<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Value::deserialize(deserializer)?;
    Ok(raw.as_f64().map(|n| n.ceil() as i64))
}

/// The score column: an entry that is no number is one score left out, not a broken file.
fn de_scores<'de, D>(deserializer: D) -> Result<Vec<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<Value>::deserialize(deserializer)?;
    Ok(raw
        .iter()
        .map(|score| score.as_f64().unwrap_or(f64::NAN))
        .collect())
}

/// The platform list: each entry's first two items (the name the rows go by, then another), whatever follows them.
/// An entry that is not a list, or whose name is no text, reads as "": its rows are left out.
fn de_platforms<'de, D>(deserializer: D) -> Result<Vec<(String, String)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<Value>::deserialize(deserializer)?;
    let text = |entry: &Value, i: usize| -> String {
        entry
            .get(i)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    Ok(raw
        .iter()
        .map(|entry| (text(entry, 0), text(entry, 1)))
        .collect())
}

/// One table row of the site (platform, name, release date) with its Final Score.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GmrRow {
    /// The row's GMR platform name ('SNES', 'Mega Drive').
    pub platform: String,
    /// Index into `names` (tells two different games of one key apart).
    pub name: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    /// (average + median) / 2, unrounded (0-100).
    pub score: f64,
    /// Reviews counted.
    pub count: i64,
    /// The uvlist.net id of the row's first game.
    pub uvl_id: i64,
}

/// One entry of [`GmrIndex::by_key`]: a row, and whether the key is the row's own name (not an alternative name).
/// Rows are compared by identity (`Arc::ptr_eq`), as in the original.
#[derive(Debug, Clone)]
pub struct GmrIndexHit {
    pub row: Arc<GmrRow>,
    pub primary: bool,
}

#[derive(Debug, Clone, Default)]
pub struct GmrIndex {
    /// `${gmrPlatform}|${tier}:${key}` -> rows; tier 'e' exact, 'r' roman numerals as numbers, 's' edition-stripped.
    pub by_key: HashMap<String, Vec<GmrIndexHit>>,
    pub rows: i64,
}

#[async_trait]
pub trait GmrSource: Send + Sync {
    /// The index, downloading or revalidating the data when due; None when it could not be read (nothing stamped).
    async fn get(&self) -> Option<Arc<GmrIndex>>;
    /// Let the index go now (the window is parked); the next get() reads the cached file again.
    fn trim(&self);
    fn dispose(&self);
}

/// PlayOut system id -> GMR platforms, the preferred first. Every id is listed (no aliases are resolved); systems GMR
/// does not have are left out and go straight to IGDB.
pub static GMR_PLATFORMS: LazyLock<IndexMap<&'static str, &'static [&'static str]>> =
    LazyLock::new(|| {
        let table: &[(&[&'static str], &'static [&'static str])] = &[
            (&["nes", "famicom"], &["NES"]),
            (&["fds"], &["Famicom Disk System"]),
            (&["snes", "sfc", "snesna"], &["SNES"]),
            (&["n64", "n64dd"], &["N64"]),
            (&["gc"], &["GameCube"]),
            (&["wii"], &["Wii"]),
            (&["wiiu"], &["Wii U"]),
            (&["switch"], &["Switch"]),
            (&["switch2"], &["Switch 2"]),
            (&["gb", "sgb"], &["GB"]),
            (&["gbc"], &["GBC", "GB"]),
            (&["gba"], &["GBA"]),
            (&["nds"], &["Nintendo DS"]),
            (&["n3ds"], &["3DS"]),
            (&["virtualboy"], &["Virtual Boy"]),
            (&["mastersystem", "mark3"], &["Master System"]),
            (&["sg-1000", "multivision"], &["SG-1000"]),
            (&["genesis", "megadrive", "megadrivejp"], &["Mega Drive"]),
            (&["segacd", "megacd", "megacdjp"], &["Mega-CD"]),
            (&["sega32x", "sega32xjp", "sega32xna"], &["32X"]),
            (&["saturn", "saturnjp"], &["Saturn"]),
            (&["dreamcast"], &["Dreamcast"]),
            (&["gamegear"], &["Game Gear"]),
            (&["psx"], &["PS"]),
            (&["ps2"], &["PS2"]),
            (&["ps3"], &["PS3"]),
            (&["ps4"], &["PS4"]),
            (&["ps5"], &["PS5"]),
            (&["psp"], &["PSP"]),
            (&["psvita"], &["PS Vita"]),
            (&["xbox"], &["Xbox"]),
            (&["xbox360"], &["X360"]),
            (&["xboxone"], &["Xbox One"]),
            (&["pcengine", "tg16"], &["PC Engine"]),
            (&["pcenginecd", "tg-cd"], &["PC Engine CD"]),
            (&["supergrafx"], &["Supergrafx", "PC Engine"]),
            (&["pcfx"], &["PC-FX"]),
            (&["neogeo"], &["Neo-Geo", "Arcade"]),
            (&["neogeocd", "neogeocdjp"], &["Neo-Geo"]),
            (&["ngp", "ngpc"], &["Neo Geo Pocket Color"]),
            (
                &["arcade", "mame", "mame-advmame", "fba", "fbneo"],
                &["Arcade", "Neo-Geo"],
            ),
            (
                &[
                    "cps",
                    "cps1",
                    "cps2",
                    "cps3",
                    "model2",
                    "model3",
                    "naomi",
                    "naomi2",
                    "naomigd",
                    "atomiswave",
                    "stv",
                    "triforce",
                    "type-x",
                    "consolearcade",
                    "pcarcade",
                    "daphne",
                    "laserdisc",
                ],
                &["Arcade"],
            ),
            (&["atari2600"], &["Atari 2600"]),
            (&["atari5200"], &["Atari 5200"]),
            (&["atari7800"], &["Atari 7800"]),
            (&["atari800", "atarixe"], &["Atari 400/800"]),
            (&["atarijaguar", "atarijaguarcd"], &["Jaguar"]),
            (&["atarilynx"], &["Lynx"]),
            (&["atarist"], &["Atari ST", "Atari Falcon"]),
            (&["3do"], &["3DO"]),
            (&["colecovision"], &["ColecoVision"]),
            (&["adam"], &["Coleco Adam"]),
            (&["intellivision"], &["Intellivision"]),
            (&["vectrex"], &["Vectrex"]),
            (&["odyssey2", "videopac"], &["Odyssey2", "G7400"]),
            (&["arcadia"], &["Arcadia 2001"]),
            (&["astrocde"], &["Astrocade"]),
            (&["cdimono1"], &["CD-I"]),
            (&["wonderswan"], &["WonderSwan"]),
            (&["wonderswancolor"], &["WonderSwan Color", "WonderSwan"]),
            (&["gamecom"], &["Tiger Game.COM"]),
            (&["ngage", "symbian"], &["N-Gage"]),
            (&["j2me"], &["Mobile"]),
            (&["android", "androidgames"], &["Android"]),
            (&["amiga", "amiga600"], &["Amiga", "Amiga AGA"]),
            (&["amiga1200"], &["Amiga AGA", "Amiga"]),
            (&["amigacd32"], &["Amiga CD32"]),
            (&["amstradcpc"], &["Amstrad CPC"]),
            (&["apple2"], &["Apple II"]),
            (&["apple2gs"], &["Apple IIGS"]),
            (&["archimedes"], &["Archimedes"]),
            (&["bbcmicro"], &["BBC"]),
            (&["electron"], &["Electron"]),
            (&["c64"], &["C64", "C128"]),
            (&["plus4"], &["C16/Plus4"]),
            (&["vic20"], &["VIC-20"]),
            (&["coco"], &["Tandy Coco"]),
            (&["trs-80"], &["TRS-80"]),
            (&["dragon32", "tanodragon"], &["Dragon32"]),
            (&["fmtowns"], &["FM Towns"]),
            (&["msx", "msx1"], &["MSX"]),
            (&["msx2", "msxturbor"], &["MSX2", "MSX"]),
            (&["oric"], &["Oric"]),
            (&["samcoupe"], &["SAM"]),
            (&["moto", "to8"], &["Thomson"]),
            (&["ti99"], &["TI99"]),
            (&["zx81"], &["ZX 81"]),
            (&["zxspectrum"], &["ZX Spectrum"]),
            (&["dos"], &["MS-DOS"]),
            (&["windows3x"], &["Win3.1"]),
            (&["macintosh"], &["Mac OS Classic"]),
        ];
        let mut out: IndexMap<&'static str, &'static [&'static str]> = IndexMap::new();
        for (ids, platforms) in table {
            for id in ids.iter() {
                out.insert(*id, *platforms);
            }
        }
        out
    });

static GMR_PLATFORM_NAMES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    GMR_PLATFORMS
        .values()
        .flat_map(|platforms| platforms.iter().copied())
        .collect()
});

/// A hack, homebrew, unlicensed or pirate dump: never shown the original game's magazine score.
static HACK_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(?:hack|homebrew|aftermarket|pirate|unl)(?-u:\b)")
        .expect("a valid pattern")
});
/// GoodTools' hack flags: [h], [h1], [h1C], [hI], [hM04] (lower-case h; "HK" is Hong Kong).
static HACK_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^h(?:[0-9]+[A-Za-z]*[0-9]*|[A-Z][A-Za-z0-9]*)?$").expect("a valid pattern")
});
static YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{4})").expect("a valid pattern"));
/// "Name, The - Subtitle" / "Name, The: Subtitle" / "Name, The".
static TRAILING_ARTICLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.+?),\s*(The|A|An)(?-u:\b)(\s+-\s+.*|:.*)?$").expect("a valid pattern")
});

/// `String(n)` of a JSON number: whole numbers without a fraction, as JavaScript writes them.
fn js_number_text(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    match n.as_f64() {
        Some(f) if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 => (f as i64).to_string(),
        Some(f) => f.to_string(),
        None => "NaN".to_string(),
    }
}

/// `String(value ?? '')` of a free-form value.
fn js_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => js_number_text(n),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| js_string(Some(item)))
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

/// JavaScript's truthiness of a free-form value.
fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn extra_of<'a>(game: &'a Game, key: &str) -> Option<&'a Value> {
    game.extra.as_ref().and_then(|extra| extra.get(key))
}

fn is_hack(tags: Option<&Value>) -> bool {
    js_string(tags)
        .split(',')
        .map(js_trim)
        .any(|t| HACK_WORD.is_match(t) || HACK_FLAG.is_match(t))
}

fn title_of(game: &Game) -> String {
    let overridden = game
        .user
        .title_override
        .as_deref()
        .map(js_trim)
        .unwrap_or("");
    if !overridden.is_empty() {
        return overridden.to_string();
    }
    js_trim(&game.title).to_string()
}

fn year_of(release_date: Option<&str>) -> Option<i64> {
    let m = YEAR.captures(release_date?)?;
    m[1].parse::<i64>().ok()
}

/// Roman numerals as numbers, word by word; never "x" ("Mega Man X" is not "Mega Man 10") nor "i".
fn roman(word: &str) -> Option<&'static str> {
    Some(match word {
        "ii" => "2",
        "iii" => "3",
        "iv" => "4",
        "v" => "5",
        "vi" => "6",
        "vii" => "7",
        "viii" => "8",
        "ix" => "9",
        _ => return None,
    })
}

pub fn roman_numbers(normalized: &str) -> String {
    normalized
        .split(' ')
        .map(|w| roman(w).unwrap_or(w))
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    /// 'e': exact.
    Exact,
    /// 'r': roman numerals as numbers.
    Roman,
    /// 's': edition-stripped.
    Stripped,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Tier::Exact => "e",
            Tier::Roman => "r",
            Tier::Stripped => "s",
        }
    }
}

const TIERS: [Tier; 3] = [Tier::Exact, Tier::Roman, Tier::Stripped];

fn key_of(tier: Tier, title: &str) -> String {
    let e = normalize_title(title);
    if e.is_empty() {
        return String::new();
    }
    match tier {
        Tier::Exact => e,
        Tier::Roman => roman_numbers(&e),
        Tier::Stripped => strip_edition(&e),
    }
}

/// The site's median: numeric order; an even count gives the mean of the two middle values.
fn median(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    let h = n >> 1;
    if n % 2 == 1 {
        sorted[h]
    } else {
        (sorted[h - 1] + sorted[h]) / 2.0
    }
}

/// Final Score = (average + median) / 2 of the scores counted; None for none.
pub fn gmr_final_score(scores: &[f64]) -> Option<f64> {
    if scores.is_empty() {
        return None;
    }
    let mut a = scores.to_vec();
    a.sort_by(|x, y| x.total_cmp(y));
    let avg = a.iter().sum::<f64>() / a.len() as f64;
    Some((avg + median(&a)) / 2.0)
}

const BAD_FORMAT: &str = "the Game Mag Ratings data is not in the expected format";

/// Fails when the file does not look like the site's data (a broken download counts as a failure).
///
/// PORT-NOTE: the original also checked that every column is an array; here the type says so, and that part of the
/// check is made when the file is read ([`parse_gmr_data`]).
fn check_data(data: &GmrData) -> anyhow::Result<()> {
    if data.reviews.off.len() != data.games.id.len() + 1 {
        bail!(BAD_FORMAT);
    }
    Ok(())
}

/// `JSON.parse(body) as GmrData`, with the shape check of the original's `checkData`: text that is no JSON fails
/// with the parser's error, JSON of another shape with the "not in the expected format" error.
pub fn parse_gmr_data(body: &str) -> anyhow::Result<GmrData> {
    match serde_json::from_str::<GmrData>(body) {
        Ok(data) => Ok(data),
        Err(err) if err.is_data() => Err(anyhow!(BAD_FORMAT)),
        Err(err) => Err(err.into()),
    }
}

fn at<T: Copy>(list: &[T], index: i64) -> Option<T> {
    usize::try_from(index)
        .ok()
        .and_then(|i| list.get(i))
        .copied()
}

/// `${value}` of a column entry that may be missing.
fn text_or_undefined(value: Option<i64>) -> String {
    value.map_or_else(|| "undefined".to_string(), |v| v.to_string())
}

struct RowWithGames {
    row: GmrRow,
    games: Vec<usize>,
}

/// The site's table rows with their games (indexes into `games`).
fn rows_with_games(data: &GmrData) -> anyhow::Result<Vec<RowWithGames>> {
    check_data(data)?;
    let g = &data.games;
    let r = &data.reviews;
    // `data.minReviews || 3`
    let min_rev = data.min_reviews.filter(|n| *n != 0).unwrap_or(3);
    let is_meta: HashSet<i64> = data
        .aggregators
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .copied()
        .collect();
    let mut groups: IndexMap<String, Vec<usize>> = IndexMap::new();
    for i in 0..g.id.len() {
        // The site's row: (platform, name, release date); every unknown date is one value.
        let date = match g.d.get(i) {
            Some(Some(d)) => d.to_string(),
            _ => "null".to_string(),
        };
        let key = format!(
            "{}|{}|{}",
            text_or_undefined(g.p.get(i).copied()),
            text_or_undefined(g.n.get(i).copied()),
            date
        );
        groups.entry(key).or_default().push(i);
    }
    let mut out: Vec<RowWithGames> = Vec::new();
    for games in groups.into_values() {
        let mut mags: Vec<f64> = Vec::new();
        let mut metas: Vec<f64> = Vec::new();
        for &i in &games {
            let (Some(from), Some(to)) = (r.off.get(i).copied(), r.off.get(i + 1).copied()) else {
                continue;
            };
            // Nothing is read outside the score column, however far a broken offset points.
            for k in from.max(0)..to.min(r.s.len() as i64) {
                let Some(score) = at(&r.s, k).filter(|score| !score.is_nan()) else {
                    continue;
                };
                let meta = at(&r.m, k).is_some_and(|m| is_meta.contains(&m));
                if meta {
                    metas.push(score);
                } else {
                    mags.push(score);
                }
            }
        }
        // 'replace': fewer than minReviews magazine reviews and a Metacritic one -> Metacritic alone; else magazines
        // only.
        let counted = if !metas.is_empty() && (mags.len() as i64) < min_rev {
            metas
        } else {
            mags
        };
        let Some(score) = gmr_final_score(&counted) else {
            continue;
        };
        let first = games[0];
        let platform =
            g.p.get(first)
                .and_then(|p| usize::try_from(*p).ok())
                .and_then(|p| data.platforms.get(p))
                .map(|platform| platform.0.clone())
                .filter(|platform| !platform.is_empty());
        let Some(platform) = platform else {
            continue;
        };
        let year = g.y.get(first).copied().flatten().filter(|y| *y > 0);
        out.push(RowWithGames {
            row: GmrRow {
                platform,
                // PORT-NOTE: a game without a name entry (JS: undefined) gets -1, which is no name either.
                name: g.n.get(first).copied().unwrap_or(-1),
                year,
                score,
                count: counted.len() as i64,
                uvl_id: g.id[first],
            },
            games,
        });
    }
    Ok(out)
}

/// The site's table rows (platform, name, release date) with their Final Scores ('replace' Metacritic mode).
pub fn gmr_rows(data: &GmrData) -> anyhow::Result<Vec<GmrRow>> {
    Ok(rows_with_games(data)?.into_iter().map(|r| r.row).collect())
}

/// The lookup index of the rows on the platforms PlayOut maps (the caller drops the parsed data afterwards).
pub fn build_gmr_index(data: &GmrData) -> anyhow::Result<GmrIndex> {
    let mut by_key: HashMap<String, Vec<GmrIndexHit>> = HashMap::new();
    let mut rows: i64 = 0;
    let mut add = |platform: &str, title: Option<&String>, row: &Arc<GmrRow>, primary: bool| {
        let Some(title) = title.filter(|t| !t.is_empty()) else {
            return;
        };
        for tier in TIERS {
            let key = key_of(tier, title);
            if key.is_empty() {
                continue;
            }
            let list = by_key
                .entry(format!("{platform}|{}:{key}", tier.as_str()))
                .or_default();
            if !list
                .iter()
                .any(|h| Arc::ptr_eq(&h.row, row) && h.primary == primary)
            {
                list.push(GmrIndexHit {
                    row: Arc::clone(row),
                    primary,
                });
            }
        }
    };
    for RowWithGames { row, games } in rows_with_games(data)? {
        if !GMR_PLATFORM_NAMES.contains(row.platform.as_str()) {
            continue;
        }
        rows += 1;
        let row = Arc::new(row);
        let name = usize::try_from(row.name)
            .ok()
            .and_then(|n| data.names.get(n));
        add(&row.platform, name, &row, true);
        for i in games {
            let alts = data.alt.as_ref().and_then(|alt| alt.get(&i.to_string()));
            for a in alts.map(Vec::as_slice).unwrap_or(&[]) {
                let alt_name = usize::try_from(*a).ok().and_then(|a| data.altnames.get(a));
                add(&row.platform, alt_name, &row, false);
            }
        }
    }
    Ok(GmrIndex { by_key, rows })
}

/// The GMR platforms of a game, the preferred first; [] when unmapped.
pub fn gmr_platforms_for(game: &Game) -> &'static [&'static str] {
    if let Some(platforms) = GMR_PLATFORMS
        .get(platform_key_for_game(game).as_str())
        .copied()
    {
        return platforms;
    }
    let by_id = js_trim(&game.platform_id).to_lowercase();
    GMR_PLATFORMS.get(by_id.as_str()).copied().unwrap_or(&[])
}

/// Whether a game takes Game Mag Ratings' Final Score: a ROM game of a mapped platform, not a hack, not a host's.
pub fn gmr_eligible(game: &Game) -> bool {
    game.source == SourceId::Rom
        && game.remote.is_none()
        && !js_truthy(extra_of(game, "recompOnly"))
        && !is_hack(extra_of(game, "tags"))
        && !title_of(game).is_empty()
        && !gmr_platforms_for(game).is_empty()
}

/// The titles a game is looked up by: its title (the user's override first); with a No-Intro article moved to the
/// front ("Legend of Zelda, The - A Link to the Past" -> "The Legend of Zelda - A Link to the Past"); without ROM tags
/// (an override that still carries "(USA)").
pub fn gmr_title_variants(title: &str) -> Vec<String> {
    let t = js_trim(title);
    if t.is_empty() {
        return Vec::new();
    }
    let mut out: IndexSet<String> = IndexSet::new();
    out.insert(t.to_string());
    let moved = TRAILING_ARTICLE.replace(t, "${2} ${1}${3}").into_owned();
    out.insert(moved.clone());
    for v in [t, moved.as_str()] {
        let cleaned = clean_rom_title(v, false).title;
        if !cleaned.is_empty() {
            out.insert(cleaned);
        }
    }
    out.into_iter().collect()
}

/// Of a title's rows: the one of the game's year (within GMR_MAX_YEAR_GAP), else the one with the most reviews.
fn pick_row(rows: &[Arc<GmrRow>], year: Option<i64>) -> Option<Arc<GmrRow>> {
    // [...new Set(rows)]: by identity.
    let mut list: Vec<&Arc<GmrRow>> = Vec::new();
    for row in rows {
        if !list.iter().any(|known| Arc::ptr_eq(known, row)) {
            list.push(row);
        }
    }
    let (first, rest) = list.split_first()?;
    let Some(year) = year else {
        let mut best = *first;
        for &r in rest {
            if r.count > best.count
                || (r.count == best.count && r.year.unwrap_or(9999) < best.year.unwrap_or(9999))
            {
                best = r;
            }
        }
        return Some(Arc::clone(best));
    };
    let gap = |r: &GmrRow| -> f64 {
        match r.year {
            None => f64::INFINITY,
            Some(y) => (y - year).abs() as f64,
        }
    };
    let mut best = *first;
    for &r in rest {
        if gap(r) < gap(best) || (gap(r) == gap(best) && r.count > best.count) {
            best = r;
        }
    }
    if best.year.is_some() && gap(best) > GMR_MAX_YEAR_GAP as f64 {
        return None;
    }
    Some(Arc::clone(best))
}

/// The game's row in the index, or None (no row, two different games of that title, or another year's game).
pub fn match_gmr(game: &Game, index: &GmrIndex) -> Option<GmrRow> {
    let platforms = gmr_platforms_for(game);
    let variants = gmr_title_variants(&title_of(game));
    if platforms.is_empty() || variants.is_empty() {
        return None;
    }
    let year = year_of(game.metadata.release_date.as_deref());
    // A looser tier only when a stricter one found nothing on any of the game's platforms. A platform whose rows of
    // the title are all of another era (another game of that name) passes to the game's next platform (a GBC game
    // listed under GB), never to a looser tier.
    for tier in TIERS {
        let keys: IndexSet<String> = variants
            .iter()
            .map(|v| key_of(tier, v))
            .filter(|k| !k.is_empty())
            .collect();
        if keys.is_empty() {
            continue;
        }
        let mut found = false;
        for platform in platforms {
            let mut hits: Vec<&GmrIndexHit> = keys
                .iter()
                .flat_map(|k| {
                    index
                        .by_key
                        .get(&format!("{platform}|{}:{k}", tier.as_str()))
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                })
                .collect();
            if hits.is_empty() {
                continue;
            }
            found = true;
            let names: HashSet<i64> = hits.iter().map(|h| h.row.name).collect();
            if names.len() > 1 {
                // Two different games share the title: only a game whose own name it is (not an alternative name)
                // is taken.
                let primary: HashSet<i64> = hits
                    .iter()
                    .filter(|h| h.primary)
                    .map(|h| h.row.name)
                    .collect();
                if primary.len() != 1 {
                    return None;
                }
                let only = primary.into_iter().next()?;
                hits.retain(|h| h.row.name == only);
            }
            let rows: Vec<Arc<GmrRow>> = hits.iter().map(|h| Arc::clone(&h.row)).collect();
            if let Some(row) = pick_row(&rows, year) {
                return Some((*row).clone());
            }
        }
        if found {
            return None;
        }
    }
    None
}

/// The review-score record of a GMR row (rounded like every other score).
pub fn gmr_score_record(row: &GmrRow, now_iso: &str, via: &str) -> GameMetadataReviewScore {
    // Math.round: halves go up.
    let rounded = (row.score + 0.5).floor();
    GameMetadataReviewScore {
        source: Some(GameMetadataReviewScoreSource::Gmr),
        score: Some(rounded.clamp(0.0, 100.0)),
        count: Some(row.count),
        gmr_uvl_id: Some(row.uvl_id),
        via: Some(via.to_string()),
        gmr_at: Some(now_iso.to_string()),
        updated_at: Some(now_iso.to_string()),
        ..GameMetadataReviewScore::default()
    }
}

/// Tests: the parse, to count it.
pub type GmrBuild = Arc<dyn Fn(&GmrData) -> anyhow::Result<GmrIndex> + Send + Sync>;

/// What [`create_gmr_source`] takes.
#[derive(Clone)]
pub struct GmrSourceDeps {
    pub dir: PathBuf,
    pub log: Logger,
    pub now: Option<Now>,
    pub fetch: Option<Fetch>,
}

type InFlight = Shared<BoxFuture<'static, Option<Arc<GmrIndex>>>>;

struct SourceState {
    index: Option<Arc<GmrIndex>>,
    checked_at: i64,
    /// None: never (JS: -Infinity).
    failed_at: Option<i64>,
    idle: Option<JoinHandle<()>>,
    in_flight: Option<InFlight>,
    disposed: bool,
    /// Bumped by every release: a load that began before one hands its index to its own caller only, never keeps it.
    generation: u64,
}

impl SourceState {
    fn release(&mut self) {
        self.index = None;
        self.checked_at = 0;
        self.generation += 1;
    }

    fn clear_idle(&mut self) {
        if let Some(idle) = self.idle.take() {
            idle.abort();
        }
    }
}

struct SourceInner {
    deps: GmrSourceDeps,
    build: GmrBuild,
    state: Mutex<SourceState>,
}

impl Drop for SourceInner {
    fn drop(&mut self) {
        self.state.get_mut().clear_idle();
    }
}

impl SourceInner {
    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => chrono::Utc::now().timestamp_millis(),
        }
    }

    fn arm_idle(self: &Arc<Self>, state: &mut SourceState) {
        state.clear_idle();
        let inner: Weak<SourceInner> = Arc::downgrade(self);
        state.idle = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(GMR_IDLE_MS)).await;
            if let Some(inner) = inner.upgrade() {
                let mut state = inner.state.lock();
                state.idle = None;
                state.release();
            }
        }));
    }

    /// The body of the original's `try`: the data through the cache, and the index of it when one is due.
    async fn read(self: &Arc<Self>, started: u64) -> anyhow::Result<Option<Arc<GmrIndex>>> {
        let deps = &self.deps;
        let mut headers: IndexMap<String, String> = IndexMap::new();
        // Android's native fetch bridge: the body is large, allow it more than its default minute.
        headers.insert(
            "x-playout-timeout".to_string(),
            DOWNLOAD_TIMEOUT_MS.to_string(),
        );
        let res = cached_fetch(
            GMR_DATA_URL,
            &CachedFetchDeps {
                dir: deps.dir.clone(),
                fetch: deps.fetch.clone(),
                log: deps.log.clone(),
                signal: None,
                now: deps.now.clone(),
                timeout_ms: Some(DOWNLOAD_TIMEOUT_MS),
            },
            CachedFetchOptions {
                max_age_ms: GMR_REVALIDATE_MS,
                force: None,
                headers: Some(headers),
                not_found_is_error: Some(true),
            },
        )
        .await?;
        let offline = res.from == CachedFrom::Offline;
        let (released, kept) = {
            let mut state = self.state.lock();
            if state.disposed {
                return Ok(None);
            }
            // A stale copy used because the host could not be reached: served, and the host asked again after a
            // while.
            if offline {
                state.failed_at = Some(self.now());
            }
            // Let go (trim(): the window parked, the app paused) while it was read: the pass that asked gets this
            // index, and nothing keeps it after.
            (state.generation != started, state.index.clone())
        };
        let stamp = if offline {
            self.now() - GMR_REVALIDATE_MS + GMR_RETRY_AFTER_FAILURE_MS
        } else {
            self.now()
        };
        if released || kept.is_none() || res.from == CachedFrom::Network {
            if res.body.is_empty() {
                bail!("empty answer");
            }
            // The text and the parsed object go out of scope in there; only the index is kept.
            // PORT-NOTE: parsed and indexed on a blocking thread (the original did it on the main thread), so the
            // 8 MB file does not hold up the runtime.
            let build = Arc::clone(&self.build);
            let body = res.body;
            let built = crate::main_process::spawn_blocking(move || -> anyhow::Result<GmrIndex> {
                let data = parse_gmr_data(&body)?;
                build(&data)
            })
            .await??;
            let built = Arc::new(built);
            deps.log.info(format!(
                "Game Mag Ratings: {} rows indexed ({})",
                built.rows, res.from
            ));
            let mut state = self.state.lock();
            // Also when it was let go while the index was built.
            if released || state.generation != started {
                return Ok(Some(built));
            }
            state.index = Some(built);
            state.checked_at = stamp;
            return Ok(state.index.clone());
        }
        let mut state = self.state.lock();
        // Let go on another thread since the look above: the pass that asked still gets the index, as there.
        if state.generation == started {
            state.checked_at = stamp;
        }
        Ok(kept)
    }

    async fn load(self: &Arc<Self>) -> Option<Arc<GmrIndex>> {
        let started = {
            let state = self.state.lock();
            let now = self.now();
            if let Some(index) = &state.index {
                if now - state.checked_at < GMR_REVALIDATE_MS {
                    return Some(Arc::clone(index));
                }
            }
            if state
                .failed_at
                .is_some_and(|failed_at| now - failed_at < GMR_RETRY_AFTER_FAILURE_MS)
            {
                return state.index.clone();
            }
            state.generation
        };
        match crate::main_process::caught(self.read(started)).await {
            Ok(index) => index,
            Err(err) => {
                let mut state = self.state.lock();
                state.failed_at = Some(self.now());
                self.deps
                    .log
                    .warn(format!("Game Mag Ratings data could not be read: {err}"));
                state.index.clone()
            }
        }
    }
}

/// The source [`create_gmr_source`] makes.
pub struct CachedGmrSource {
    inner: Arc<SourceInner>,
}

#[async_trait]
impl GmrSource for CachedGmrSource {
    async fn get(&self) -> Option<Arc<GmrIndex>> {
        let in_flight = {
            let mut state = self.inner.state.lock();
            if state.disposed {
                return None;
            }
            self.inner.arm_idle(&mut state);
            match &state.in_flight {
                Some(in_flight) => in_flight.clone(),
                None => {
                    // A task, as a JS promise: the load goes on whether or not the caller waits for it. It cannot
                    // clear `in_flight` before it is set below: it needs the lock held here.
                    let inner = Arc::clone(&self.inner);
                    let task = crate::main_process::spawn_awaited(async move {
                        let index = inner.load().await;
                        inner.state.lock().in_flight = None;
                        index
                    });
                    let in_flight: InFlight =
                        async move { task.await.ok().flatten() }.boxed().shared();
                    state.in_flight = Some(in_flight.clone());
                    in_flight
                }
            }
        };
        in_flight.await
    }

    fn trim(&self) {
        let mut state = self.inner.state.lock();
        state.clear_idle();
        state.release();
    }

    fn dispose(&self) {
        let mut state = self.inner.state.lock();
        state.disposed = true;
        state.clear_idle();
        state.release();
    }
}

/// The data file through a conditional-GET cache in `dir`, as an index: downloaded only when asked for, revalidated
/// at most once a day, not asked again for half an hour after a failure, and let go after GMR_IDLE_MS without a call.
pub fn create_gmr_source(deps: GmrSourceDeps) -> CachedGmrSource {
    create_gmr_source_with_build(deps, Arc::new(build_gmr_index))
}

/// [`create_gmr_source`] with another parse (tests: to count it).
/// PORT-NOTE: `deps.build` in the original; kept out of the struct so the app's own call does not name a test seam.
pub fn create_gmr_source_with_build(deps: GmrSourceDeps, build: GmrBuild) -> CachedGmrSource {
    CachedGmrSource {
        inner: Arc::new(SourceInner {
            deps,
            build,
            state: Mutex::new(SourceState {
                index: None,
                checked_at: 0,
                failed_at: None,
                idle: None,
                in_flight: None,
                disposed: false,
                generation: 0,
            }),
        }),
    }
}
