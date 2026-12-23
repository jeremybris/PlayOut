// Steam `appcache\librarycache` as a local art source (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §13.2):
// Steam caches library art for every game the user owns or has looked at, not only installed ones, so for an owned
// import this folder answers roughly half of the covers with zero network. `assetcache.vdf` (binary KeyValues) maps
// each appid to its current files; the folder walk is the fallback for apps the index does not list.
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use futures::future::{join_all, BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use playout_shared::types::{ArtKind, Game, Settings};

use super::{is_digits, local_candidate, sniff_local, KeyedMemo, Memo};
use crate::logger::Logger;
use crate::providers::steam::detect_steam;
use crate::scrapers::image_sniff::{ImageFormat, ImageInfo};
use crate::scrapers::types::{ArtCandidate, ArtCandidates, ArtIds, ArtSourceId, LocalArtSource};
use crate::util::fs::{list_dir, stat_safe, Dirent, StatsExt};

const SOURCE_ID: ArtSourceId = ArtSourceId::SteamCache;

/// `/^[0-9a-f]{40}$/i`
fn is_sha1_name(name: &str) -> bool {
    name.len() == 40 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `/^[0-9a-f]{40}\.(jpg|jpeg|png|ico)$/i`
fn is_icon_file(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    is_sha1_name(stem)
        && ["jpg", "jpeg", "png", "ico"]
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
}

/// `assetcache.vdf` indices per kind (research §13.2): `3f` headers, `5f` blur, `6f` markers and `7f` squares are never art.
fn vdf_index(kind: ArtKind) -> Option<&'static str> {
    match kind {
        ArtKind::Cover => Some("0f"),
        ArtKind::Hero => Some("1f"),
        ArtKind::Logo => Some("2f"),
        ArtKind::Icon => Some("4f"),
        _ => None,
    }
}

/// File names per kind inside `<appid>\` and `<appid>\<40hex>\`, best first.
fn walk_files(kind: ArtKind) -> &'static [&'static str] {
    match kind {
        ArtKind::Cover => &[
            "library_600x900_2x.jpg",
            "library_600x900.jpg",
            "library_capsule.jpg",
        ],
        ArtKind::Hero => &["library_hero.jpg"],
        ArtKind::Logo => &["logo.png"],
        _ => &[],
    }
}

/// A Steam library-cache cover the Steam client drew itself: a game without portrait art on Steam's servers (F.E.A.R.,
/// most older games) gets the store banner over a blurred copy of it, saved as PNG data under the JPEG name. Steam's
/// own covers are always JPEG, so a PNG cover from the cache is that stand-in, never real art.
pub fn is_steam_drawn_cover(kind: ArtKind, info: &ImageInfo) -> bool {
    kind == ArtKind::Cover && info.format == ImageFormat::Png
}

/// The kinds the Steam cache holds (`SteamArtKind`).
const STEAM_KINDS: [ArtKind; 4] = [ArtKind::Cover, ArtKind::Hero, ArtKind::Logo, ArtKind::Icon];

/// Answers the Steam root, `None` when Steam is not installed.
///
/// PORT-NOTE: the TS also caught a rejected detection and logged it; `detect_steam` cannot fail here (it logs its own
/// trouble and answers no root), so there is no error to carry.
pub type SteamRootFn = Arc<dyn Fn() -> BoxFuture<'static, Option<String>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct SteamCacheOptions {
    /// Override the Steam root (tests, the probe); default = the registry detection of `providers/steam.ts`.
    pub steam_root: Option<SteamRootFn>,
    pub log: Option<Logger>,
}

// ---------------------------------------------------------------------------
// Binary KeyValues
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum BinaryVdfValue {
    String(String),
    Number(f64),
    Object(BinaryVdfObject),
}

pub type BinaryVdfObject = IndexMap<String, BinaryVdfValue>;

impl BinaryVdfValue {
    pub fn as_object(&self) -> Option<&BinaryVdfObject> {
        match self {
            BinaryVdfValue::Object(object) => Some(object),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            BinaryVdfValue::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            BinaryVdfValue::Number(n) => Some(*n),
            _ => None,
        }
    }
}

impl From<&str> for BinaryVdfValue {
    fn from(value: &str) -> Self {
        BinaryVdfValue::String(value.to_string())
    }
}

