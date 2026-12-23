//! The PlayOut database's files in userData/game-database: shards/<path> (copies of the shards downloaded, so the
//! facts are there offline and at once on start), index.json (each shard's ETag and when it was fetched), queue.json
//! (games waiting to be contributed) and sent.json (keys contributed or found present already: a key is never
//! contributed twice). Whatever a file holds is reduced to valid values: a damaged entry is dropped, never an error.
//!
//! Port of `src/main/game-database/files.ts`.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

// PORT-NOTE: `fetchedAt` is declared before `etag`: the original always wrote an entry as
// `{ fetchedAt, ...(etag ? { etag } : {}) }`, so that is the key order of index.json.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ShardEntry {
    /// When the shard was last downloaded or confirmed (304 / 404), ISO.
    pub fetched_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IndexFile {
    /// Always 1.
    pub version: u32,
    /// Shard path ("data/steam/03.csv") -> what is known of it.
    pub shards: IndexMap<String, ShardEntry>,
}

/// A game waiting to be contributed: its row is built at flush time from the stored record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedGame {
    pub game_id: String,
    pub key: String,
    pub queued_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueueFile {
    /// Always 1.
    pub version: u32,
    pub items: Vec<QueuedGame>,
}

/// What became of a key: added by this PC, already in the database, or refused by the relay.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SentResult {
    #[serde(rename = "added")]
    Added,
    #[serde(rename = "present")]
    Present,
    #[serde(rename = "refused")]
    Refused,
}

impl SentResult {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            SentResult::Added => "added",
            SentResult::Present => "present",
            SentResult::Refused => "refused",
        }
    }
}

/// A string that is not a [`SentResult`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a sent result: {0}")]
pub struct ParseSentResultError(pub String);

impl FromStr for SentResult {
    type Err = ParseSentResultError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "added" => Ok(SentResult::Added),
            "present" => Ok(SentResult::Present),
            "refused" => Ok(SentResult::Refused),
            other => Err(ParseSentResultError(other.to_string())),
        }
    }
}

impl std::fmt::Display for SentResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SentEntry {
    pub at: String,
    pub result: SentResult,
}

// PORT-NOTE: a JavaScript object lists keys that are whole numbers ("620") before the others, in numeric order; this
// map keeps them where they were put. No key the app makes is a bare number (each starts with its source or system:
// "steam-620"), so the files come out the same.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SentFile {
    /// Always 1.
    pub version: u32,
    pub keys: IndexMap<String, SentEntry>,
}

/// The most games kept waiting; the oldest go first when there are more.
pub const MAX_QUEUED_GAMES: usize = 2000;
/// The most keys remembered as sent (the oldest are forgotten first: the database has them by then).
pub const MAX_SENT_KEYS: usize = 100_000;

/// A shard path as game_db_shard_path makes it: data/<prefix>/<nn>.csv, never anything that leaves the folder.
pub static SHARD_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^data/[a-z0-9][a-z0-9._]{0,63}/[0-9]{2}\.csv$").expect("static regex")
});
static KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,159}$").expect("static regex"));

/// `isObject`: a JSON object (not an array, not null).
fn as_object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

/// A non-empty string of at most `max` characters (UTF-16 units, as JavaScript counts them), or None.
fn opt_text(v: Option<&Value>, max: usize) -> Option<String> {
    let text = v?.as_str()?;
    let length = text.encode_utf16().count();
    (length > 0 && length <= max).then(|| text.to_string())
}

/// JavaScript's `Date.parse` in ms; None (JS: NaN) for a text that is no date.
pub(crate) use playout_shared::js_date::date_parse_ms;

