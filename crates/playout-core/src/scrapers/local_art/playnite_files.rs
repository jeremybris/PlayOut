// Playnite's media as a local art source (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §13.5): when Playnite
// is installed, `%APPDATA%\Playnite\library\files\<playniteGameId>\*` holds the cover / background / icon it
// scraped and `library\games\*.json` (one record per game: `Id`, `GameId` = the store's own id, `CoverImage`,
// `BackgroundImage`, `Icon` as `<playniteGameId>\<file>`, `PluginId` = the library plugin that owns the id) maps a
// store id to that folder. `GameId` is only unique per plugin (itch.io, Amazon, Humble and the ROM importers use
// short numeric ids too), so records are keyed by (plugin, id) with Playnite's well-known plugin GUIDs. Only the
// JSON records are read; Playnite's LiteDB `games.db` is not opened (no native modules).
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use playout_shared::types::{ArtKind, Game, Settings};
use serde_json::Value;

use super::{local_candidate, sniff_local, KeyedMemo, Memo};
use crate::logger::Logger;
use crate::scrapers::types::{ArtCandidate, ArtCandidates, ArtIds, ArtSourceId, LocalArtSource};
use crate::util::fs::{is_directory, list_dir, read_json};
use crate::util::paths::{known_folders, lexical_normalize};
use crate::util::text::js_trim;

const SOURCE_ID: ArtSourceId = ArtSourceId::PlayniteFiles;

struct PlayniteEntry {
    #[allow(dead_code)]
    id: String,
    dir: PathBuf,
    cover: Option<PathBuf>,
    hero: Option<PathBuf>,
    icon: Option<PathBuf>,
}

impl PlayniteEntry {
    /// The record's own file for a kind (`entry[kind]`).
    fn named(&self, kind: ArtKind) -> Option<&PathBuf> {
        match kind {
            ArtKind::Cover => self.cover.as_ref(),
            ArtKind::Hero => self.hero.as_ref(),
            ArtKind::Icon => self.icon.as_ref(),
            _ => None,
        }
    }
}

#[derive(Clone, Default)]
pub struct PlayniteFilesOptions {
    /// Override the Playnite data folder (tests); default `%APPDATA%\Playnite`.
    pub playnite_dir: Option<PathBuf>,
    pub log: Option<Logger>,
}

struct PlayniteIndex {
    #[allow(dead_code)]
    files_dir: PathBuf,
    /// `<plugin guid>|<store id>`, lower-cased -> record.
    by_store_id: HashMap<String, Arc<PlayniteEntry>>,
}

/// Playnite's library plugin GUIDs per store (research §13.5).
pub struct PlaynitePlugins {
    pub steam: &'static str,
    pub gog: &'static str,
    pub epic: &'static str,
    pub ea: &'static str,
    pub xbox: &'static str,
    pub battlenet: &'static str,
    pub ubisoft: &'static str,
}

/// Playnite's library plugin GUIDs per store (research §13.5).
pub const PLAYNITE_PLUGINS: PlaynitePlugins = PlaynitePlugins {
    steam: "cb91dfc9-b977-43bf-8e70-55f46e410fab",
    gog: "aebe8b7c-6dc3-4a66-af31-e7375c6b5e9e",
    epic: "00000002-dbd1-46c6-b5d0-b1ba559d10e4",
    ea: "85dd7072-2f20-4e76-a007-41035e390724",
    xbox: "7e4fbb5e-2ae3-48d4-8ba0-6b30e7a4e287",
    battlenet: "e3c26a3d-d695-4cb7-a769-5ff7612c7edd",
    ubisoft: "c2f038e5-8b92-4877-91f1-da9094155fc5",
};

pub fn playnite_key(plugin_id: &str, game_id: &str) -> String {
    format!("{}|{}", plugin_id.to_lowercase(), game_id.to_lowercase())
}

pub fn default_playnite_dir() -> PathBuf {
    known_folders().app_data.join("Playnite")
}

/// The (plugin, store id) keys a game can be looked up under, lower-cased, in Playnite's per-plugin `GameId` space.
pub fn playnite_keys_of(ids: &ArtIds) -> Vec<String> {
    let steam = ids
        .steam_app_id
        .filter(|id| *id != 0)
        .map(|id| id.to_string());
    let keys: [(&str, Option<&str>); 7] = [
        (PLAYNITE_PLUGINS.steam, steam.as_deref()),
        (PLAYNITE_PLUGINS.gog, ids.gog_product_id.as_deref()),
        (PLAYNITE_PLUGINS.epic, ids.epic_app_name.as_deref()),
        (PLAYNITE_PLUGINS.ea, ids.ea_offer_id.as_deref()),
        (PLAYNITE_PLUGINS.xbox, ids.xbox_store_id.as_deref()),
        (PLAYNITE_PLUGINS.battlenet, ids.battlenet_code.as_deref()),
        (PLAYNITE_PLUGINS.ubisoft, ids.ubisoft_id.as_deref()),
    ];
    keys.iter()
        .filter_map(|(plugin, id)| {
            let id = id.filter(|id| !id.is_empty())?;
            Some(playnite_key(plugin, id))
        })
        .collect()
}

/// A record's text field, trimmed; `None` when it is absent, not text or blank.
///
/// PORT-NOTE: the TS called `.trim()` on whatever the JSON held, so a record with a number in one of these fields
/// threw and made the whole source unavailable for the run. Such a field counts as absent here.
fn field<'a>(record: &'a Value, name: &str) -> Option<&'a str> {
    let text = js_trim(record.get(name)?.as_str()?);
    (!text.is_empty()).then_some(text)
}

