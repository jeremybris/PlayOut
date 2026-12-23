//! The PlayOut database's format (the `database` branch of jeremybris/PlayOut-metadata): each game's stable facts
//! as plain CSV, one row per game, in shards data/<prefix>/<nn>.csv.
//!
//! This is a copy of PlayOut's src/shared/game-database.ts (the row, the columns, the checks, the CSV and the
//! shards), because the relay cannot import the app's code. The two must stay equal: they must accept exactly the
//! same rows, write exactly the same CSV and put a key in the same shard.
//! assets/test/fixtures/game-db-cases.json holds the cases both sides are tested against
//! (src/tests/database_format_tests.rs here, src/shared/game-database.relay-parity.test.ts in the app): change the
//! two copies and the cases together.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::js;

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
    /// Every column, in GAME_DB_COLUMNS order.
    pub const ALL: [GameDbColumn; 10] = [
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

    pub fn as_str(self) -> &'static str {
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

impl FromStr for GameDbColumn {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        GameDbColumn::ALL
            .into_iter()
            .find(|c| c.as_str() == s)
            .ok_or(())
    }
}

/// One game's row. Lists are kept as arrays here and joined with LIST_SEPARATOR in the file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameDbRow {
    /// PlayOut's gameMetadataKey: the same game on every PC ("steam-570", "ps2-slus20062").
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
    /// 1-64, or None when unknown. A number as JavaScript holds it: a row read from a file or a request can
    /// carry 1.5 or NaN, which `game_db_row_problem` then refuses.
    pub local_players: Option<f64>,
    /// The game's Steam app, when known (an alias: a GOG or Epic copy finds the Steam copy's row by it).
    pub steam_app_id: Option<f64>,
}

/// Between the values of a list inside one cell ("Action|RPG"). A value may never contain it.
pub const LIST_SEPARATOR: &str = "|";
/// Files are split into this many shards per key prefix, so each stays small (the relay rewrites a whole shard).
pub const GAME_DB_SHARDS: u32 = 16;
/// At most this many rows in one /contribute request.
pub const GAME_DB_MAX_ROWS_PER_REQUEST: usize = 25;

static KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,159}$").expect("regex"));
static PLATFORM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,31}$").expect("regex"));
/// Same rule as RELEASE_DATE_RE in PlayOut's main/metadata-edits/schema.ts.
pub static GAME_DB_RELEASE_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[0-9]{4}(?:-(?:0[1-9]|1[0-2])(?:-(?:0[1-9]|[12][0-9]|3[01]))?)?)?$")
        .expect("regex")
});

/// The most a row may hold: characters in a title or a list's value, values in each list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameDbLimits {
    pub title: usize,
    pub value: usize,
    pub genres: usize,
    pub tags: usize,
    pub developers: usize,
    pub publishers: usize,
}

pub const GAME_DB_LIMITS: GameDbLimits = GameDbLimits {
    title: 200,
    value: 100,
    genres: 20,
    tags: 30,
    developers: 20,
    publishers: 20,
};

/// Control characters (tabs, line breaks, NUL...) and the bidirectional overrides that can disguise text.
static UNSAFE_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\x00-\x1f\x7f\x{202a}-\x{202e}\x{2066}-\x{2069}]").expect("regex")
});

