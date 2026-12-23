//! `<dataDir>\overrides.json`: what PlayOut changed outside itself for the home button, with the values it found, so
//! they can be put back even after a crash or a reinstall. Written before the change it records, so a change is
//! never made without its original being kept.

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::game_bar_links::{nullable, present, GameBarLinkRecord};
use super::io::{win32_join, write_file_atomic, HomeButtonIo};

/// One Steam file PlayOut edited.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamFileRecord {
    pub path: String,
    /// The Guide button key's value found before PlayOut's edit; None when the key was absent.
    #[serde(deserialize_with = "nullable")]
    pub original: Option<String>,
    /// Every key PlayOut changed in this file -> its value before the edit (None: absent). Records from before
    /// 0.9.49 have only `original` (the Guide button key).
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub originals: Option<IndexMap<String, Option<String>>>,
    /// A copy of the file as it was, next to overrides.json.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub backup: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamOverrideRecord {
    pub steam_path: String,
    pub files: Vec<SteamFileRecord>,
}

// PORT-NOTE: zod's z.number() also takes a number with a fraction; the values here are DWORDs and a millisecond
// time, which PlayOut only ever writes whole, so they are i64 and a record holding a fraction is set aside as
// unreadable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameBarOverrideRecord {
    /// Value name -> the DWORD found before PlayOut's change (None: absent).
    pub values: IndexMap<String, Option<i64>>,
    /// Game Bar's links (game_bar_links.rs) as they were before PlayOut pointed them at nothing.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub links: Option<IndexMap<String, GameBarLinkRecord>>,
}

/// Set just before PlayOut asks Steam to close for a change and cleared once Steam was started again. Still present
/// at the next start means PlayOut quit or crashed in between: Steam is started then if it is not running.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamClosedRecord {
    pub steam_closed_at: i64,
    /// The steam.exe that was asked to close.
    pub exe: String,
}

/// zod's `z.literal(1)`.
fn version_one<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let version = f64::deserialize(deserializer)?;
    if version == 1.0 {
        Ok(1)
    } else {
        Err(serde::de::Error::custom("version is not 1"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OverridesRecord {
    /// Always 1.
    #[serde(deserialize_with = "version_one")]
    pub version: u32,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub steam: Option<SteamOverrideRecord>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub game_bar: Option<GameBarOverrideRecord>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub steam_closed: Option<SteamClosedRecord>,
}

impl Default for OverridesRecord {
    /// `{ version: 1 }`.
    fn default() -> Self {
        OverridesRecord {
            version: 1,
            steam: None,
            game_bar: None,
            steam_closed: None,
        }
    }
}

/// One section of the record with its new value (None removes it): the `section, value` of TypeScript's `set`.
#[derive(Debug, Clone, PartialEq)]
pub enum OverridesSection {
    Steam(Option<SteamOverrideRecord>),
    GameBar(Option<GameBarOverrideRecord>),
    SteamClosed(Option<SteamClosedRecord>),
}

const SECTIONS: [&str; 3] = ["steam", "gameBar", "steamClosed"];

/// The store of overrides.json. Cloning gives another handle on the same file.
#[derive(Clone)]
pub struct OverridesStore {
    io: Arc<dyn HomeButtonIo>,
    data_dir: String,
    file: String,
}

pub fn create_overrides_store(io: Arc<dyn HomeButtonIo>, data_dir: &str) -> OverridesStore {
    OverridesStore {
        io,
        data_dir: data_dir.to_string(),
        file: win32_join(&[data_dir, "overrides.json"]),
    }
}

impl OverridesStore {
    pub async fn read(&self) -> anyhow::Result<OverridesRecord> {
        let Some(data) = self.io.read_file(Path::new(&self.file)).await? else {
            return Ok(OverridesRecord::default());
        };
        let text = String::from_utf8_lossy(&data);
        if let Ok(record) = serde_json::from_str::<OverridesRecord>(&text) {
            return Ok(record);
        }
        // An unreadable record is kept aside rather than overwritten: it may hold the only copy of an original.
        let bad = format!("{}.bad", self.file);
        let _ = self
            .io
            .copy_file(Path::new(&self.file), Path::new(&bad))
            .await;
        Ok(OverridesRecord::default())
    }

    /// Replace one section (None removes it).
    pub async fn set(&self, section: OverridesSection) -> anyhow::Result<()> {
        let current = self.read().await?;
        let (name, value): (&str, Option<Value>) = match &section {
            OverridesSection::Steam(v) => {
                ("steam", v.as_ref().map(serde_json::to_value).transpose()?)
            }
            OverridesSection::GameBar(v) => {
                ("gameBar", v.as_ref().map(serde_json::to_value).transpose()?)
            }
            OverridesSection::SteamClosed(v) => (
                "steamClosed",
                v.as_ref().map(serde_json::to_value).transpose()?,
            ),
        };
        let existing: [Option<Value>; 3] = [
            current
                .steam
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?,
            current
                .game_bar
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?,
            current
                .steam_closed
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?,
        ];
        // `{ ...current, [section]: value }`: a section already there keeps its place, a new one goes last.
        let mut next = serde_json::Map::new();
        next.insert("version".to_string(), Value::from(1));
        for (key, was) in SECTIONS.iter().zip(existing) {
            let Some(was) = was else { continue };
            if *key == name {
                if let Some(value) = &value {
                    next.insert(name.to_string(), value.clone());
                }
            } else {
                next.insert((*key).to_string(), was);
            }
        }
        if !next.contains_key(name) {
            if let Some(value) = value {
                next.insert(name.to_string(), value);
            }
        }
        self.io.mkdir(Path::new(&self.data_dir)).await?;
        let text = serde_json::to_string_pretty(&Value::Object(next))?;
        write_file_atomic(self.io.as_ref(), Path::new(&self.file), text.as_bytes()).await
    }
}
