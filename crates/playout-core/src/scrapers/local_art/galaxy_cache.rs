// GOG Galaxy's webcache as a local art source (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §13.3): Galaxy
// keeps a vertical cover, a hero and an icon for every game of every connected store (Steam, Epic, GOG, EA/Origin,
// Xbox, Battle.net), owned or not, under `%ProgramData%\GOG.com\Galaxy\webcache\<userId>\<platform>\<externalId>\`.
// The folder is self-describing (kind by file suffix), so `galaxy-2.0.db` is never opened.
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use playout_shared::types::{ArtKind, Game, Settings};
use serde::{Deserialize, Serialize};

use super::{is_digits, local_candidate, sniff_local, KeyedMemo, Memo};
use crate::logger::Logger;
use crate::scrapers::types::{ArtCandidate, ArtCandidates, ArtIds, ArtSourceId, LocalArtSource};
use crate::util::fs::list_dir;
use crate::util::paths::known_folders;

const SOURCE_ID: ArtSourceId = ArtSourceId::GalaxyCache;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GalaxyPlatform {
    #[serde(rename = "steam")]
    Steam,
    #[serde(rename = "epic")]
    Epic,
    #[serde(rename = "gog")]
    Gog,
    #[serde(rename = "origin")]
    Origin,
    #[serde(rename = "xboxone")]
    Xboxone,
    #[serde(rename = "battlenet")]
    Battlenet,
}

impl GalaxyPlatform {
    /// The original string: the platform's folder name in the webcache.
    pub fn as_str(&self) -> &'static str {
        match self {
            GalaxyPlatform::Steam => "steam",
            GalaxyPlatform::Epic => "epic",
            GalaxyPlatform::Gog => "gog",
            GalaxyPlatform::Origin => "origin",
            GalaxyPlatform::Xboxone => "xboxone",
            GalaxyPlatform::Battlenet => "battlenet",
        }
    }
}

impl fmt::Display for GalaxyPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GalaxyPlatform {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        GALAXY_PLATFORMS
            .iter()
            .copied()
            .find(|p| p.as_str() == value)
            .ok_or_else(|| anyhow::anyhow!("unknown GalaxyPlatform: {value}"))
    }
}

pub const GALAXY_PLATFORMS: [GalaxyPlatform; 6] = [
    GalaxyPlatform::Steam,
    GalaxyPlatform::Epic,
    GalaxyPlatform::Gog,
    GalaxyPlatform::Origin,
    GalaxyPlatform::Xboxone,
    GalaxyPlatform::Battlenet,
];

/// File name suffix per kind: `<sha256>_glx_<suffix>.webp`. `None` for the kinds Galaxy keeps nothing of.
fn suffix_of(kind: ArtKind) -> Option<&'static str> {
    match kind {
        ArtKind::Cover => Some("_glx_vertical_cover.webp"),
        ArtKind::Hero => Some("_glx_bg_top_padding_7.webp"),
        ArtKind::Icon => Some("_glx_square_icon_v2.webp"),
        _ => None,
    }
}

#[derive(Clone, Default)]
pub struct GalaxyCacheOptions {
    /// Override the webcache root (tests); default `%ProgramData%\GOG.com\Galaxy\webcache`.
    pub webcache_dir: Option<PathBuf>,
    pub log: Option<Logger>,
}

pub fn default_galaxy_webcache_dir() -> PathBuf {
    known_folders()
        .program_data
        .join("GOG.com")
        .join("Galaxy")
        .join("webcache")
}

/// One (platform, id) pair of [`galaxy_keys_of`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GalaxyKey {
    pub platform: GalaxyPlatform,
    pub id: String,
}

/// The (platform, id) pairs a game can be looked up under, in Galaxy's own id spaces.
pub fn galaxy_keys_of(ids: &ArtIds) -> Vec<GalaxyKey> {
    let mut keys: Vec<GalaxyKey> = Vec::new();
    let mut push = |platform: GalaxyPlatform, id: &str| {
        keys.push(GalaxyKey {
            platform,
            id: id.to_string(),
        })
    };
    // A JS truthiness test: an appid of 0 and an empty id are no id.
    if let Some(app_id) = ids.steam_app_id.filter(|id| *id != 0) {
        push(GalaxyPlatform::Steam, &app_id.to_string());
    }
    if let Some(id) = ids.epic_app_name.as_deref().filter(|id| !id.is_empty()) {
        push(GalaxyPlatform::Epic, id);
    }
    if let Some(id) = ids.gog_product_id.as_deref().filter(|id| !id.is_empty()) {
        push(GalaxyPlatform::Gog, id);
    }
    if let Some(id) = ids.ea_offer_id.as_deref().filter(|id| !id.is_empty()) {
        push(GalaxyPlatform::Origin, id);
    }
    // Galaxy keys Xbox by its own numeric id, not the PFN or the store id; only numeric values can match a folder.
    for xbox in [ids.xbox_title_id.as_deref(), ids.xbox_store_id.as_deref()] {
        if let Some(id) = xbox.filter(|id| is_digits(id)) {
            push(GalaxyPlatform::Xboxone, id);
        }
    }
    if let Some(id) = ids.battlenet_code.as_deref().filter(|id| !id.is_empty()) {
        push(GalaxyPlatform::Battlenet, id);
    }
    keys
}