impl From<String> for BinaryVdfValue {
    fn from(value: String) -> Self {
        BinaryVdfValue::String(value)
    }
}

impl From<i32> for BinaryVdfValue {
    fn from(value: i32) -> Self {
        BinaryVdfValue::Number(f64::from(value))
    }
}

impl From<f64> for BinaryVdfValue {
    fn from(value: f64) -> Self {
        BinaryVdfValue::Number(value)
    }
}

impl From<BinaryVdfObject> for BinaryVdfValue {
    fn from(value: BinaryVdfObject) -> Self {
        BinaryVdfValue::Object(value)
    }
}

/// Objects inside objects `parse_binary_vdf` follows; `assetcache.vdf` has four levels.
///
/// PORT-NOTE: the TS had no limit of its own: a damaged file (one full of zeros reads as an object in an object, byte
/// after byte) ended in a `RangeError` the source caught. A Rust stack overflow cannot be caught, so it is an error
/// before that.
const MAX_VDF_DEPTH: usize = 128;

struct BinaryVdfReader<'a> {
    buf: &'a [u8],
    pos: usize,
    depth: usize,
}

impl BinaryVdfReader<'_> {
    fn cstring(&mut self) -> String {
        let start = self.pos.min(self.buf.len());
        let end = self.buf[start..]
            .iter()
            .position(|b| *b == 0)
            .map_or(self.buf.len(), |i| start + i);
        let text = String::from_utf8_lossy(&self.buf[start..end]).into_owned();
        self.pos = end + 1;
        text
    }

    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let bytes: [u8; N] = self.buf.get(self.pos..self.pos + N)?.try_into().ok()?;
        self.pos += N;
        Some(bytes)
    }

    fn object(&mut self) -> anyhow::Result<BinaryVdfObject> {
        let mut out = BinaryVdfObject::new();
        while self.pos < self.buf.len() {
            let kind = self.buf[self.pos];
            self.pos += 1;
            if kind == 0x08 || kind == 0x0b {
                return Ok(out);
            }
            let key = self.cstring();
            let value = match kind {
                0x00 => {
                    if self.depth >= MAX_VDF_DEPTH {
                        anyhow::bail!("binary VDF: nested too deeply at {}", self.pos - 1);
                    }
                    self.depth += 1;
                    let nested = self.object()?;
                    self.depth -= 1;
                    BinaryVdfValue::Object(nested)
                }
                0x01 => BinaryVdfValue::String(self.cstring()),
                0x02 => match self.take::<4>() {
                    Some(bytes) => BinaryVdfValue::Number(f64::from(i32::from_le_bytes(bytes))),
                    None => return Ok(out),
                },
                0x04 => match self.take::<4>() {
                    Some(bytes) => BinaryVdfValue::Number(f64::from(u32::from_le_bytes(bytes))),
                    None => return Ok(out),
                },
                0x03 => match self.take::<4>() {
                    Some(bytes) => BinaryVdfValue::Number(f64::from(f32::from_le_bytes(bytes))),
                    None => return Ok(out),
                },
                0x07 => match self.take::<8>() {
                    Some(bytes) => BinaryVdfValue::String(u64::from_le_bytes(bytes).to_string()),
                    None => return Ok(out),
                },
                0x0a => match self.take::<8>() {
                    Some(bytes) => BinaryVdfValue::String(i64::from_le_bytes(bytes).to_string()),
                    None => return Ok(out),
                },
                other => anyhow::bail!("binary VDF: unknown type 0x{other:x} at {}", self.pos - 1),
            };
            out.insert(key, value);
        }
        Ok(out)
    }
}

/// Parse Valve's binary KeyValues (type byte, NUL-terminated key, value; `0x08` / `0x0b` end an object). Types:
/// `0x00` object, `0x01` string, `0x02` int32, `0x03` float, `0x04` pointer, `0x07` uint64, `0x0a` int64. 64-bit
/// values are returned as decimal strings. A truncated file ends the current object instead of throwing.
pub fn parse_binary_vdf(buf: &[u8]) -> anyhow::Result<BinaryVdfObject> {
    BinaryVdfReader {
        buf,
        pos: 0,
        depth: 0,
    }
    .object()
}

