//! The metadata cloud's files in userData/metadata-cloud: config.json (relay URL, the owner token encrypted with
//! safeStorage like accounts.json, the install's random suggestion id), cache.json (the last all.json and its ETag, so
//! the cloud's corrections show offline and at once on start) and queue.json (edits waiting to be published or
//! suggested, and recompilations added in the browser waiting to be published or suggested). Whatever a file holds is
//! reduced to valid values: a damaged entry is dropped, never an exception.
use std::collections::HashSet;
use std::str::FromStr;

use indexmap::IndexMap;
use playout_shared::metadata_cloud::{merge_metadata_fields, MetadataTokenState};
use playout_shared::metadata_edit::{MetadataEdit, MetadataEditField};
use playout_shared::recomp::{CloudRecomp, RecompHost};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::recomps::{
    github_repo_of, is_safe_line, js_trim, parse_cloud_recomp, parse_cloud_recomps,
    recomp_console_of, utf16_len, CLOUD_RECOMP_BLURB_MAX, CLOUD_RECOMP_GAME_MAX,
};
use crate::game_database::files::date_parse_ms;
use crate::metadata_edits::schema::safe_parse_metadata_edit;
use crate::recomp::catalog::repo_key;

/// The owner token as config.json holds it: base64 of safeStorage.encryptString(token), or plain when encryption is
/// unavailable.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CloudConfigToken {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CloudConfigFile {
    /// Always 1.
    pub version: u32,
    /// Random id sent with suggestions (the relay's per-install rate limit); not tied to the user.
    pub client_id: String,
    pub relay_url: String,
    pub suggest_edits: bool,
    /// The owner token: base64 of safeStorage.encryptString(token), or plain when encryption is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<CloudConfigToken>,
    /// Never `MetadataTokenState::None` (a config without a token has no state at all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_state: Option<MetadataTokenState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_login: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_checked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_error: Option<String>,
}

// The fields are in the order normalize_cache writes them (JSON.stringify keeps the order the keys were set in).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CloudCacheFile {
    /// Always 1.
    pub version: u32,
    /// key -> fields, as all.json had them (validated again when applied).
    pub games: IndexMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_at: Option<String>,
    /// The relay URL the repository announces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// all.json's `recomps` (PlayOut's list of recompilations, parse_cloud_recomps). Absent in a cache an older
    /// PlayOut wrote, which never read them: such a cache's ETag is not sent, so the next download brings them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recomps: Option<Vec<CloudRecomp>>,
    /// The owner's own recompilation publishes all.json may not carry yet (as `pending`), by id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_recomps: Option<IndexMap<String, PendingRecomp>>,
    /// The owner's own writes to main (publishes and approvals) that all.json may not carry yet (the Action rebuilds
    /// it after the push, and the raw CDN caches it for minutes): laid over every downloaded all.json until one
    /// carries them, a newer build replaces them, or they are older than PENDING_MAX_MS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<IndexMap<String, PendingWrite>>,
}

/// One owner publish of a recompilation waiting for all.json.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingRecomp {
    pub recomp: CloudRecomp,
    pub at: String,
}

/// One owner write waiting for all.json: the game's whole fields on main after the write, and when it was made.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingWrite {
    pub fields: MetadataEdit,
    pub at: String,
}

/// An edit waiting to be published (owner) or suggested (anyone else); delivery decides which when it runs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedEdit {
    pub key: String,
    pub title: String,
    pub fields: MetadataEdit,
    pub queued_at: String,
    pub attempts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// A recompilation added in the browser, waiting to be published (owner) or suggested (anyone else).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedRecomp {
    /// "github:<owner>/<repo>".
    pub id: String,
    /// "<owner>/<repo>" as GitHub spells it.
    pub repo: String,
    pub game: String,
    pub system_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blurb: Option<String>,
    pub queued_at: String,
    pub attempts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueueFile {
    /// Always 1.
    pub version: u32,
    pub items: Vec<QueuedEdit>,
    /// Kept apart from the edits: an older PlayOut reads only `items` (and drops this list when it saves).
    pub recomps: Vec<QueuedRecomp>,
}

