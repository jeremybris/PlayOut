//! What the host sends and receives for the Emulation folder sync (JSON over the host service).

use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::scan::SyncFile;

/// A number as `JSON.stringify` writes it: a whole one without a fraction (`1000`, never `1000.0`).
pub(crate) fn js_number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE {
        serializer.serialize_i64(*value as i64)
    } else {
        // A number that is not finite becomes null, as in JavaScript.
        serializer.serialize_f64(*value)
    }
}

/// The host's answer to "what is in your Emulation folder". Read leniently, as another PC wrote it: entries of the
/// lists that are not what they should be are dropped, a missing list is empty.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationManifest {
    /// The host's Emulation folder (a different folder than last time resets what the client remembers).
    pub root: String,
    /// Its id (FOLDER_ID_FILE): another id than last time resets what the client remembers, like another root.
    pub folder_id: String,
    /// The host's clock when it answered (for the time difference between the PCs); NaN when it sent none.
    #[serde(serialize_with = "js_number")]
    pub now: f64,
    pub files: Vec<SyncFile>,
    /// Paths of files there but not readable right now (an emulator has them open): left alone this pass.
    pub unsettled: Vec<String>,
    /// Links in the host's folder (junctions...): nothing at or under them is synced.
    pub linked: Vec<String>,
    /// Folders the host leaves out besides roms and texturepacks (its ROM folder inside its Emulation folder): left
    /// alone on the client too, so they never read as deleted on the host.
    pub excluded: Vec<String>,
}

/// The texts of a list.
fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `Number.isSafeInteger(v) && v >= 0`.
fn whole(value: &Value) -> Option<u64> {
    let n = value.as_f64()?;
    (n.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&n)).then_some(n as u64)
}

fn sync_file(value: &Value) -> Option<SyncFile> {
    Some(SyncFile {
        path: value.get("path")?.as_str()?.to_string(),
        size: whole(value.get("size")?)?,
        mtime_ms: value.get("mtimeMs")?.as_f64().filter(|t| t.is_finite())?,
        hash: value.get("hash")?.as_str()?.to_string(),
    })
}

impl EmulationManifest {
    /// The answer read from JSON; None when it is no object at all.
    pub fn from_value(value: &Value) -> Option<Self> {
        let doc = value.as_object()?;
        let text = |key: &str| {
            doc.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Some(EmulationManifest {
            root: text("root"),
            folder_id: text("folderId"),
            now: doc.get("now").and_then(Value::as_f64).unwrap_or(f64::NAN),
            files: doc
                .get("files")
                .and_then(Value::as_array)
                .map(|files| files.iter().filter_map(sync_file).collect())
                .unwrap_or_default(),
            unsettled: strings(doc.get("unsettled")),
            linked: strings(doc.get("linked")),
            excluded: strings(doc.get("excluded")),
        })
    }
}

impl<'de> Deserialize<'de> for EmulationManifest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::from_value(&value)
            .ok_or_else(|| serde::de::Error::custom("the host's list of files is not an object"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationCommit {
    /// The upload the bytes were sent under.
    pub id: String,
    pub path: String,
    pub size: u64,
    pub hash: String,
    /// The file's modified time on the client, kept on the host's copy.
    #[serde(serialize_with = "js_number")]
    pub mtime_ms: f64,
    /// The host's copy the client expects to replace (its hash), or None: none (sent as `null`, never left out: the
    /// host refuses a commit without it). A different one refuses (changed).
    pub expect: Option<String>,
    /// Keep the host's copy in its backups first (it lost a conflict).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationDelete {
    pub path: String,
    /// The hash of the host's copy the client expects to delete.
    pub expect: String,
}

/// Uploads go in pieces this size, each one request: the host gives one request 15 s, so a piece must cross even a
/// slow upload link (0.3 Mbit/s) in that time.
pub const UPLOAD_CHUNK_BYTES: usize = 512 * 1024;

/// The Emulation folder sync over one host connection (client side), as host_client.rs provides it. The host
/// refusing something is a `HostRequestError`.
#[async_trait]
pub trait EmulationTransport: Send + Sync {
    async fn manifest(
        &self,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<EmulationManifest>;
    /// Download one file to `dest` (written fresh).
    async fn download(
        &self,
        path: &str,
        dest: &std::path::Path,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()>;
    async fn upload_chunk(
        &self,
        id: &str,
        offset: u64,
        total: u64,
        data: &[u8],
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()>;
    async fn commit(
        &self,
        commit: &EmulationCommit,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()>;
    async fn remove(
        &self,
        request: &EmulationDelete,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()>;
}
