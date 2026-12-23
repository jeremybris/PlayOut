// Which recompilations PlayOut has seen in the catalogs, and since when, so the browser (Settings › Recompilations ›
// Browse) can mark the ones a catalog check turned up as new. Only complete checks (every catalog reached) are
// recorded: entries of a catalog that was offline once would otherwise all look new when it came back.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::releases::date_parse;

/// A recompilation stays "new" this long after it was first seen.
pub const NEW_FOR_MS: i64 = 14 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SeenFile {
    /// The first complete check: everything seen then was already listed, not new.
    pub baseline: String,
    /// Entry id -> when it was first seen (ISO).
    pub ids: IndexMap<String, String>,
}

/// `prev` with the ids not seen before stamped `now_iso` (the first time, everything is the baseline).
pub fn record_seen<I>(prev: Option<&SeenFile>, ids: I, now_iso: &str) -> SeenFile
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let mut out = match prev {
        Some(prev) => prev.clone(),
        None => SeenFile {
            baseline: now_iso.to_string(),
            ids: IndexMap::new(),
        },
    };
    for id in ids {
        out.ids
            .entry(id.as_ref().to_string())
            .or_insert_with(|| now_iso.to_string());
    }
    out
}

/// `prev` with `ids` counted as known since the baseline (never "new"): the recompilations this PC added itself,
/// once PlayOut's list carries them. None while nothing was recorded yet (the first complete check makes them all
/// known).
pub fn record_known<I>(prev: Option<&SeenFile>, ids: I) -> Option<SeenFile>
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let prev = prev?;
    let mut out = prev.clone();
    for id in ids {
        out.ids
            .insert(id.as_ref().to_string(), prev.baseline.clone());
    }
    Some(out)
}

/// JS string order (`a <= b` compares UTF-16 code units).
fn js_compare(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// Whether `id` showed up after the baseline, within NEW_FOR_MS of `now`.
pub fn is_new(seen: Option<&SeenFile>, id: &str, now: DateTime<Utc>) -> bool {
    let Some(seen) = seen else {
        return false;
    };
    let Some(at) = seen.ids.get(id).filter(|at| !at.is_empty()) else {
        return false;
    };
    if js_compare(at, &seen.baseline) != Ordering::Greater {
        return false;
    }
    let Some(ms) = date_parse(at) else {
        return false;
    };
    let now_ms = now.timestamp_millis();
    now_ms - ms < NEW_FOR_MS && ms <= now_ms + 60_000
}

pub async fn read_seen(file: impl AsRef<Path>) -> Option<SeenFile> {
    let bytes = tokio::fs::read(file.as_ref()).await.ok()?;
    // `readFile(file, 'utf8')`: bytes that are not UTF-8 become U+FFFD.
    let text = String::from_utf8_lossy(&bytes);
    let raw: Value = serde_json::from_str(&text).ok()?;
    let baseline = raw.get("baseline")?.as_str()?.to_string();
    let mut ids: IndexMap<String, String> = IndexMap::new();
    match raw.get("ids")? {
        Value::Object(map) => {
            for (k, v) in map {
                if let Some(v) = v.as_str() {
                    ids.insert(k.clone(), v.to_string());
                }
            }
        }
        // `typeof [] === 'object'`: Object.entries gives an array's items under their indexes.
        Value::Array(list) => {
            for (i, v) in list.iter().enumerate() {
                if let Some(v) = v.as_str() {
                    ids.insert(i.to_string(), v.to_string());
                }
            }
        }
        _ => return None,
    }
    Some(SeenFile { baseline, ids })
}

pub async fn write_seen(file: impl AsRef<Path>, seen: &SeenFile) -> anyhow::Result<()> {
    let file = file.as_ref();
    if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut tmp_name: OsString = file.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    tokio::fs::write(&tmp, serde_json::to_string(seen)?).await?;
    tokio::fs::rename(&tmp, file).await?;
    Ok(())
}