/// `normalize(join(filesDir, value))` for a record's `<playniteGameId>\<file>` value.
///
/// PORT-NOTE: the value's separators are split here, so Playnite's backslashes also work where the platform's
/// separator is '/'. A value with a drive or a scheme in it ("C:\art\x.jpg", "https://...") named no file under
/// `filesDir` on Windows either; it counts as none here, because `PathBuf::push` would leave `filesDir` for the drive.
fn record_file(files_dir: &Path, value: Option<&str>) -> Option<PathBuf> {
    let value = value?;
    if cfg!(windows) && value.contains(':') {
        return None;
    }
    let mut path = files_dir.to_path_buf();
    for part in value.split(['\\', '/']).filter(|part| !part.is_empty()) {
        path.push(part);
    }
    Some(lexical_normalize(path))
}

async fn build_index(playnite_dir: PathBuf, log: Option<Logger>) -> Option<Arc<PlayniteIndex>> {
    let files_dir = playnite_dir.join("library").join("files");
    if !is_directory(&files_dir).await {
        return None;
    }
    let started = Instant::now();
    let mut by_store_id: HashMap<String, Arc<PlayniteEntry>> = HashMap::new();
    let games_dir = playnite_dir.join("library").join("games");
    for e in list_dir(&games_dir).await {
        if !e.is_file() || !e.name.to_lowercase().ends_with(".json") {
            continue;
        }
        let Some(record) = read_json::<Value>(games_dir.join(&e.name)).await else {
            continue;
        };
        let (Some(id), Some(store_id), Some(plugin_id)) = (
            field(&record, "Id"),
            field(&record, "GameId"),
            field(&record, "PluginId"),
        ) else {
            continue;
        };
        let entry = PlayniteEntry {
            id: id.to_string(),
            dir: files_dir.join(id),
            cover: record_file(&files_dir, field(&record, "CoverImage")),
            hero: record_file(&files_dir, field(&record, "BackgroundImage")),
            icon: record_file(&files_dir, field(&record, "Icon")),
        };
        by_store_id
            .entry(playnite_key(plugin_id, store_id))
            .or_insert_with(|| Arc::new(entry));
    }
    if let Some(log) = &log {
        log.info(format!(
            "playnite-files: indexed {} game records in {} ms",
            by_store_id.len(),
            (started.elapsed().as_secs_f64() * 1000.0).round()
        ));
    }
    Some(Arc::new(PlayniteIndex {
        files_dir,
        by_store_id,
    }))
}

async fn build_listing(dir: PathBuf) -> Arc<Vec<PathBuf>> {
    Arc::new(
        list_dir(&dir)
            .await
            .into_iter()
            .filter(|e| e.is_file())
            .map(|e| dir.join(&e.name))
            .collect(),
    )
}

pub struct PlayniteFilesSource {
    log: Option<Logger>,
    playnite_dir: PathBuf,
    index: Memo<Option<Arc<PlayniteIndex>>>,
    listings: KeyedMemo<PathBuf, Arc<Vec<PathBuf>>>,
}

pub fn create_playnite_files_source(options: Option<PlayniteFilesOptions>) -> PlayniteFilesSource {
    let options = options.unwrap_or_default();
    PlayniteFilesSource {
        log: options.log,
        playnite_dir: options.playnite_dir.unwrap_or_else(default_playnite_dir),
        index: Memo::new(),
        listings: KeyedMemo::new(),
    }
}

impl PlayniteFilesSource {
    fn index_memo(&self) -> Shared<BoxFuture<'static, Option<Arc<PlayniteIndex>>>> {
        self.index
            .get_or_init(|| build_index(self.playnite_dir.clone(), self.log.clone()).boxed())
    }

    fn listing(&self, dir: &Path) -> Shared<BoxFuture<'static, Arc<Vec<PathBuf>>>> {
        self.listings.get_or_init(dir.to_path_buf(), || {
            build_listing(dir.to_path_buf()).boxed()
        })
    }

    async fn candidate(&self, path: &Path, kind: ArtKind) -> Option<ArtCandidate> {
        let info = sniff_local(path, kind).await?;
        Some(local_candidate(kind, SOURCE_ID, path, &info))
    }
}

#[async_trait]
impl LocalArtSource for PlayniteFilesSource {
    fn id(&self) -> ArtSourceId {
        SOURCE_ID
    }

    async fn is_available(&self, _settings: &Settings) -> anyhow::Result<bool> {
        Ok(self.index_memo().await.is_some())
    }

    async fn index(&self, _settings: &Settings) -> anyhow::Result<()> {
        self.index_memo().await;
        Ok(())
    }

    fn reset(&self) {
        self.index.clear();
        self.listings.clear();
    }

    async fn lookup(
        &self,
        _game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        let mut out = ArtCandidates::default();
        let Some(idx) = self.index_memo().await else {
            return Ok(out);
        };
        let Some(entry) = playnite_keys_of(ids)
            .iter()
            .find_map(|key| idx.by_store_id.get(key))
        else {
            return Ok(out);
        };
        for &kind in kinds {
            if !matches!(kind, ArtKind::Cover | ArtKind::Hero | ArtKind::Icon) {
                continue;
            }
            // The record's own path first, then any other file in the folder that fits the kind.
            let named = entry.named(kind);
            let mut found = match named {
                Some(named) => self.candidate(named, kind).await,
                None => None,
            };
            if found.is_none() {
                let listing = self.listing(&entry.dir).await;
                for path in listing.iter() {
                    if Some(path) == named {
                        continue;
                    }
                    found = self.candidate(path, kind).await;
                    if found.is_some() {
                        break;
                    }
                }
            }
            if let Some(found) = found {
                out.insert(kind, vec![found]);
            }
        }
        Ok(out)
    }
}
