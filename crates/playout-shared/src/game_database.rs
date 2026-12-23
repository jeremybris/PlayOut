// The PlayOut database: each game's stable facts as plain CSV, one row per game, so the whole database opens in a
// spreadsheet and takes little space. It lives on the `database` branch of jeremybris/PlayOut-metadata (data/
// <prefix>/<nn>.csv there); that repository's main holds the owner-approved corrections (the metadata cloud). Every
// PlayOut reads it to fill a game's facts before any scraper runs (the scrapers stay the backup for games it lacks),
// and contributes the games it lacks through the relay (metadata-relay /contribute), which only ever appends rows
// for keys the database does not have yet, and only on that branch.
//
// What it holds: the title, the platform, the release date, the genres, the Steam tags, the developers, the publishers
// and the number of local players. Not How Long To Beat, the install size or the review score: they change over time.
//
// The format is written twice, in code that cannot share it: here and in metadata-relay/src/database-format.ts. The
// relay's copy must accept exactly the rows this accepts and write the same CSV; game_database_tests.rs and
// game_database_relay_parity_tests.rs run this copy against the relay's cases.

use std::collections::HashSet;

use indexmap::IndexMap;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::genres::game_genres;
use crate::metadata_edit::game_metadata_key;
use crate::types::{
    js_num, Game, GameMetadata, GameMetadataLaunchboxGenres, GameMetadataLocalPlayers,
    GameMetadataSteamTags, SourceId,
};

/// Where the database lives on GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct GameDbRepo {
    pub owner: &'static str,
    pub repo: &'static str,
    pub branch: &'static str,
}

pub const GAME_DB_REPO: GameDbRepo = GameDbRepo {
    owner: "jeremybris",
    repo: "PlayOut-metadata",
    branch: "database",
};
/// The database branch on GitHub (the repository's main is the metadata cloud).
// Written out (Rust cannot build a const from GAME_DB_REPO's fields); game_database_tests.rs keeps them equal.
pub const GAME_DB_REPO_URL: &str = "https://github.com/jeremybris/PlayOut-metadata/tree/database";
/// Where the app reads a shard (the raw CDN, no account; it caches for about five minutes).
pub const GAME_DB_RAW_BASE: &str =
    "https://raw.githubusercontent.com/jeremybris/PlayOut-metadata/database/";

/// The columns, in file order (the header row).
pub const GAME_DB_COLUMNS: [&str; 10] = [
    "key",
    "title",
    "platform",
    "release_date",
    "genres",
    "tags",
    "developers",
    "publishers",
    "local_players",
    "steam_appid",
];

/// One of GAME_DB_COLUMNS.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GameDbColumn {
    #[serde(rename = "key")]
    Key,
    #[serde(rename = "title")]
    Title,
    #[serde(rename = "platform")]
    Platform,
    #[serde(rename = "release_date")]
    ReleaseDate,
    #[serde(rename = "genres")]
    Genres,
    #[serde(rename = "tags")]
    Tags,
    #[serde(rename = "developers")]
    Developers,
    #[serde(rename = "publishers")]
    Publishers,
    #[serde(rename = "local_players")]
    LocalPlayers,
    #[serde(rename = "steam_appid")]
    SteamAppid,
}

impl GameDbColumn {
    /// Every column, in file order.
    pub const ALL: &'static [GameDbColumn] = &[
        GameDbColumn::Key,
        GameDbColumn::Title,
        GameDbColumn::Platform,
        GameDbColumn::ReleaseDate,
        GameDbColumn::Genres,
        GameDbColumn::Tags,
        GameDbColumn::Developers,
        GameDbColumn::Publishers,
        GameDbColumn::LocalPlayers,
        GameDbColumn::SteamAppid,
    ];

    /// The column's name in the header row.
    pub fn as_str(&self) -> &'static str {
        match self {
            GameDbColumn::Key => "key",
            GameDbColumn::Title => "title",
            GameDbColumn::Platform => "platform",
            GameDbColumn::ReleaseDate => "release_date",
            GameDbColumn::Genres => "genres",
            GameDbColumn::Tags => "tags",
            GameDbColumn::Developers => "developers",
            GameDbColumn::Publishers => "publishers",
            GameDbColumn::LocalPlayers => "local_players",
            GameDbColumn::SteamAppid => "steam_appid",
        }
    }
}

