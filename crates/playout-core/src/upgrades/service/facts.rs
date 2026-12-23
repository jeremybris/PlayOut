//! userData\upgrades.json: the per-game facts, and CompactGUI's savings estimates.

use indexmap::IndexMap;
use playout_shared::types::js_num;
use playout_shared::upgrades::{CompressAlgorithm, CompressStateState};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

/// CompactGUI's estimates by Steam app id (0..1 of the size).
pub(super) type Savings = IndexMap<String, f64>;

/// A folder measure kept per game.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct Measure {
    /// The folder measured (a moved game is measured again).
    pub dir: String,
    pub size: i64,
    pub on_disk: i64,
    pub state: CompressStateState,
    /// When (ms since 1970).
    pub at: i64,
}

/// What PlayOut remembers about one game's upgrades.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct GameFacts {
    /// When the shaders were last precompiled (ISO).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled_at: Option<String>,
    /// Why SCSKiller could not precompile this game the last time (shown as a note; a successful run clears it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shaders_unsupported: Option<String>,
    /// When PlayOut last compressed the game (ms since 1970).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compressed_at: Option<i64>,
    /// The algorithm it was compressed with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compress_algorithm: Option<CompressAlgorithm>,
    /// When the DLLs were last updated (ISO).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dlls_updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure: Option<Measure>,
}

/// CompactGUI's estimates and when they were fetched.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct CompactDb {
    pub fetched_at: i64,
    #[serde(serialize_with = "serialize_savings")]
    pub savings: Savings,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct FactsFile {
    pub version: u32,
    pub games: IndexMap<String, GameFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_db: Option<CompactDb>,
}

impl Default for FactsFile {
    fn default() -> Self {
        FactsFile {
            version: 1,
            games: IndexMap::new(),
            compact_db: None,
        }
    }
}

/// One estimate as JavaScript writes a number (`0`, never `0.0`).
struct JsNumber(f64);

impl Serialize for JsNumber {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        js_num::serialize(&self.0, serializer)
    }
}

fn serialize_savings<S: Serializer>(savings: &Savings, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(savings.len()))?;
    for (id, saving) in savings {
        map.serialize_entry(id, &JsNumber(*saving))?;
    }
    map.end()
}

/// The estimates in the order a JavaScript object keeps them (and the original wrote them): the keys that are whole
/// numbers first, from low to high, then the rest as they came.
pub(super) fn in_js_key_order(mut savings: Savings) -> Savings {
    let index = |key: &str| {
        key.parse::<u32>()
            .ok()
            .filter(|n| *n != u32::MAX && n.to_string() == key)
            .unwrap_or(u32::MAX)
    };
    // A stable sort: the other keys keep their order.
    savings.sort_by(|a, _, b, _| index(a).cmp(&index(b)));
    savings
}

/// A JSON number as whole milliseconds or bytes.
fn whole(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|n| n as i64)),
        _ => None,
    }
}

fn text(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_string)
}

fn game_facts_of(v: &Map<String, Value>) -> GameFacts {
    let measure = v.get("measure").and_then(|m| {
        Some(Measure {
            dir: text(m.get("dir"))?,
            size: whole(m.get("size"))?,
            on_disk: whole(m.get("onDisk"))?,
            state: m.get("state")?.as_str()?.parse().ok()?,
            at: whole(m.get("at"))?,
        })
    });
    GameFacts {
        compiled_at: text(v.get("compiledAt")),
        shaders_unsupported: text(v.get("shadersUnsupported")),
        compressed_at: whole(v.get("compressedAt")),
        compress_algorithm: v
            .get("compressAlgorithm")
            .and_then(Value::as_str)
            .and_then(|a| a.parse().ok()),
        dlls_updated_at: text(v.get("dllsUpdatedAt")),
        measure,
    }
}

/// The file's JSON as facts: a value that is not what it should be is left out, never a reason to drop the rest.
pub(super) fn normalize_facts(raw: Value) -> Option<FactsFile> {
    let r = raw.as_object()?;
    let mut games = IndexMap::new();
    if let Some(Value::Object(all)) = r.get("games") {
        for (id, value) in all {
            let facts = match value {
                Value::Object(v) => game_facts_of(v),
                // `typeof [] === 'object'`: an entry without any fact.
                Value::Array(_) => GameFacts::default(),
                _ => continue,
            };
            games.insert(id.clone(), facts);
        }
    }
    let compact_db = r.get("compactDb").and_then(|db| {
        let fetched_at = whole(db.get("fetchedAt"))?;
        let savings: Savings = match db.get("savings")? {
            Value::Object(all) => all
                .iter()
                .filter_map(|(id, saving)| Some((id.clone(), saving.as_f64()?)))
                .collect(),
            Value::Array(all) => all
                .iter()
                .enumerate()
                .filter_map(|(i, saving)| Some((i.to_string(), saving.as_f64()?)))
                .collect(),
            _ => return None,
        };
        Some(CompactDb {
            fetched_at,
            savings,
        })
    });
    Some(FactsFile {
        version: 1,
        games,
        compact_db,
    })
}