/// A key JavaScript treats as an array index (canonical decimal below 2^32 - 1): `Object.entries` lists those first,
/// in ascending order, whatever order they were written in.
fn array_index(key: &str) -> Option<u32> {
    if !is_digits(key) || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    key.parse::<u32>().ok().filter(|n| *n != u32::MAX)
}

/// `Object.entries(object)` in JavaScript's order: the array-index keys ascending, then the rest as written.
fn js_entries(object: &BinaryVdfObject) -> Vec<(&String, &BinaryVdfValue)> {
    let mut indexed: Vec<(u32, (&String, &BinaryVdfValue))> = Vec::new();
    let mut named: Vec<(&String, &BinaryVdfValue)> = Vec::new();
    for entry in object {
        match array_index(entry.0) {
            Some(n) => indexed.push((n, entry)),
            None => named.push(entry),
        }
    }
    indexed.sort_by_key(|(n, _)| *n);
    indexed
        .into_iter()
        .map(|(_, entry)| entry)
        .chain(named)
        .collect()
}

/// `assetcache.vdf` -> appid -> kind -> file path relative to `librarycache\<appid>\`.
pub fn parse_asset_cache(buf: &[u8]) -> anyhow::Result<HashMap<i64, HashMap<ArtKind, String>>> {
    let mut index: HashMap<i64, HashMap<ArtKind, String>> = HashMap::new();
    let parsed = parse_binary_vdf(buf)?;
    let root = match parsed.get("") {
        Some(BinaryVdfValue::Object(unnamed)) => unnamed,
        _ => &parsed,
    };
    for (section_key, section) in js_entries(root) {
        let Some(section) = section.as_object().filter(|_| is_digits(section_key)) else {
            continue;
        };
        for (app_key, entry) in js_entries(section) {
            let Some(entry) = entry.as_object().filter(|_| is_digits(app_key)) else {
                continue;
            };
            let mut files: HashMap<ArtKind, String> = HashMap::new();
            for kind in STEAM_KINDS {
                let value = vdf_index(kind)
                    .and_then(|key| entry.get(key))
                    .and_then(BinaryVdfValue::as_str);
                if let Some(value) = value {
                    if !value.is_empty() && !value.to_lowercase().ends_with(".svg") {
                        files.insert(kind, value.replace('/', "\\"));
                    }
                }
            }
            if files.is_empty() {
                continue;
            }
            // PORT-NOTE: a run of digits too long for an i64 is no app id (JS read it as a float and kept it).
            if let Ok(app_id) = app_key.parse::<i64>() {
                index.insert(app_id, files);
            }
        }
    }
    Ok(index)
}

// ---------------------------------------------------------------------------
// Source
// ---------------------------------------------------------------------------

struct SteamCacheIndex {
    cache_dir: PathBuf,
    /// From `assetcache.vdf`; empty when the file is absent or unreadable.
    files: HashMap<i64, HashMap<ArtKind, String>>,
    /// Appids with a folder under `librarycache` (one readdir).
    folders: HashSet<i64>,
}

/// Lower-cased file name -> absolute path, in the folder's own order.
type Listing = IndexMap<String, PathBuf>;

/// What finding the Steam root needs; shared with the index run in flight.
struct RootState {
    steam_root: SteamRootFn,
    log: Option<Logger>,
    memo: Memo<Option<String>>,
}

pub struct SteamCacheSource {
    log: Option<Logger>,
    root: Arc<RootState>,
    index: Memo<Option<Arc<SteamCacheIndex>>>,
    /// Folder walks already done this run (fallback path only), keyed by appid.
    walks: KeyedMemo<i64, Arc<Vec<Listing>>>,
}

pub fn create_steam_cache_source(options: Option<SteamCacheOptions>) -> SteamCacheSource {
    let options = options.unwrap_or_default();
    let log = options.log;
    let steam_root: SteamRootFn = options.steam_root.unwrap_or_else(|| {
        let log = log.clone();
        Arc::new(move || {
            let log = log.clone();
            async move { detect_steam(log).await.root }.boxed()
        })
    });
    SteamCacheSource {
        log: log.clone(),
        root: Arc::new(RootState {
            steam_root,
            log,
            memo: Memo::new(),
        }),
        index: Memo::new(),
        walks: KeyedMemo::new(),
    }
}