static FORMULA_START_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[=+@]").expect("regex"));
static DASH_LETTER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-\p{L}").expect("regex"));
static DASH_CALL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-[^(]*\(").expect("regex"));

/// Whether a cell's text could run as a formula when the CSV is opened in a spreadsheet ("=HYPERLINK(...)",
/// "+cmd", "@SUM"): refused. A leading '-' is allowed only before a letter ("-ERROR-"), never before a digit or a
/// sign, and never with a '(' anywhere after it: spreadsheets read "-HYPERLINK(...)" as the formula
/// =-HYPERLINK(...).
fn formula_like(text: &str) -> bool {
    if FORMULA_START_RE.is_match(text) {
        return true;
    }
    // /^-(?![\p{L}])/u: a '-' with no letter after it.
    (text.starts_with('-') && !DASH_LETTER_RE.is_match(text)) || DASH_CALL_RE.is_match(text)
}

/// Why a text value is refused, or None when it is fine.
fn text_problem(text: &str, max: usize) -> Option<String> {
    if text != js::trim(text) {
        return Some("has spaces at the start or end".to_owned());
    }
    if text.is_empty() {
        return Some("is empty".to_owned());
    }
    if js::utf16_len(text) > max {
        return Some(format!("is longer than {max} characters"));
    }
    if UNSAFE_TEXT.is_match(text) {
        return Some("has control characters".to_owned());
    }
    if text.contains(LIST_SEPARATOR) {
        return Some(format!("contains \"{LIST_SEPARATOR}\""));
    }
    if formula_like(text) {
        return Some("starts like a spreadsheet formula".to_owned());
    }
    None
}

/// A list's value as the checks see it: its text, or None when it is not text (a row sent as JSON can hold
/// anything in a list; one read from a file or built in Rust holds text only).
pub trait ListValue {
    fn as_text(&self) -> Option<&str>;
}

impl ListValue for String {
    fn as_text(&self) -> Option<&str> {
        Some(self)
    }
}

impl ListValue for Value {
    fn as_text(&self) -> Option<&str> {
        self.as_str()
    }
}

/// A row's parts as `game_db_row_problem` checks them, whatever its lists hold (see `ListValue`).
pub struct RowParts<'a, T: ListValue> {
    pub key: &'a str,
    pub title: &'a str,
    pub platform: &'a str,
    pub release_date: &'a str,
    pub genres: &'a [T],
    pub tags: &'a [T],
    pub developers: &'a [T],
    pub publishers: &'a [T],
    pub local_players: Option<f64>,
    pub steam_app_id: Option<f64>,
}

/// `game_db_row_problem` for a row whose lists may hold values that are not text (validate.rs: a row as sent).
pub fn row_parts_problem<T: ListValue>(row: &RowParts<'_, T>) -> Option<String> {
    if !KEY_RE.is_match(row.key) {
        return Some("key is not a game key".to_owned());
    }
    if let Some(title) = text_problem(row.title, GAME_DB_LIMITS.title) {
        return Some(format!("title {title}"));
    }
    if !PLATFORM_RE.is_match(row.platform) {
        return Some("platform is not a platform id".to_owned());
    }
    if !GAME_DB_RELEASE_DATE_RE.is_match(row.release_date) {
        return Some("release date is not YYYY, YYYY-MM or YYYY-MM-DD".to_owned());
    }
    // PORT-NOTE: the TypeScript also answers "<name> is not a list" for a list that is not an array; here a
    // list is always one (validate.rs refuses anything else first, with "<name> must be a list").
    for (name, list, limit) in [
        ("genres", row.genres, GAME_DB_LIMITS.genres),
        ("tags", row.tags, GAME_DB_LIMITS.tags),
        ("developers", row.developers, GAME_DB_LIMITS.developers),
        ("publishers", row.publishers, GAME_DB_LIMITS.publishers),
    ] {
        if list.len() > limit {
            return Some(format!("{name} has more than {limit} values"));
        }
        let mut seen = HashSet::new();
        for value in list {
            let Some(value) = value.as_text() else {
                return Some(format!("{name} has a value that is not text"));
            };
            if let Some(problem) = text_problem(value, GAME_DB_LIMITS.value) {
                return Some(format!("{name} value {problem}"));
            }
            if !seen.insert(value.to_lowercase()) {
                return Some(format!("{name} lists \"{value}\" twice"));
            }
        }
    }
    if let Some(n) = row.local_players {
        if !(js::is_integer(n) && (1.0..=64.0).contains(&n)) {
            return Some("local players is not a number from 1 to 64".to_owned());
        }
    }
    if let Some(n) = row.steam_app_id {
        if !(js::is_integer(n) && n > 0.0 && n < 2_147_483_648.0) {
            return Some("Steam app id is not a positive whole number".to_owned());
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
        return Some("has no facts".to_owned());
    }
    None
}

/// Why a row is refused (the first problem found), or None when it may go in the database.
pub fn game_db_row_problem(row: &GameDbRow) -> Option<String> {
    row_parts_problem(&RowParts {
        key: &row.key,
        title: &row.title,
        platform: &row.platform,
        release_date: &row.release_date,
        genres: &row.genres,
        tags: &row.tags,
        developers: &row.developers,
        publishers: &row.publishers,
        local_players: row.local_players,
        steam_app_id: row.steam_app_id,
    })
}

// ---------------------------------------------------------------------------
// Shards
// ---------------------------------------------------------------------------

/// FNV-1a over the key's UTF-8 bytes (32-bit): the same shard on every PC and in the relay.
pub fn fnv1a(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// The file a key's row lives in: data/<prefix>/<nn>.csv, the prefix being the key's first part ("steam", "gog",
/// "ps2", "rom") and nn one of GAME_DB_SHARDS shards ("00"-"15").
pub fn game_db_shard_path(key: &str) -> String {
    let prefix = match key.split('-').next() {
        Some(p) if !p.is_empty() => p,
        _ => "other",
    };
    let shard = fnv1a(key) % GAME_DB_SHARDS;
    format!("data/{prefix}/{shard:02}.csv")
}

// ---------------------------------------------------------------------------
// CSV (RFC 4180: comma separated, a cell with a comma, a quote or a line break is quoted, quotes doubled)
// ---------------------------------------------------------------------------

/// One cell as written in the file: quoted when it holds a comma, a quote or a line break.
pub fn csv_cell(text: &str) -> String {
    if text.contains(['"', ',', '\r', '\n']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

/// The text of one of a row's cells.
pub fn game_db_cell_of(row: &GameDbRow, column: GameDbColumn) -> String {
    match column {
        GameDbColumn::Key => row.key.clone(),
        GameDbColumn::Title => row.title.clone(),
        GameDbColumn::Platform => row.platform.clone(),
        GameDbColumn::ReleaseDate => row.release_date.clone(),
        GameDbColumn::Genres => row.genres.join(LIST_SEPARATOR),
        GameDbColumn::Tags => row.tags.join(LIST_SEPARATOR),
        GameDbColumn::Developers => row.developers.join(LIST_SEPARATOR),
        GameDbColumn::Publishers => row.publishers.join(LIST_SEPARATOR),
        GameDbColumn::LocalPlayers => row
            .local_players
            .map(js::number_to_string)
            .unwrap_or_default(),
        GameDbColumn::SteamAppid => row
            .steam_app_id
            .map(js::number_to_string)
            .unwrap_or_default(),
    }
}

/// The row's cells, in GAME_DB_COLUMNS order.
fn cells_of(row: &GameDbRow) -> Vec<String> {
    GameDbColumn::ALL
        .into_iter()
        .map(|column| game_db_cell_of(row, column))
        .collect()
}

/// How rows are ordered in a shard: by key, compared as plain strings.
pub fn compare_keys(a: &str, b: &str) -> std::cmp::Ordering {
    js::compare_strings(a, b)
}

/// A whole shard: the header, then the rows sorted by key, each line ending in '\n'.
pub fn encode_game_db_csv(rows: &[GameDbRow]) -> String {
    let mut sorted: Vec<&GameDbRow> = rows.iter().collect();
    sorted.sort_by(|a, b| compare_keys(&a.key, &b.key));
    let mut lines = vec![GAME_DB_COLUMNS.join(",")];
    lines.extend(sorted.into_iter().map(|r| {
        cells_of(r)
            .iter()
            .map(|c| csv_cell(c))
            .collect::<Vec<_>>()
            .join(",")
    }));
    lines.join("\n") + "\n"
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
    let end_record = |record: &mut Vec<String>, records: &mut Vec<Vec<String>>| {
        if record.len() > 1 || record[0] != "" {
            records.push(std::mem::take(record));
        } else {
            record.clear();
        }
    };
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
            end_record(&mut record, &mut records);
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
        end_record(&mut record, &mut records);
    }
    records
}

fn list_of(text: &str) -> Vec<String> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split(LIST_SEPARATOR)
            .map(|v| js::trim(v).to_owned())
            .collect()
    }
}

fn number_of(text: &str) -> Option<f64> {
    if js::trim(text).is_empty() {
        return None;
    }
    let n = js::number_from_str(text);
    Some(if n.is_finite() { n } else { f64::NAN })
}

/// The valid rows of a shard's CSV, by key. A file's columns are read by its header (columns added later are
/// ignored by older readers; a missing column reads as empty); an invalid row is skipped, never an error.
pub fn parse_game_db_csv(text: &str) -> IndexMap<String, GameDbRow> {
    let mut out = IndexMap::new();
    let mut records = parse_csv_records(text).into_iter();
    let Some(header) = records.next() else {
        return out;
    };
    // new Map(header.map((name, i) => [name.trim(), i])): of two columns with one name, the later one counts.
    let at: IndexMap<&str, usize> = header
        .iter()
        .enumerate()
        .map(|(i, name)| (js::trim(name), i))
        .collect();
    let get = |record: &[String], column: GameDbColumn| -> String {
        at.get(column.as_str())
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