/// The most edits kept waiting; the oldest go first when there are more.
pub const MAX_QUEUED: usize = 200;

/// `new Date(0).toISOString()`.
const EPOCH_ISO: &str = "1970-01-01T00:00:00.000Z";

/// A text of 1 to `max` UTF-16 units, or None.
fn opt_text(v: Option<&Value>, max: usize) -> Option<String> {
    let text = v?.as_str()?;
    let length = utf16_len(text);
    (length > 0 && length <= max).then(|| text.to_string())
}

/// `typeof v === 'number' && Number.isInteger(v) && v >= 0 ? v : 0` (a count of attempts).
fn attempts_of(v: Option<&Value>) -> i64 {
    let Some(number) = v.and_then(Value::as_f64) else {
        return 0;
    };
    // Past 2^53 a JSON number is an integer in JS too, but no count of attempts gets there: it stays within i64.
    if number.fract() == 0.0 && number >= 0.0 && number <= i64::MAX as f64 {
        number as i64
    } else {
        0
    }
}

/// `/^[A-Za-z0-9_-]{8,64}$/`
fn is_client_id(text: &str) -> bool {
    (8..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn new_client_id() -> String {
    Uuid::new_v4().simple().to_string()
}

pub fn default_config() -> CloudConfigFile {
    CloudConfigFile {
        version: 1,
        client_id: new_client_id(),
        relay_url: String::new(),
        suggest_edits: true,
        token: None,
        token_state: None,
        token_login: None,
        token_checked_at: None,
        token_error: None,
    }
}

pub fn normalize_config(raw: &Value) -> Option<CloudConfigFile> {
    let raw = raw.as_object()?;
    let mut out = default_config();
    if let Some(id) = raw.get("clientId").and_then(Value::as_str) {
        if is_client_id(id) {
            out.client_id = id.to_string();
        }
    }
    out.relay_url = opt_text(raw.get("relayUrl"), 500).unwrap_or_default();
    if raw.get("suggestEdits") == Some(&Value::Bool(false)) {
        out.suggest_edits = false;
    }
    if let Some(token) = raw.get("token").and_then(Value::as_object) {
        let encrypted = opt_text(token.get("encrypted"), 10_000);
        let plain = opt_text(token.get("plain"), 500);
        if encrypted.is_some() {
            out.token = Some(CloudConfigToken {
                encrypted,
                plain: None,
            });
        } else if plain.is_some() {
            out.token = Some(CloudConfigToken {
                encrypted: None,
                plain,
            });
        }
    }
    if out.token.is_some() {
        out.token_state = Some(
            raw.get("tokenState")
                .and_then(Value::as_str)
                .and_then(|state| MetadataTokenState::from_str(state).ok())
                .filter(|state| *state != MetadataTokenState::None)
                .unwrap_or(MetadataTokenState::Unchecked),
        );
        out.token_login = opt_text(raw.get("tokenLogin"), 100);
        out.token_checked_at = opt_text(raw.get("tokenCheckedAt"), 64);
        out.token_error = opt_text(raw.get("tokenError"), 500);
    }
    Some(out)
}

pub fn empty_cache() -> CloudCacheFile {
    CloudCacheFile {
        version: 1,
        games: IndexMap::new(),
        etag: None,
        last_sync_at: None,
        generated_at: None,
        relay_url: None,
        recomps: None,
        pending_recomps: None,
        pending: None,
    }
}

/// `at` when it is a date of at most 64 characters (`optText(at, 64)` and `!Number.isNaN(Date.parse(at))`).
fn date_text(v: Option<&Value>) -> Option<String> {
    opt_text(v, 64).filter(|at| date_parse_ms(at).is_some())
}

pub fn normalize_cache(raw: &Value) -> Option<CloudCacheFile> {
    let raw = raw.as_object()?;
    let mut out = empty_cache();
    out.etag = opt_text(raw.get("etag"), 300);
    out.last_sync_at = opt_text(raw.get("lastSyncAt"), 64);
    out.generated_at = opt_text(raw.get("generatedAt"), 64);
    out.relay_url = opt_text(raw.get("relayUrl"), 500);
    if let Some(games) = raw.get("games").and_then(Value::as_object) {
        out.games = games
            .iter()
            .map(|(key, fields)| (key.clone(), fields.clone()))
            .collect();
    }
    if let Some(recomps) = raw.get("recomps").filter(|v| v.is_array()) {
        out.recomps = Some(parse_cloud_recomps(recomps));
    }
    if let Some(entries) = raw.get("pendingRecomps").and_then(Value::as_object) {
        let mut pending: IndexMap<String, PendingRecomp> = IndexMap::new();
        for entry in entries.values() {
            let Some(entry) = entry.as_object() else {
                continue;
            };
            let recomp = parse_cloud_recomp(entry.get("recomp").unwrap_or(&Value::Null));
            let at = date_text(entry.get("at"));
            let (Some(recomp), Some(at)) = (recomp, at) else {
                continue;
            };
            pending.insert(recomp.id.clone(), PendingRecomp { recomp, at });
        }
        if !pending.is_empty() {
            out.pending_recomps = Some(pending);
        }
    }
    if let Some(entries) = raw.get("pending").and_then(Value::as_object) {
        let mut pending: IndexMap<String, PendingWrite> = IndexMap::new();
        for (key, entry) in entries {
            let Some(entry) = entry.as_object() else {
                continue;
            };
            if key.is_empty() || utf16_len(key) > 300 {
                continue;
            }
            let fields = safe_parse_metadata_edit(entry.get("fields").unwrap_or(&Value::Null));
            let at = date_text(entry.get("at"));
            let (Some(fields), Some(at)) = (fields, at) else {
                continue;
            };
            if fields.is_empty() {
                continue;
            }
            pending.insert(key.clone(), PendingWrite { fields, at });
        }
        if !pending.is_empty() {
            out.pending = Some(pending);
        }
    }
    Some(out)
}

pub fn empty_queue() -> QueueFile {
    QueueFile {
        version: 1,
        items: Vec::new(),
        recomps: Vec::new(),
    }
}

/// A waiting recompilation as stored, or None when it is not a valid one.
pub fn parse_queued_recomp(item: &Value) -> Option<QueuedRecomp> {
    let item = item.as_object()?;
    let repo = github_repo_of(item.get("repo").unwrap_or(&Value::Null))?;
    let id = item.get("id").and_then(Value::as_str)?;
    if id != repo_key(RecompHost::Github, &repo) {
        return None;
    }
    let system_id = recomp_console_of(item.get("systemId"))?;
    let game = item
        .get("game")
        .and_then(Value::as_str)
        .map(js_trim)
        .unwrap_or("");
    if game.is_empty() || utf16_len(game) > CLOUD_RECOMP_GAME_MAX || !is_safe_line(game) {
        return None;
    }
    // The length and the safety are those of the blurb as stored; what is kept is trimmed.
    let blurb = item
        .get("blurb")
        .and_then(Value::as_str)
        .filter(|blurb| {
            !js_trim(blurb).is_empty()
                && utf16_len(blurb) <= CLOUD_RECOMP_BLURB_MAX
                && is_safe_line(blurb)
        })
        .map(|blurb| js_trim(blurb).to_string());
    Some(QueuedRecomp {
        id: id.to_string(),
        repo,
        game: game.to_string(),
        system_id: system_id.to_string(),
        blurb,
        queued_at: opt_text(item.get("queuedAt"), 64).unwrap_or_else(|| EPOCH_ISO.to_string()),
        attempts: attempts_of(item.get("attempts")),
        last_error: opt_text(item.get("lastError"), 500),
    })
}

/// `list.slice(-MAX_QUEUED)`: the newest MAX_QUEUED.
fn newest<T>(mut list: Vec<T>) -> Vec<T> {
    let over = list.len().saturating_sub(MAX_QUEUED);
    list.drain(..over);
    list
}

pub fn normalize_queue(raw: &Value) -> Option<QueueFile> {
    let raw = raw.as_object()?;
    let mut out = empty_queue();
    let list = |name: &str| -> &[Value] {
        raw.get(name)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    };
    for item in list("items") {
        let Some(item) = item.as_object() else {
            continue;
        };
        let key = opt_text(item.get("key"), 300);
        let fields = safe_parse_metadata_edit(item.get("fields").unwrap_or(&Value::Null));
        let (Some(key), Some(fields)) = (key, fields) else {
            continue;
        };
        if fields.is_empty() {
            continue;
        }
        out.items.push(QueuedEdit {
            title: opt_text(item.get("title"), 300).unwrap_or_else(|| key.clone()),
            key,
            fields,
            queued_at: opt_text(item.get("queuedAt"), 64).unwrap_or_else(|| EPOCH_ISO.to_string()),
            attempts: attempts_of(item.get("attempts")),
            last_error: opt_text(item.get("lastError"), 500),
        });
    }
    out.items = newest(out.items);
    let mut ids: HashSet<String> = HashSet::new();
    for item in list("recomps") {
        let Some(r) = parse_queued_recomp(item) else {
            continue;
        };
        if !ids.insert(r.id.clone()) {
            continue;
        }
        out.recomps.push(r);
    }
    out.recomps = newest(out.recomps);
    Some(out)
}

/// Add an edit to the queue: an edit already waiting for the same game takes the new fields over its own (one
/// suggestion per game), and moves to the end. Keeps at most MAX_QUEUED, dropping the oldest.
pub fn enqueue_edit(items: &[QueuedEdit], next: QueuedEdit) -> Vec<QueuedEdit> {
    enqueue_edit_reporting(items, next).items
}

/// What enqueue_edit_reporting returns: the queue, and the edits that no longer fit in it.
#[derive(Debug, Clone, PartialEq)]
pub struct EnqueueEditReport {
    pub items: Vec<QueuedEdit>,
    pub dropped: Vec<QueuedEdit>,
}

/// enqueue_edit, also returning the oldest edits it dropped to stay within MAX_QUEUED.
pub fn enqueue_edit_reporting(items: &[QueuedEdit], next: QueuedEdit) -> EnqueueEditReport {
    let merged = match items.iter().find(|i| i.key == next.key) {
        Some(existing) => QueuedEdit {
            fields: merge_metadata_fields(Some(&existing.fields), &next.fields),
            attempts: 0,
            ..next
        },
        None => next,
    };
    let mut all: Vec<QueuedEdit> = items
        .iter()
        .filter(|i| i.key != merged.key)
        .cloned()
        .collect();
    all.push(merged);
    let over = all.len().saturating_sub(MAX_QUEUED);
    let kept = all.split_off(over);
    EnqueueEditReport {
        items: kept,
        dropped: all,
    }
}

/// The queue without the given fields of `key`'s waiting edit (all of them when `fields` is None): a field the
/// user reset must not be sent later. An edit left with no field is removed.
pub fn prune_queued(
    items: &[QueuedEdit],
    key: &str,
    fields: Option<&[MetadataEditField]>,
) -> Vec<QueuedEdit> {
    let mut out: Vec<QueuedEdit> = Vec::new();
    for item in items {
        if item.key != key {
            out.push(item.clone());
            continue;
        }
        let Some(fields) = fields else {
            continue;
        };
        let mut rest = item.fields.clone();
        for field in fields {
            rest.clear(*field);
        }
        if !rest.is_empty() {
            out.push(QueuedEdit {
                fields: rest,
                ..item.clone()
            });
        }
    }
    out
}