fn root(state: &Arc<RootState>) -> Shared<BoxFuture<'static, Option<String>>> {
    // The install path does not move during a run, so a found root outlives `reset()` (the registry detection is
    // the slow part of the first lookup: ~1 s of reg.exe queries); a miss is asked again next time.
    state.memo.get_or_init(|| {
        let state = Arc::clone(state);
        async move {
            let found = (state.steam_root)().await;
            if found.is_none() {
                state.memo.clear();
            }
            found
        }
        .boxed()
    })
}

async fn build_index(state: Arc<RootState>) -> Option<Arc<SteamCacheIndex>> {
    // An empty root is no root (`if (!steam)`).
    let steam = root(&state).await.filter(|steam| !steam.is_empty())?;
    let log = &state.log;
    let cache_dir = Path::new(&steam).join("appcache").join("librarycache");
    let started = Instant::now();
    let read: anyhow::Result<HashMap<i64, HashMap<ArtKind, String>>> = async {
        let bytes = tokio::fs::read(cache_dir.join("assetcache.vdf")).await?;
        parse_asset_cache(&bytes)
    }
    .await;
    let files = match read {
        Ok(files) => files,
        Err(err) => {
            if let Some(log) = log {
                log.info(format!(
                    "steam-cache: no usable assetcache.vdf ({err}); walking folders instead"
                ));
            }
            HashMap::new()
        }
    };
    let mut folders: HashSet<i64> = HashSet::new();
    for entry in list_dir(&cache_dir).await {
        if entry.is_directory() && is_digits(&entry.name) {
            if let Ok(app_id) = entry.name.parse::<i64>() {
                folders.insert(app_id);
            }
        }
    }
    if let Some(log) = log {
        log.info(format!(
            "steam-cache: indexed {} apps from assetcache.vdf and {} folders in {} ms",
            files.len(),
            folders.len(),
            (started.elapsed().as_secs_f64() * 1000.0).round()
        ));
    }
    Some(Arc::new(SteamCacheIndex {
        cache_dir,
        files,
        folders,
    }))
}

fn to_listing(dir: &Path, files: &[Dirent]) -> Listing {
    let mut names = Listing::new();
    for f in files {
        if f.is_file() {
            names.insert(f.name.to_lowercase(), dir.join(&f.name));
        }
    }
    names
}

/// Fallback listing of `<appid>\` and its hash sub-folders, newest first: one map of lower-cased file name ->
/// absolute path per directory.
async fn walk_app(cache_dir: PathBuf, app_id: i64) -> Arc<Vec<Listing>> {
    let app_dir = cache_dir.join(app_id.to_string());
    let entries = list_dir(&app_dir).await;
    let mut dated: Vec<(PathBuf, f64)> = join_all(
        entries
            .iter()
            .filter(|e| e.is_directory() && is_sha1_name(&e.name))
            .map(|e| {
                let path = app_dir.join(&e.name);
                async move {
                    let mtime = stat_safe(&path).await.map_or(0.0, |stats| stats.mtime_ms());
                    (path, mtime)
                }
            }),
    )
    .await;
    // Stable, as `Array.prototype.sort` is: folders of the same date keep the listing's order.
    dated.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let mut listings: Vec<Listing> = Vec::new();
    listings.push(to_listing(&app_dir, &entries));
    for (path, _) in &dated {
        listings.push(to_listing(path, &list_dir(path).await));
    }
    // Pre-2024 flat naming next to the folders (research §5.4), last resort.
    let mut flat = Listing::new();
    for (kind, name) in [
        (
            "library_600x900.jpg",
            format!("{app_id}_library_600x900.jpg"),
        ),
        ("library_hero.jpg", format!("{app_id}_library_hero.jpg")),
        ("logo.png", format!("{app_id}_logo.png")),
    ] {
        flat.insert(kind.to_string(), cache_dir.join(name));
    }
    listings.push(flat);
    Arc::new(listings)
}

