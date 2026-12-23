//! PC Saves' records, `<userData>/pc-saves.json`: per game (by library id) the save folder the user chose and where
//! its copy in the Emulation folder stands. Writes are serialized and land atomically (temp file + rename); a
//! missing or damaged file reads as empty (a damaged one is kept aside as pc-saves.json.bad).

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use playout_shared::recomp::{RecompCloudConflict, RecompCloudState};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::fs::{rename_retry, RenameRetryOptions};

/// The copy's state: the recompilations' (shared/recomp `RecompCloudState`), the same three-way rule.
pub type SaveCopyState = RecompCloudState;

/// `PcSaveRecord.proposed`: a copy another PC made for what looks like this game.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PcSaveProposed {
    pub name: String,
    pub machine: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PcSaveRecord {
    /// The save folder on this PC (absolute).
    pub folder: String,
    /// The game's stable key (game_metadata_key), frozen when the folder was first chosen: names its copy folder.
    pub key: String,
    /// The game's title when the folder was chosen (the copy folder's readable name, meta.json).
    pub title: String,
    /// The copy folder's name in `<Emulation>/PC Saves`, once chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_folder: Option<String>,
    /// A copy another PC made for what looks like this game (same title, another key): asked about once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed: Option<PcSaveProposed>,
    /// Copy folders the user said are not this game's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declined: Option<Vec<String>>,
    /// The PC whose saves the copy held at the last copy (written as `null` when unknown, as the TS did).
    #[serde(default)]
    pub copy_machine: Option<String>,
    pub state: SaveCopyState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PcSavesFile {
    /// Always 1.
    pub version: u32,
    /// The Emulation folder the last-synced hashes refer to (a change forgets them: a difference is then a
    /// conflict).
    pub saves_root: Option<String>,
    pub games: IndexMap<String, PcSaveRecord>,
}

pub fn empty_pc_saves() -> PcSavesFile {
    PcSavesFile {
        version: 1,
        saves_root: None,
        games: IndexMap::new(),
    }
}

pub fn fresh_copy_state() -> SaveCopyState {
    SaveCopyState {
        enabled: true,
        synced_hash: None,
        local_hash: None,
        synced_at: None,
        pending: false,
        error: None,
        conflict: None,
        fresh_start: None,
    }
}

type Json = serde_json::Map<String, Value>;

/// `typeof v === 'string' ? v : null`.
fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

/// `str(v)` used as a condition: a string that is not empty.
fn text_of(v: Option<&Value>) -> Option<String> {
    str_of(v).filter(|s| !s.is_empty())
}

fn normalize_state(v: Option<&Value>) -> SaveCopyState {
    let empty = Json::new();
    let s = v.and_then(Value::as_object).unwrap_or(&empty);
    let conflict = s.get("conflict").and_then(Value::as_object).and_then(|c| {
        let local_at = text_of(c.get("localAt"))?;
        let cloud_at = text_of(c.get("cloudAt"))?;
        let cloud_device = text_of(c.get("cloudDevice"))?;
        Some(RecompCloudConflict {
            local_at,
            cloud_at,
            cloud_device,
            gone: (c.get("gone") == Some(&Value::Bool(true))).then_some(true),
        })
    });
    SaveCopyState {
        enabled: true,
        synced_hash: str_of(s.get("syncedHash")),
        local_hash: str_of(s.get("localHash")),
        synced_at: str_of(s.get("syncedAt")),
        pending: s.get("pending") == Some(&Value::Bool(true)),
        error: str_of(s.get("error")),
        conflict,
        fresh_start: (s.get("freshStart") == Some(&Value::Bool(true))).then_some(true),
    }
}

pub fn normalize_pc_saves(v: &Value) -> PcSavesFile {
    let mut out = empty_pc_saves();
    let Some(v) = v.as_object() else {
        return out;
    };
    out.saves_root = str_of(v.get("savesRoot"));
    let Some(games) = v.get("games").and_then(Value::as_object) else {
        return out;
    };
    for (id, raw) in games {
        let Some(raw) = raw.as_object() else {
            continue;
        };
        let (Some(folder), Some(key)) = (text_of(raw.get("folder")), text_of(raw.get("key")))
        else {
            continue;
        };
        let proposed = raw
            .get("proposed")
            .and_then(Value::as_object)
            .and_then(|p| {
                Some(PcSaveProposed {
                    name: text_of(p.get("name"))?,
                    machine: text_of(p.get("machine"))?,
                    title: str_of(p.get("title")).unwrap_or_default(),
                })
            });
        let declined = raw.get("declined").and_then(Value::as_array).map(|list| {
            list.iter()
                .filter_map(|d| d.as_str().map(str::to_string))
                .collect::<Vec<String>>()
        });
        out.games.insert(
            id.clone(),
            PcSaveRecord {
                folder,
                title: str_of(raw.get("title")).unwrap_or_else(|| key.clone()),
                key,
                copy_folder: text_of(raw.get("copyFolder")),
                proposed,
                declined,
                copy_machine: str_of(raw.get("copyMachine")),
                state: normalize_state(raw.get("state")),
            },
        );
    }
    out
}

/// The records file, read once and kept; every read and update waits for the ones before it.
///
/// PORT-NOTE: the TS `PcSavesStore` was an interface with one implementation (`createPcSavesStore`); here it is
/// that implementation.
pub struct PcSavesStore {
    file: PathBuf,
    /// The file as last read or written. Its lock is the TS promise chain: held across the whole read or update, and
    /// tokio hands it out in the order it was asked for.
    cached: tokio::sync::Mutex<Option<PcSavesFile>>,
}

impl std::fmt::Debug for PcSavesStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PcSavesStore")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

/// `${file}.bad`, `${file}.<hex>.tmp`: text added to the file's whole name.
fn with_suffix(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

async fn load(file: &Path, cached: &mut Option<PcSavesFile>) -> PcSavesFile {
    if let Some(known) = cached {
        return known.clone();
    }
    let loaded = match tokio::fs::read(file).await {
        Err(_) => empty_pc_saves(),
        // `readFile(file, 'utf8')` never fails on bytes that are not UTF-8 (they read as U+FFFD).
        Ok(bytes) => match serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) {
            Ok(value) => normalize_pc_saves(&value),
            Err(_) => {
                let _ = tokio::fs::copy(file, with_suffix(file, ".bad")).await;
                empty_pc_saves()
            }
        },
    };
    *cached = Some(loaded.clone());
    loaded
}

impl PcSavesStore {
    /// A copy of the records (changing it changes nothing).
    pub async fn read(&self) -> PcSavesFile {
        let mut cached = self.cached.lock().await;
        load(&self.file, &mut cached).await
    }

    /// `f` mutates the copy it gets; written when it returns.
    pub async fn update(
        &self,
        f: impl FnOnce(&mut PcSavesFile) + Send,
    ) -> anyhow::Result<PcSavesFile> {
        self.try_update(|file| {
            f(file);
            Ok(())
        })
        .await
    }

    /// [`PcSavesStore::update`] with an `f` that may fail (the TS `fn` throwing): then nothing is written, and the
    /// records stay as they were.
    pub async fn try_update(
        &self,
        f: impl FnOnce(&mut PcSavesFile) -> anyhow::Result<()> + Send,
    ) -> anyhow::Result<PcSavesFile> {
        let mut cached = self.cached.lock().await;
        let mut copy = load(&self.file, &mut cached).await;
        f(&mut copy)?;
        if let Some(dir) = self.file.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let mut random = [0u8; 4];
        rand::thread_rng().fill_bytes(&mut random);
        let tmp = with_suffix(&self.file, &format!(".{}.tmp", hex::encode(random)));
        tokio::fs::write(&tmp, serde_json::to_string_pretty(&copy)?).await?;
        rename_retry(&tmp, &self.file, RenameRetryOptions::default()).await?;
        *cached = Some(copy.clone());
        Ok(copy)
    }
}

pub fn create_pc_saves_store(file: impl AsRef<Path>) -> PcSavesStore {
    PcSavesStore {
        file: file.as_ref().to_path_buf(),
        cached: tokio::sync::Mutex::new(None),
    }
}