impl std::str::FromStr for GameDbColumn {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        GameDbColumn::ALL
            .iter()
            .copied()
            .find(|c| c.as_str() == s)
            .ok_or_else(|| format!("unknown GameDbColumn: {s:?}"))
    }
}

impl std::fmt::Display for GameDbColumn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One game's row. Lists are kept as arrays here and joined with LIST_SEPARATOR in the file.
// The two numbers stay `f64` as in TS: a CSV cell that is not a number reads as NaN and a fraction as itself, and
// game_db_row_problem is what refuses them (the relay's shared cases hold such rows).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameDbRow {
    /// shared/metadata-edit.ts gameMetadataKey: the same game on every PC ("steam-570", "ps2-slus20062").
    pub key: String,
    pub title: String,
    /// 'pc' for every store's game; a ROM's ES-DE system id ('ps2', 'snes', ...).
    pub platform: String,
    /// '' or 'YYYY', 'YYYY-MM', 'YYYY-MM-DD'.
    pub release_date: String,
    pub genres: Vec<String>,
    pub tags: Vec<String>,
    pub developers: Vec<String>,
    pub publishers: Vec<String>,
    /// 1-64, or null when unknown.
    #[serde(serialize_with = "js_num::serialize")]
    pub local_players: Option<f64>,
    /// The game's Steam app, when known (an alias: a GOG or Epic copy finds the Steam copy's row by it).
    #[serde(serialize_with = "js_num::serialize")]
    pub steam_app_id: Option<f64>,
}

/// Between the values of a list inside one cell ("Action|RPG"). A value may never contain it.
pub const LIST_SEPARATOR: &str = "|";
/// Files are split into this many shards per key prefix, so each stays small (the relay rewrites a whole shard).
pub const GAME_DB_SHARDS: u32 = 16;
/// At most this many rows in one /contribute request.
pub const GAME_DB_MAX_ROWS_PER_REQUEST: usize = 25;

static KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,159}$").expect("static regex"));
static PLATFORM_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,31}$").expect("static regex"));
/// Same rule as RELEASE_DATE_RE in main/metadata-edits/schema.ts (kept equal by main/game-database/files.test.ts).
pub static GAME_DB_RELEASE_DATE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(?:[0-9]{4}(?:-(?:0[1-9]|1[0-2])(?:-(?:0[1-9]|[12][0-9]|3[01]))?)?)?$")
        .expect("static regex")
});

struct Limits {
    title: usize,
    value: usize,
    genres: usize,
    tags: usize,
    developers: usize,
    publishers: usize,
}

const LIMITS: Limits = Limits {
    title: 200,
    value: 100,
    genres: 20,
    tags: 30,
    developers: 20,
    publishers: 20,
};

