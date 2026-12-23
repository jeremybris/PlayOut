// <generated-mods> (keep this block; module list is generated)
pub mod esde_media;
#[cfg(test)]
mod esde_media_tests;
pub mod galaxy_cache;
#[cfg(test)]
mod galaxy_cache_tests;
#[cfg(test)]
mod index_tests;
pub mod playnite_files;
#[cfg(test)]
mod playnite_files_tests;
pub mod steam_cache;
#[cfg(test)]
mod steam_cache_tests;
// </generated-mods>
#[cfg(test)]
mod test_support;

// Local art registry (docs/ARCHITECTURE.md §4.6 "Art pipeline"): the caches on this PC that already hold art for
// owned games, asked in order before any download. Availability and each source's index are decided once per run
// (first lookup) and dropped by `reset()` when both lanes drain, so the next scan sees new files. Zero network.

use std::collections::HashMap;
use std::hash::Hash;
use std::path::Path;
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use playout_shared::types::{ArtKind, Game, Settings};

use super::image_sniff::{sniff_for_kind, ImageInfo};
use super::types::{ArtCandidate, ArtCandidates, ArtIds, ArtSourceId, LocalArtSource};
use crate::logger::Logger;
use crate::store::settings_store::SettingsStore;

pub use self::esde_media::{
    create_esde_media_source, parse_gamelist_media, rom_key, EsdeMediaOptions,
};
pub use self::galaxy_cache::{
    create_galaxy_cache_source, galaxy_keys_of, GalaxyCacheOptions, GalaxyCacheSource,
    GalaxyPlatform, GALAXY_PLATFORMS,
};
pub use self::playnite_files::{
    create_playnite_files_source, playnite_keys_of, PlayniteFilesOptions,
};
pub use self::steam_cache::{
    create_steam_cache_source, parse_asset_cache, parse_binary_vdf, SteamCacheOptions,
    SteamCacheSource,
};

// ---------------------------------------------------------------------------
// What the four sources share
// ---------------------------------------------------------------------------

/// A memoised promise (`promise ??= build()`): every caller awaits the one run, and `clear` drops the memo so the
/// next caller starts a new one (a run in flight still answers those already waiting on it).
pub(crate) struct Memo<T: Clone> {
    slot: Mutex<Option<Shared<BoxFuture<'static, T>>>>,
}

impl<T: Clone> Memo<T> {
    pub(crate) fn new() -> Self {
        Memo {
            slot: Mutex::new(None),
        }
    }

    pub(crate) fn get_or_init(
        &self,
        build: impl FnOnce() -> BoxFuture<'static, T>,
    ) -> Shared<BoxFuture<'static, T>> {
        let mut slot = self.slot.lock();
        match &*slot {
            Some(pending) => pending.clone(),
            None => {
                let pending = build().shared();
                *slot = Some(pending.clone());
                pending
            }
        }
    }

    pub(crate) fn clear(&self) {
        *self.slot.lock() = None;
    }
}

/// A `Map<key, Promise<value>>` memo: one run per key until `clear`.
pub(crate) struct KeyedMemo<K: Eq + Hash, T: Clone> {
    slots: Mutex<HashMap<K, Shared<BoxFuture<'static, T>>>>,
}

impl<K: Eq + Hash, T: Clone> KeyedMemo<K, T> {
    pub(crate) fn new() -> Self {
        KeyedMemo {
            slots: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn get_or_init(
        &self,
        key: K,
        build: impl FnOnce() -> BoxFuture<'static, T>,
    ) -> Shared<BoxFuture<'static, T>> {
        let mut slots = self.slots.lock();
        if let Some(pending) = slots.get(&key) {
            return pending.clone();
        }
        let pending = build().shared();
        slots.insert(key, pending.clone());
        pending
    }

    pub(crate) fn clear(&self) {
        self.slots.lock().clear();
    }
}

/// Sniff a file on disk and apply the kind's rules: the image's header facts when it passes, else `None`.
pub(crate) async fn sniff_local(path: &Path, kind: ArtKind) -> Option<ImageInfo> {
    let sniffed = sniff_for_kind(path, kind).await?;
    Some(sniffed.info)
}

/// The candidate of a local source for a file that passed [`sniff_local`].
pub(crate) fn local_candidate(
    kind: ArtKind,
    source: ArtSourceId,
    path: &Path,
    info: &ImageInfo,
) -> ArtCandidate {
    ArtCandidate {
        kind,
        source,
        path: Some(path.to_string_lossy().into_owned()),
        url: None,
        width: Some(info.width.into()),
        height: Some(info.height.into()),
        policy: None,
    }
}

/// Node's `path.extname` of a file name: from its last dot, none for a name that only starts with one.
pub(crate) fn extname(name: &str) -> &str {
    if name == ".." {
        return "";
    }
    match name.rfind('.') {
        Some(0) | None => "",
        Some(i) => &name[i..],
    }
}

/// True for a run of ASCII digits (`/^\d+$/`).
pub(crate) fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Where the registry reads the settings from (`{ get(): Settings }`): the settings store, or a closure in tests.
pub trait LocalArtSettings: Send + Sync {
    fn get(&self) -> Settings;
}

impl LocalArtSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }
}