struct GalaxyIndex {
    /// platform -> lower-cased external id -> entry folder.
    entries: IndexMap<GalaxyPlatform, IndexMap<String, PathBuf>>,
}

/// Lower-cased file name -> absolute path, in the folder's own order.
type Listing = Arc<IndexMap<String, PathBuf>>;

pub struct GalaxyCacheSource {
    log: Option<Logger>,
    webcache_dir: PathBuf,
    index: Memo<Option<Arc<GalaxyIndex>>>,
    /// Entry folder -> lower-cased file name -> absolute path, memoised per run.
    listings: KeyedMemo<PathBuf, Listing>,
}

pub fn create_galaxy_cache_source(options: Option<GalaxyCacheOptions>) -> GalaxyCacheSource {
    let options = options.unwrap_or_default();
    GalaxyCacheSource {
        log: options.log,
        webcache_dir: options
            .webcache_dir
            .unwrap_or_else(default_galaxy_webcache_dir),
        index: Memo::new(),
        listings: KeyedMemo::new(),
    }
}

async fn build_index(webcache_dir: PathBuf, log: Option<Logger>) -> Option<Arc<GalaxyIndex>> {
    let started = Instant::now();
    // The one numeric folder is the Galaxy user; `common` and `<n>-overlay` are Chromium profiles.
    let users: Vec<_> = list_dir(&webcache_dir)
        .await
        .into_iter()
        .filter(|e| e.is_directory() && is_digits(&e.name))
        .collect();
    if users.is_empty() {
        return None;
    }
    let mut entries: IndexMap<GalaxyPlatform, IndexMap<String, PathBuf>> = IndexMap::new();
    let mut total = 0usize;
    for user in &users {
        for platform in GALAXY_PLATFORMS {
            let dir = webcache_dir.join(&user.name).join(platform.as_str());
            let mut map = entries.get(&platform).cloned().unwrap_or_default();
            for e in list_dir(&dir).await {
                if !e.is_directory() {
                    continue;
                }
                let key = e.name.to_lowercase();
                if !map.contains_key(&key) {
                    map.insert(key, dir.join(&e.name));
                }
            }
            total += map.len();
            if !map.is_empty() {
                entries.insert(platform, map);
            }
        }
    }
    if total == 0 {
        return None;
    }
    if let Some(log) = &log {
        log.info(format!(
            "galaxy-cache: indexed {total} entries over {} platforms in {} ms",
            entries.len(),
            (started.elapsed().as_secs_f64() * 1000.0).round()
        ));
    }
    Some(Arc::new(GalaxyIndex { entries }))
}

async fn build_listing(dir: PathBuf) -> Listing {
    let mut names: IndexMap<String, PathBuf> = IndexMap::new();
    for f in list_dir(&dir).await {
        if f.is_file() {
            names.insert(f.name.to_lowercase(), dir.join(&f.name));
        }
    }
    Arc::new(names)
}

impl GalaxyCacheSource {
    fn index_memo(&self) -> Shared<BoxFuture<'static, Option<Arc<GalaxyIndex>>>> {
        self.index
            .get_or_init(|| build_index(self.webcache_dir.clone(), self.log.clone()).boxed())
    }

    fn listing(&self, dir: &Path) -> Shared<BoxFuture<'static, Listing>> {
        self.listings.get_or_init(dir.to_path_buf(), || {
            build_listing(dir.to_path_buf()).boxed()
        })
    }

    async fn candidate(&self, dir: &Path, kind: ArtKind) -> Option<ArtCandidate> {
        let suffix = suffix_of(kind)?;
        let listing = self.listing(dir).await;
        for (name, path) in listing.iter() {
            if !name.ends_with(suffix) {
                continue;
            }
            let Some(info) = sniff_local(path, kind).await else {
                continue;
            };
            return Some(local_candidate(kind, SOURCE_ID, path, &info));
        }
        None
    }

    /// External ids present for a platform, for the `--art-bench` probe.
    pub async fn cached_ids(&self, platform: GalaxyPlatform) -> Vec<String> {
        match self.index_memo().await {
            Some(idx) => idx
                .entries
                .get(&platform)
                .map(|ids| ids.keys().cloned().collect())
                .unwrap_or_default(),
            None => Vec::new(),
        }
    }
}

#[async_trait]
impl LocalArtSource for GalaxyCacheSource {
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
        let mut dirs: Vec<&PathBuf> = Vec::new();
        for key in galaxy_keys_of(ids) {
            let dir = idx
                .entries
                .get(&key.platform)
                .and_then(|ids| ids.get(&key.id.to_lowercase()));
            if let Some(dir) = dir {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
        if dirs.is_empty() {
            return Ok(out);
        }
        for &kind in kinds {
            if !matches!(kind, ArtKind::Cover | ArtKind::Hero | ArtKind::Icon) {
                continue;
            }
            for dir in &dirs {
                if let Some(found) = self.candidate(dir, kind).await {
                    out.insert(kind, vec![found]);
                    break;
                }
            }
        }
        Ok(out)
    }
}