/// `new Date(ms).toISOString()`.
pub(crate) fn iso_of_ms(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// An ISO date that parses, or None.
fn date_text(v: Option<&Value>) -> Option<String> {
    let text = opt_text(v, 64)?;
    date_parse_ms(&text).is_some().then_some(text)
}

/// Whether a shard path is one the database can have (and safe to write under shards/).
pub fn is_shard_path(path: &str) -> bool {
    SHARD_PATH_RE.is_match(path) && !path.contains("..")
}

pub fn empty_index() -> IndexFile {
    IndexFile {
        version: 1,
        shards: IndexMap::new(),
    }
}

pub fn normalize_index(raw: &Value) -> Option<IndexFile> {
    let raw = as_object(raw)?;
    let mut out = empty_index();
    let Some(shards) = raw.get("shards").and_then(as_object) else {
        return Some(out);
    };
    for (path, entry) in shards {
        let Some(entry) = as_object(entry) else {
            continue;
        };
        if !is_shard_path(path) {
            continue;
        }
        let Some(fetched_at) = date_text(entry.get("fetchedAt")) else {
            continue;
        };
        let etag = opt_text(entry.get("etag"), 300);
        out.shards
            .insert(path.clone(), ShardEntry { fetched_at, etag });
    }
    Some(out)
}

pub fn empty_queue() -> QueueFile {
    QueueFile {
        version: 1,
        items: Vec::new(),
    }
}

pub fn normalize_queue(raw: &Value) -> Option<QueueFile> {
    let raw = as_object(raw)?;
    let mut out = empty_queue();
    let mut seen: HashSet<String> = HashSet::new();
    let items: &[Value] = raw
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for item in items {
        let Some(item) = as_object(item) else {
            continue;
        };
        let (Some(game_id), Some(key)) = (
            opt_text(item.get("gameId"), 500),
            opt_text(item.get("key"), 160),
        ) else {
            continue;
        };
        if !KEY_RE.is_match(&key) || seen.contains(&key) {
            continue;
        }
        seen.insert(key.clone());
        out.items.push(QueuedGame {
            game_id,
            key,
            queued_at: date_text(item.get("queuedAt")).unwrap_or_else(|| iso_of_ms(0)),
        });
    }
    keep_newest(&mut out.items);
    Some(out)
}

/// `items.slice(-MAX_QUEUED_GAMES)`.
fn keep_newest(items: &mut Vec<QueuedGame>) {
    if items.len() > MAX_QUEUED_GAMES {
        items.drain(..items.len() - MAX_QUEUED_GAMES);
    }
}

/// Add a game to the queue: a game already waiting under the same key keeps its place. Keeps at most
/// MAX_QUEUED_GAMES, dropping the oldest.
pub fn enqueue_game(items: &[QueuedGame], next: QueuedGame) -> Vec<QueuedGame> {
    let mut out = items.to_vec();
    if items.iter().any(|i| i.key == next.key) {
        return out;
    }
    out.push(next);
    keep_newest(&mut out);
    out
}

pub fn empty_sent() -> SentFile {
    SentFile {
        version: 1,
        keys: IndexMap::new(),
    }
}

pub fn normalize_sent(raw: &Value) -> Option<SentFile> {
    let raw = as_object(raw)?;
    let mut out = empty_sent();
    if let Some(keys) = raw.get("keys").and_then(as_object) {
        for (key, entry) in keys {
            let Some(entry) = as_object(entry) else {
                continue;
            };
            if !KEY_RE.is_match(key) {
                continue;
            }
            let Some(at) = date_text(entry.get("at")) else {
                continue;
            };
            let Some(result) = entry
                .get("result")
                .and_then(Value::as_str)
                .and_then(|result| result.parse::<SentResult>().ok())
            else {
                continue;
            };
            out.keys.insert(key.clone(), SentEntry { at, result });
        }
    }
    Some(SentFile {
        version: 1,
        keys: trim_sent(out.keys),
    })
}

/// The sent keys within MAX_SENT_KEYS, the oldest forgotten first.
pub fn trim_sent(keys: IndexMap<String, SentEntry>) -> IndexMap<String, SentEntry> {
    if keys.len() <= MAX_SENT_KEYS {
        return keys;
    }
    let mut entries: Vec<(String, SentEntry)> = keys.into_iter().collect();
    // PORT-NOTE: an unreadable date made the JS comparison NaN (an order no sort defines); here it counts as the
    // oldest. Every entry that reaches this has a date that parses (normalize_sent, mark_sent).
    entries.sort_by_cached_key(|(_, entry)| date_parse_ms(&entry.at).unwrap_or(i64::MIN));
    let drop = entries.len() - MAX_SENT_KEYS;
    entries.into_iter().skip(drop).collect()
}