impl SteamCacheSource {
    fn index_memo(&self) -> Shared<BoxFuture<'static, Option<Arc<SteamCacheIndex>>>> {
        self.index
            .get_or_init(|| build_index(Arc::clone(&self.root)).boxed())
    }

    /// [`walk_app`], memoised per appid for the run.
    fn walk_app(
        &self,
        cache_dir: &Path,
        app_id: i64,
    ) -> Shared<BoxFuture<'static, Arc<Vec<Listing>>>> {
        self.walks
            .get_or_init(app_id, || walk_app(cache_dir.to_path_buf(), app_id).boxed())
    }

    async fn candidate(&self, path: &Path, kind: ArtKind) -> Option<ArtCandidate> {
        let info = sniff_local(path, kind).await?;
        // Steam's own stand-in for a game with no portrait art: not a cover (the lane goes on to the real sources).
        if is_steam_drawn_cover(kind, &info) {
            if let Some(log) = &self.log {
                log.debug(format!(
                    "steam-cache: {} is Steam's drawn stand-in, not a cover",
                    path.display()
                ));
            }
            return None;
        }
        Some(local_candidate(kind, SOURCE_ID, path, &info))
    }

    async fn from_walk(
        &self,
        cache_dir: &Path,
        app_id: i64,
        kind: ArtKind,
    ) -> Option<ArtCandidate> {
        let listings = self.walk_app(cache_dir, app_id).await;
        if kind == ArtKind::Icon {
            // Only the top-level hash-named file is the 32x32 icon; the same pattern in a sub-folder is the `7f` square.
            for (name, path) in listings.first()? {
                if !is_icon_file(name) {
                    continue;
                }
                if let Some(found) = self.candidate(path, kind).await {
                    return Some(found);
                }
            }
            return None;
        }
        for name in walk_files(kind) {
            for listing in listings.iter() {
                let Some(path) = listing.get(*name) else {
                    continue;
                };
                if let Some(found) = self.candidate(path, kind).await {
                    return Some(found);
                }
            }
        }
        None
    }

    /// Appids that have an index entry or a folder, for the `--art-bench` probe.
    pub async fn cached_app_ids(&self, _settings: &Settings) -> Vec<i64> {
        let Some(idx) = self.index_memo().await else {
            return Vec::new();
        };
        let ids: BTreeSet<i64> = idx
            .files
            .keys()
            .chain(idx.folders.iter())
            .copied()
            .collect();
        ids.into_iter().collect()
    }
}

/// `join(cacheDir, String(appId), rel)` for a file the index names.
///
/// PORT-NOTE: `rel` is split at either separator, so the index's sub-folder paths also work where the platform's
/// separator is '/' (the TS joined the backslash form as one file name there and fell back to the walk).
fn indexed_file(cache_dir: &Path, app_id: i64, rel: &str) -> PathBuf {
    let mut path = cache_dir.join(app_id.to_string());
    for part in rel.split(['\\', '/']).filter(|part| !part.is_empty()) {
        path.push(part);
    }
    path
}

#[async_trait]
impl LocalArtSource for SteamCacheSource {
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
        self.walks.clear();
    }

    async fn lookup(
        &self,
        _game: &Game,
        ids: &ArtIds,
        kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        let mut out = ArtCandidates::default();
        let Some(app_id) = ids.steam_app_id.filter(|id| *id != 0) else {
            return Ok(out);
        };
        let Some(idx) = self.index_memo().await else {
            return Ok(out);
        };
        let listed = idx.files.get(&app_id);
        if listed.is_none() && !idx.folders.contains(&app_id) {
            return Ok(out);
        }
        for &kind in kinds {
            if kind == ArtKind::Screenshot {
                continue;
            }
            let mut found: Option<ArtCandidate> = None;
            let rel = listed
                .and_then(|files| files.get(&kind))
                .filter(|rel| !rel.is_empty());
            if let Some(rel) = rel {
                found = self
                    .candidate(&indexed_file(&idx.cache_dir, app_id, rel), kind)
                    .await;
            }
            // Walk the folder when the index does not know the app or names a file that is gone / fails the kind's
            // rules. An indexed app without an entry for the kind has no such file (the index is Steam's own view).
            if found.is_none() && (listed.is_none() || rel.is_some()) {
                found = self.from_walk(&idx.cache_dir, app_id, kind).await;
            }
            if let Some(found) = found {
                out.insert(kind, vec![found]);
            }
        }
        Ok(out)
    }
}