impl<F: Fn() -> Settings + Send + Sync> LocalArtSettings for F {
    fn get(&self) -> Settings {
        self()
    }
}

pub struct LocalArtRegistryDeps {
    pub settings: Arc<dyn LocalArtSettings>,
    pub log: Logger,
    /// Override the source list (tests, the probe); default = steam-cache, galaxy-cache, esde-media, playnite-files.
    pub sources: Option<Vec<Arc<dyn LocalArtSource>>>,
}

type SourceList = Arc<Vec<Arc<dyn LocalArtSource>>>;

pub struct LocalArtRegistry {
    pub sources: Vec<Arc<dyn LocalArtSource>>,
    settings: Arc<dyn LocalArtSettings>,
    log: Logger,
    available: Memo<SourceList>,
}

/// The sources in lookup order; the Steam cache first because it is the largest and the fastest to index.
pub fn default_local_art_sources(log: Logger) -> Vec<Arc<dyn LocalArtSource>> {
    vec![
        Arc::new(create_steam_cache_source(Some(SteamCacheOptions {
            steam_root: None,
            log: Some(log.clone()),
        }))),
        Arc::new(create_galaxy_cache_source(Some(GalaxyCacheOptions {
            webcache_dir: None,
            log: Some(log.clone()),
        }))),
        Arc::new(create_esde_media_source(Some(EsdeMediaOptions {
            esde_home: None,
            log: Some(log.clone()),
        }))),
        Arc::new(create_playnite_files_source(Some(PlayniteFilesOptions {
            playnite_dir: None,
            log: Some(log),
        }))),
    ]
}

pub fn create_local_art_registry(deps: LocalArtRegistryDeps) -> LocalArtRegistry {
    let LocalArtRegistryDeps {
        settings,
        log,
        sources,
    } = deps;
    let sources = sources.unwrap_or_else(|| default_local_art_sources(log.clone()));
    LocalArtRegistry {
        sources,
        settings,
        log,
        available: Memo::new(),
    }
}

async fn resolve_available(
    sources: Vec<Arc<dyn LocalArtSource>>,
    settings: Settings,
    log: Logger,
) -> SourceList {
    let mut available: Vec<Arc<dyn LocalArtSource>> = Vec::new();
    for source in sources {
        let outcome: anyhow::Result<bool> = async {
            if source.is_available(&settings).await? {
                source.index(&settings).await?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        .await;
        match outcome {
            Ok(true) => available.push(source),
            Ok(false) => log.debug(format!(
                "local-art: {} not on this PC, skipped",
                source.id().as_str()
            )),
            Err(err) => log.warn(format!(
                "local-art: {} unavailable: {err}",
                source.id().as_str()
            )),
        }
    }
    let names = available
        .iter()
        .map(|s| s.id().as_str())
        .collect::<Vec<_>>()
        .join(", ");
    log.info(format!(
        "local-art: {} available",
        if names.is_empty() {
            "no sources"
        } else {
            names.as_str()
        }
    ));
    Arc::new(available)
}

impl LocalArtRegistry {
    fn available(&self, settings: &Settings) -> Shared<BoxFuture<'static, SourceList>> {
        self.available.get_or_init(|| {
            resolve_available(self.sources.clone(), settings.clone(), self.log.clone()).boxed()
        })
    }

    /// Candidates per kind from every available source, in registry order (so `steam-cache` answers before
    /// `galaxy-cache` for the same Steam appid). Empty when `settings.scrapers.localArt` is off.
    /// A source that fails is logged and passed over, so this answers `Ok` always (the lane's seam takes a result).
    pub async fn lookup(
        &self,
        game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        let settings = self.settings.get();
        let mut out = ArtCandidates::default();
        if !settings.scrapers.local_art || kinds.is_empty() {
            return Ok(out);
        }
        // Each source is asked only for the kinds nobody before it answered: the lane copies the first accepted
        // candidate, so a Galaxy readdir + sniff for a cover the Steam cache already found would be wasted work.
        let mut missing: Vec<ArtKind> = kinds.to_vec();
        let available = self.available(&settings).await;
        for source in available.iter() {
            if missing.is_empty() {
                break;
            }
            let mut found = match source.lookup(game, ids, &missing).await {
                Ok(found) => found,
                Err(err) => {
                    self.log.warn(format!(
                        "local-art: {} lookup failed for {}: {err}",
                        source.id().as_str(),
                        game.id
                    ));
                    continue;
                }
            };
            for kind in &missing {
                let Some(list) = found.get_mut(kind) else {
                    continue;
                };
                if !list.is_empty() {
                    out.insert(*kind, std::mem::take(list));
                }
            }
            missing.retain(|kind| !out.contains_key(kind));
        }
        Ok(out)
    }

    /// Drop the availability memo and every source's index.
    pub fn reset(&self) {
        self.available.clear();
        for source in &self.sources {
            source.reset();
        }
    }
}