/// Control characters (tabs, line breaks, NUL...) and the bidirectional overrides that can disguise text.
fn is_unsafe_char(c: char) -> bool {
    matches!(c, '\u{0000}'..='\u{001f}' | '\u{007f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// What JavaScript's `\s` and `String.prototype.trim` count as white space (not Rust's: U+FEFF is, U+0085 is not).
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000d}'
            | ' '
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// JavaScript's `text.trim()`.
fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// JavaScript's `text.replace(/\s+/g, ' ').trim()`.
fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if is_js_whitespace(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    js_trim(&out).to_string()
}

/// JavaScript's `text.length` (UTF-16 code units).
fn js_length(text: &str) -> usize {
    text.encode_utf16().count()
}

static FORMULA_MINUS: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^-(?:[^\p{L}]|$)").expect("static regex"));

/// Whether a cell's text could run as a formula when the CSV is opened in a spreadsheet ("=HYPERLINK(...)",
/// "+cmd", "@SUM"): refused. A leading '-' is allowed only before a letter ("-ERROR-"), never before a digit or a
/// sign, and never with a '(' after it ("-HYPERLINK(...)" runs as a formula too).
fn formula_like(text: &str) -> bool {
    if text.starts_with(['=', '+', '@']) {
        return true;
    }
    // JS: /^-(?![\p{L}])/u, then /^-[^(]*\(/ (a '(' anywhere after the leading '-').
    FORMULA_MINUS.is_match(text) || (text.starts_with('-') && text[1..].contains('('))
}

/// Why a text value is refused, or None when it is fine.
fn text_problem(text: &str, max: usize) -> Option<String> {
    if text != js_trim(text) {
        return Some("has spaces at the start or end".to_string());
    }
    if text.is_empty() {
        return Some("is empty".to_string());
    }
    if js_length(text) > max {
        return Some(format!("is longer than {max} characters"));
    }
    if text.chars().any(is_unsafe_char) {
        return Some("has control characters".to_string());
    }
    if text.contains(LIST_SEPARATOR) {
        return Some(format!("contains \"{LIST_SEPARATOR}\""));
    }
    if formula_like(text) {
        return Some("starts like a spreadsheet formula".to_string());
    }
    None
}

/// JavaScript's `Number.isInteger`.
fn is_integer(n: f64) -> bool {
    n.is_finite() && n.fract() == 0.0
}

/// 2 ** 31: a Steam app id is below it.
const STEAM_APP_ID_END: f64 = 2_147_483_648.0;

/// Why a row is refused (the first problem found), or None when it may go in the database.
// PORT-NOTE: the TS checks that each list is an array of strings ("is not a list", "has a value that is not text")
// are the type's here: a row that is not shaped like GameDbRow does not deserialize.
pub fn game_db_row_problem(row: &GameDbRow) -> Option<String> {
    if !KEY_RE.is_match(&row.key) {
        return Some("key is not a game key".to_string());
    }
    if let Some(title) = text_problem(&row.title, LIMITS.title) {
        return Some(format!("title {title}"));
    }
    if !PLATFORM_RE.is_match(&row.platform) {
        return Some("platform is not a platform id".to_string());
    }
    if !GAME_DB_RELEASE_DATE_RE.is_match(&row.release_date) {
        return Some("release date is not YYYY, YYYY-MM or YYYY-MM-DD".to_string());
    }
    let lists: [(&str, &Vec<String>, usize); 4] = [
        ("genres", &row.genres, LIMITS.genres),
        ("tags", &row.tags, LIMITS.tags),
        ("developers", &row.developers, LIMITS.developers),
        ("publishers", &row.publishers, LIMITS.publishers),
    ];
    for (name, list, limit) in lists {
        if list.len() > limit {
            return Some(format!("{name} has more than {limit} values"));
        }
        let mut seen: HashSet<String> = HashSet::new();
        for value in list {
            if let Some(problem) = text_problem(value, LIMITS.value) {
                return Some(format!("{name} value {problem}"));
            }
            let lower = value.to_lowercase();
            if seen.contains(&lower) {
                return Some(format!("{name} lists \"{value}\" twice"));
            }
            seen.insert(lower);
        }
    }
    if let Some(players) = row.local_players {
        if !(is_integer(players) && (1.0..=64.0).contains(&players)) {
            return Some("local players is not a number from 1 to 64".to_string());
        }
    }
    if let Some(app_id) = row.steam_app_id {
        if !(is_integer(app_id) && app_id > 0.0 && app_id < STEAM_APP_ID_END) {
            return Some("Steam app id is not a positive whole number".to_string());
        }
    }
    // A row says something beyond its title and platform, or it is not worth a line.
    let facts = !row.release_date.is_empty()
        || !row.genres.is_empty()
        || !row.tags.is_empty()
        || !row.developers.is_empty()
        || !row.publishers.is_empty()
        || row.local_players.is_some();
    if !facts {
        return Some("has no facts".to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// Shards
// ---------------------------------------------------------------------------

/// FNV-1a over the key's UTF-8 bytes (32-bit): the same shard on every PC and in the relay.
pub fn fnv1a(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// The file a key's row lives in: data/<prefix>/<nn>.csv, the prefix being the key's first part ("steam", "gog",
/// "ps2", "rom") and nn one of GAME_DB_SHARDS shards ("00"-"15").
pub fn game_db_shard_path(key: &str) -> String {
    let first = key.split('-').next().unwrap_or("");
    let prefix = if first.is_empty() { "other" } else { first };
    let shard = fnv1a(key) % GAME_DB_SHARDS;
    format!("data/{prefix}/{shard:02}.csv")
}

// ---------------------------------------------------------------------------
// CSV (RFC 4180: comma separated, a cell with a comma, a quote or a line break is quoted, quotes doubled)
// ---------------------------------------------------------------------------

fn cell(text: &str) -> String {
    if text.contains(['"', ',', '\r', '\n']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// JavaScript's `String(number)` for the numbers a row holds.
fn js_number_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return (if n > 0.0 { "Infinity" } else { "-Infinity" }).to_string();
    }
    if n.fract() == 0.0 && n.abs() < 1e21 {
        // Whole numbers print without a fraction (and -0 as "0").
        return format!("{:.0}", if n == 0.0 { 0.0 } else { n });
    }
    format!("{n}")
}

/// The row's cells, in GAME_DB_COLUMNS order.
fn cells_of(row: &GameDbRow) -> Vec<String> {
    vec![
        row.key.clone(),
        row.title.clone(),
        row.platform.clone(),
        row.release_date.clone(),
        row.genres.join(LIST_SEPARATOR),
        row.tags.join(LIST_SEPARATOR),
        row.developers.join(LIST_SEPARATOR),
        row.publishers.join(LIST_SEPARATOR),
        row.local_players.map(js_number_string).unwrap_or_default(),
        row.steam_app_id.map(js_number_string).unwrap_or_default(),
    ]
}

/// A whole shard: the header, then the rows sorted by key, each line ending in '\n'.
pub fn encode_game_db_csv(rows: &[GameDbRow]) -> String {
    let mut sorted: Vec<&GameDbRow> = rows.iter().collect();
    // JS compares strings by UTF-16 code unit; the sort is stable in both.
    sorted.sort_by(|a, b| a.key.encode_utf16().cmp(b.key.encode_utf16()));
    let mut out = GAME_DB_COLUMNS.join(",");
    out.push('\n');
    for row in sorted {
        let cells: Vec<String> = cells_of(row).iter().map(|c| cell(c)).collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// A record that is one empty cell is a blank line: left out.
fn keep_record(record: &[String]) -> bool {
    record.len() > 1 || record.first().is_some_and(|c| !c.is_empty())
}

/// The records of a CSV text, each a list of cells (quoted cells unquoted). A BOM is ignored.
pub fn parse_csv_records(text: &str) -> Vec<Vec<String>> {
    let src: Vec<char> = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .chars()
        .collect();
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut value = String::new();
    let mut quoted = false;
    let mut i = 0;
    while i < src.len() {
        let ch = src[i];
        if quoted {
            if ch == '"' {
                if src.get(i + 1) == Some(&'"') {
                    value.push('"');
                    i += 2;
                    continue;
                }
                quoted = false;
                i += 1;
                continue;
            }
            value.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && value.is_empty() {
            quoted = true;
            i += 1;
            continue;
        }
        if ch == ',' {
            record.push(std::mem::take(&mut value));
            i += 1;
            continue;
        }
        if ch == '\r' || ch == '\n' {
            record.push(std::mem::take(&mut value));
            let done = std::mem::take(&mut record);
            if keep_record(&done) {
                records.push(done);
            }
            i += if ch == '\r' && src.get(i + 1) == Some(&'\n') {
                2
            } else {
                1
            };
            continue;
        }
        value.push(ch);
        i += 1;
    }
    if !value.is_empty() || !record.is_empty() {
        record.push(value);
        if keep_record(&record) {
            records.push(record);
        }
    }
    records
}

fn list_of(text: &str) -> Vec<String> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split(LIST_SEPARATOR)
            .map(|v| js_trim(v).to_string())
            .collect()
    }
}

static DECIMAL_LITERAL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$").expect("static regex")
});

/// JavaScript's `Number(text)`: white space around it ignored, '' is 0, decimal, hex (0x), octal (0o) and binary
/// (0b) literals and "Infinity"; anything else is NaN.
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
    for (prefixes, radix) in [
        (["0x", "0X"], 16u32),
        (["0o", "0O"], 8u32),
        (["0b", "0B"], 2u32),
    ] {
        for prefix in prefixes {
            if let Some(digits) = t.strip_prefix(prefix) {
                if digits.is_empty() {
                    return f64::NAN;
                }
                let mut n = 0f64;
                for c in digits.chars() {
                    match c.to_digit(radix) {
                        Some(d) => n = n * f64::from(radix) + f64::from(d),
                        None => return f64::NAN,
                    }
                }
                return n;
            }
        }
    }
    if !DECIMAL_LITERAL.is_match(t) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

fn number_of(text: &str) -> Option<f64> {
    if js_trim(text).is_empty() {
        return None;
    }
    let n = js_number(text);
    Some(if n.is_finite() { n } else { f64::NAN })
}

/// The valid rows of a shard's CSV, by key (in file order). A file's columns are read by its header (columns added
/// later are ignored by older readers; a missing column reads as empty); an invalid row is skipped, never an error.
pub fn parse_game_db_csv(text: &str) -> IndexMap<String, GameDbRow> {
    let mut out: IndexMap<String, GameDbRow> = IndexMap::new();
    let mut records = parse_csv_records(text).into_iter();
    let Some(header) = records.next() else {
        return out;
    };
    // The last of two columns with one name wins, as `new Map(entries)` does.
    let mut at: IndexMap<String, usize> = IndexMap::new();
    for (i, name) in header.iter().enumerate() {
        at.insert(js_trim(name).to_string(), i);
    }
    let get = |record: &[String], name: GameDbColumn| -> String {
        at.get(name.as_str())
            .and_then(|i| record.get(*i))
            .cloned()
            .unwrap_or_default()
    };
    for record in records {
        let row = GameDbRow {
            key: get(&record, GameDbColumn::Key),
            title: get(&record, GameDbColumn::Title),
            platform: get(&record, GameDbColumn::Platform),
            release_date: get(&record, GameDbColumn::ReleaseDate),
            genres: list_of(&get(&record, GameDbColumn::Genres)),
            tags: list_of(&get(&record, GameDbColumn::Tags)),
            developers: list_of(&get(&record, GameDbColumn::Developers)),
            publishers: list_of(&get(&record, GameDbColumn::Publishers)),
            local_players: number_of(&get(&record, GameDbColumn::LocalPlayers)),
            steam_app_id: number_of(&get(&record, GameDbColumn::SteamAppid)),
        };
        if game_db_row_problem(&row).is_none() && !out.contains_key(&row.key) {
            out.insert(row.key.clone(), row);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Games <-> rows
// ---------------------------------------------------------------------------

/// The platform column of a game: 'pc' for every store's game and added program, else its ES-DE system id.
pub fn game_db_platform_of(game: &Game) -> String {
    if game.source == SourceId::Rom {
        game.platform_id.to_lowercase()
    } else {
        "pc".to_string()
    }
}

/// Text values as a list: trimmed, empty and duplicate (any case) values and refused ones dropped, at most `max`.
fn clean_list(values: Option<&[String]>, max: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for v in values.unwrap_or(&[]) {
        let text = collapse_spaces(v);
        if text.is_empty() || text_problem(&text, LIMITS.value).is_some() {
            continue;
        }
        let lower = text.to_lowercase();
        if seen.contains(&lower) {
            continue;
        }
        seen.insert(lower);
        out.push(text);
        if out.len() >= max {
            break;
        }
    }
    out
}

/// JavaScript's `String(value)` of a string, number or boolean, whatever Rust type holds it (None for anything else).
fn js_string_of<T: Serialize>(value: &T) -> Option<String> {
    match serde_json::to_value(value).ok()? {
        Value::String(s) => Some(s),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (None, Some(u)) => u.to_string(),
            (None, None) => js_number_string(n.as_f64().unwrap_or(f64::NAN)),
        }),
        _ => None,
    }
}

/// A game's Steam app as the database's alias column: its own, else the one Steam tags matched it to.
fn steam_app_id_of(game: &Game) -> Option<f64> {
    let raw: Option<String> = game
        .extra
        .as_ref()
        .and_then(|extra| extra.get("steamAppId"))
        .and_then(js_string_of)
        .or_else(|| (game.source == SourceId::Steam).then(|| game.external_id.clone()))
        .or_else(|| {
            game.metadata
                .steam_tags
                .as_ref()
                .and_then(|tags| tags.app_id.as_ref())
                .and_then(js_string_of)
        });
    // Number(String(raw ?? '').replace(/\D/g, '')): the digits alone, as one number.
    let digits: String = raw
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let digits = digits.trim_start_matches('0');
    // Ten digits hold every number below 2 ** 31; a longer one is too large whatever it is.
    if digits.is_empty() || digits.len() > 10 {
        return None;
    }
    let n = digits.parse::<u64>().ok()? as f64;
    (n > 0.0 && n < STEAM_APP_ID_END).then_some(n)
}

/// The row a game contributes: its key, title and the facts its own (scraped, stored) metadata holds. Never the
/// user's or the cloud's edits: pass the stored record (library.getGame), not a view. None when the game has no key or
/// nothing worth a row.
pub fn game_db_row_of(game: &Game) -> Option<GameDbRow> {
    let key = game_metadata_key(game)?;
    let meta = &game.metadata;
    let title = collapse_spaces(&game.title);
    let max: Option<f64> = meta
        .local_players
        .as_ref()
        .and_then(|players| players.max)
        .map(|max| max as f64);
    let row = GameDbRow {
        key,
        title,
        platform: game_db_platform_of(game),
        release_date: meta
            .release_date
            .as_deref()
            .filter(|date| !date.is_empty() && GAME_DB_RELEASE_DATE_RE.is_match(date))
            .unwrap_or("")
            .to_string(),
        genres: clean_list(Some(game_genres(game).as_slice()), LIMITS.genres),
        tags: clean_list(
            meta.steam_tags.as_ref().map(|tags| tags.tags.as_slice()),
            LIMITS.tags,
        ),
        developers: clean_list(meta.developers.as_deref(), LIMITS.developers),
        publishers: clean_list(meta.publishers.as_deref(), LIMITS.publishers),
        local_players: max.filter(|max| is_integer(*max) && (1.0..=64.0).contains(max)),
        steam_app_id: steam_app_id_of(game),
    };
    game_db_row_problem(&row).is_none().then_some(row)
}

/// The metadata a database row gives a game (applied like a scraper's result: library applyMetadata fills or, on a
/// Refresh, replaces these fields; the user's and the cloud's edits still lie on top). A ROM's genres also go to
/// launchboxGenres, the genres a ROM game shows (shared/genres.ts).
// `Partial<GameMetadata>` is GameMetadata here: every field of it is optional.
pub fn game_db_metadata_of(row: &GameDbRow, is_rom: bool, now_iso: &str) -> GameMetadata {
    let mut out = GameMetadata {
        sources: Some(IndexMap::from([("database".to_string(), row.key.clone())])),
        ..GameMetadata::default()
    };
    if !row.release_date.is_empty() {
        out.release_date = Some(row.release_date.clone());
    }
    if !row.developers.is_empty() {
        out.developers = Some(row.developers.clone());
    }
    if !row.publishers.is_empty() {
        out.publishers = Some(row.publishers.clone());
    }
    if !row.genres.is_empty() {
        out.genres = Some(row.genres.clone());
        if is_rom {
            out.launchbox_genres = Some(GameMetadataLaunchboxGenres {
                genres: Some(row.genres.clone()),
                updated_at: Some(now_iso.to_string()),
                ..GameMetadataLaunchboxGenres::default()
            });
        }
    }
    if !row.tags.is_empty() {
        out.steam_tags = Some(GameMetadataSteamTags {
            tags: row.tags.clone(),
            // A row's numbers are whole (game_db_row_problem refuses any other).
            app_id: row.steam_app_id.map(|app_id| app_id as i64),
            updated_at: Some(now_iso.to_string()),
            ..GameMetadataSteamTags::default()
        });
    }
    if let Some(players) = row.local_players {
        out.local_players = Some(GameMetadataLocalPlayers {
            max: Some(players as i64),
            updated_at: Some(now_iso.to_string()),
            ..GameMetadataLocalPlayers::default()
        });
    }
    out
}
