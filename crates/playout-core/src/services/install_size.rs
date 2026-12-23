// Install sizes (ARCHITECTURE.md §4.11). An installed game's size comes from its client's own record when there is
// one (Steam's SizeOnDisk, Epic's InstallSize), from the file for a ROM (with the discs a playlist or cue sheet names),
// or from adding up its install folder; a game that is not installed shows the store's disk space requirement
// (Steam's "Storage: 8 GB") as an estimate.
//
// PORT-NOTE: the TypeScript relied on running on one thread: every check-then-set below sits under one lock (`State`),
// which is never held while the library, the event bus, a log or an injected function is called. A JS promise runs
// whether or not anybody awaits it; `measure`, `refresh`, `fill_store_sizes` and `scan_all` therefore start a task and
// return a shared handle on it (`Run`), and a lookup that is given up on is handed to a task of its own, so its
// answer still lands (in the size cache, in the library).

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{join, join_all, BoxFuture, FutureExt, Shared};
use indexmap::{IndexMap, IndexSet};
use parking_lot::{Mutex, ReentrantMutex};
use playout_shared::js_date::date_parse_ms;
use playout_shared::recomp_play::recomp_in_place_of;
use playout_shared::types::{
    Game, GameInstallSize, GameInstallSizeHow, GameMetadata, GameMetadataStorage,
    GameMetadataStorageHow, InstallSizeProgressPayload, PlayOutEvent, SourceId,
};
use serde_json::Value;
use tokio::task::AbortHandle;

use super::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};
use super::size_cache::{create_size_cache, SizeCache};
use crate::diag_log::{DiagLog, NO_DIAG};
use crate::emulation::rom_scanner::{parse_cue_files, parse_m3u, rom_game_folder};
use crate::events::EventBus;
use crate::logger::Logger;
use crate::main_process::{catch_panic_async, spawn_awaited};
use crate::scrapers::epic_sizes::{epic_install_size, EpicBuildSize, EpicGameRef};
use crate::scrapers::http::{HttpError, RateLimiter};
use crate::scrapers::steam_store::{
    describe_error, load_steam_app_details, parse_steam_release_date, steam_app_id_of,
    steam_storage_requirement, SteamAppDetails,
};
use crate::scrapers::store_sizes::{
    gog_install_size, same_game_key, steam_app_id_by_title, steamcmd_install_size,
};
use crate::util::paths::resolve;
use crate::util::text::js_trim;

/// A folder measurement is redone after this long (a patch, a mod, a DLC); so is a failed one.
const FOLDER_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// The version of the rules that turn Steam's depots into a size (store_sizes.rs steam_install_bytes). 2: Steam Deck
/// builds and other copies of the game (Black Desert's regional clients) are left out. A Steam size found under older
/// rules is looked up once more, past the size cache (its key carries the version).
pub const STEAM_SIZE_RULES: i64 = 2;

/// A Steam size worked out under older depot rules: looked up again.
fn steam_size_stale(storage: &GameMetadataStorage) -> bool {
    matches!(
        storage.how,
        Some(GameMetadataStorageHow::Steam | GameMetadataStorageHow::SteamMatch)
    ) && storage.steam_rules.unwrap_or(1) < STEAM_SIZE_RULES
}

/// The store requirement is checked again after this long.
const STORAGE_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// The background pass stops after this many games in a row that no store could answer (offline, rate limited).
const FILL_GIVE_UP: u32 = 5;
/// ... and tries again after this long.
const FILL_RETRY_MS: i64 = 15 * 60_000;
/// A game whose Epic lookup failed is not asked again before this long (its Steam match stands meanwhile).
const EPIC_RETRY_MS: i64 = 60 * 60_000;
/// After this many Epic lookups in a row fail (Epic down, the token refused), Epic is left alone for FILL_RETRY_MS.
const EPIC_GIVE_UP: u32 = 5;
/// Epic's part of a game's lookup gives up after this long (the lane's GAME_TIMEOUT_MS leaves room for Steam's).
const EPIC_STEP_MS: u64 = 30_000;
/// One ask for the Epic token stands this long (well inside the token's own expiry margin of a minute).
const EPIC_TOKEN_MEMO_MS: i64 = 30_000;

/// A game the background pass has waited on this long is left behind (logged), so one lookup cannot stall the scan.
const GAME_TIMEOUT_MS: u64 = 60_000;
/// A step running longer than this is named in the status line.
const SLOW_STEP_MS: i64 = 20_000;
/// The status line's interval while a pass runs.
const HEARTBEAT_MS: u64 = 10_000;

/// Store lookups of the background pass in flight.
const FILL_CONCURRENCY: usize = 4;
/// 'install-size:progress' at most this often.
const PROGRESS_INTERVAL_MS: i64 = 500;

/// A store size found while another source failed is asked again after this long.
const PARTIAL_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// A folder with more entries than this is not a game install (a drive root, a whole Program Files): no size.
const MAX_ENTRIES: usize = 400_000;
/// A walk that takes longer than this (a sleeping network drive) gives up, so the games behind it are not stuck.
const WALK_DEADLINE_MS: i64 = 3 * 60_000;
/// Stats in flight per folder walk, so other file work in the app keeps moving.
const STAT_BATCH: usize = 8;
/// Sizes are written to the library this many games at a time, so the panel fills while a big library is measured.
const WRITE_BATCH: usize = 25;

type Size = GameInstallSize;

/// A started piece of work, shared by everyone who asked for it while it ran. It goes on when nobody awaits it.
pub type Run<T> = Shared<BoxFuture<'static, T>>;

/// Epic's figure for a build: bytes None = no Windows build; approximate = optional content counted in.
#[derive(Debug, Clone, Copy)]
struct EpicAnswer {
    bytes: Option<i64>,
    approximate: bool,
}

/// How asking Epic about a game went.
enum EpicAsk {
    Answer(EpicAnswer),
    /// Epic could not answer in time.
    Failed,
    /// Signed out of Epic: not an Epic failure.
    SignedOut,
}

/// A lookup that needs Steam's store, handed from the fast lane to the store lane.
#[derive(Debug, Clone, Copy)]
struct Deferred;

/// What the service uses of the library (TS: `Pick<LibraryService, 'games' | 'getGame' | 'setInstallSizes' |
/// 'applyMetadata' | 'clearInstallSize'>`); LibraryService is one.
pub trait InstallSizeLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    fn set_install_sizes(&self, items: Vec<(String, GameInstallSize)>);
    /// The one way the service uses applyMetadata:
    /// `applyMetadata(id, { metadata: { storage } }, { overwrite: true, quiet })`, answering the game afterwards.
    fn apply_storage(&self, id: &str, storage: GameMetadataStorage, quiet: bool) -> Option<Game>;
    fn clear_install_size(&self, id: &str);
}

impl InstallSizeLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn set_install_sizes(&self, items: Vec<(String, GameInstallSize)>) {
        let _ = LibraryService::set_install_sizes(self, &items);
    }

    fn apply_storage(&self, id: &str, storage: GameMetadataStorage, quiet: bool) -> Option<Game> {
        let _ = LibraryService::apply_metadata(
            self,
            id,
            ApplyMetadataUpdate {
                metadata: Some(GameMetadata {
                    storage: Some(storage),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ApplyMetadataOptions {
                overwrite: Some(true),
                quiet: Some(quiet),
                ..Default::default()
            },
        );
        LibraryService::get_game(self, id)
    }

    fn clear_install_size(&self, id: &str) {
        let _ = LibraryService::clear_install_size(self, id);
    }
}

/// The install folder of a recompilation, by its id (see [`InstallSizeDeps::recomp_dir`]).
pub type RecompDirFn =
    Arc<dyn Fn(&str) -> BoxFuture<'static, Option<Option<PathBuf>>> + Send + Sync>;

/// The signed-in Epic account's access token (`refresh`: refreshed now); None when signed out.
pub type EpicTokenFn =
    Arc<dyn Fn(Option<bool>) -> BoxFuture<'static, Option<String>> + Send + Sync>;

pub struct InstallSizeDeps {
    pub library: Arc<dyn InstallSizeLibrary>,
    pub log: Logger,
    /// The local cache of store sizes (size_cache.rs); absent = no cache (and no Steam store pacing: tests).
    pub cache_file: Option<PathBuf>,
    /// For 'install-size:progress' (the Library header's "sizes N left").
    pub events: Option<Arc<EventBus>>,
    /// The diagnostic log (logs/install-size.log): every game, every slow step, a status line every 10 s.
    pub trace: Option<Arc<DiagLog>>,
    /// The install folder of a recompilation (recomp/), by its id: a game whose recompilation stands in for its
    /// deleted or moved disc image (shared recomp_in_place_of) is sized by that folder. No function, or `Some(None)`
    /// (it is not installed): such a game keeps no size of its own. `None`: not known yet (the recompilations are
    /// still loading, or could not be read), so its size is left as it is.
    pub recomp_dir: Option<RecompDirFn>,
}

/// What a ROM path takes on disk ([`InstallSizeOptions::path_size`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathSize {
    pub bytes: i64,
    pub folder: bool,
}

pub type FolderSizeFn =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<Option<i64>>> + Send + Sync>;
pub type PathSizeFn =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<Option<PathSize>>> + Send + Sync>;
pub type SteamDetailsFn =
    Arc<dyn Fn(i64) -> BoxFuture<'static, anyhow::Result<Option<SteamAppDetails>>> + Send + Sync>;
pub type SteamInstallSizeFn =
    Arc<dyn Fn(i64) -> BoxFuture<'static, anyhow::Result<Option<i64>>> + Send + Sync>;
pub type GogInstallSizeFn =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<Option<i64>>> + Send + Sync>;
pub type SteamAppIdByTitleFn =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<Option<i64>>> + Send + Sync>;
pub type EpicInstallSizeFn = Arc<
    dyn Fn(String, EpicGameRef) -> BoxFuture<'static, anyhow::Result<Option<EpicBuildSize>>>
        + Send
        + Sync,
>;
/// Reads an environment variable.
pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Disk and network access, injectable for tests.
#[derive(Clone, Default)]
pub struct InstallSizeOptions {
    pub folder_size: Option<FolderSizeFn>,
    /// Size of a ROM path: a file's length (with what a playlist or cue sheet names), a folder's total; None when
    /// gone.
    pub path_size: Option<PathSizeFn>,
    pub steam_details: Option<SteamDetailsFn>,
    /// What Steam would install (api.steamcmd.net).
    pub steam_install_size: Option<SteamInstallSizeFn>,
    /// A GOG product's installer size.
    pub gog_install_size: Option<GogInstallSizeFn>,
    /// The Steam app with exactly this title (Steam's store search).
    pub steam_app_id_by_title: Option<SteamAppIdByTitleFn>,
    /// What the Epic Games Launcher installs (the build manifest), with the signed-in account's access token.
    pub epic_install_size: Option<EpicInstallSizeFn>,
    /// How long Epic's part of a lookup may take (EPIC_STEP_MS; shorter in tests).
    pub epic_timeout_ms: Option<u64>,
    /// PORT-NOTE: added. The clock, in epoch milliseconds (the TS tests mocked `Date.now`).
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// PORT-NOTE: added. The environment the shared folders are read from (the TS tests stubbed `process.env`; a
    /// Rust test changing the process's own would change it for every test running beside it).
    pub env: Option<EnvFn>,
}

/// The ids Epic's assets API needs for a game (an Epic game imported from the account or found installed).
pub fn epic_ref_of(game: &Game) -> Option<EpicGameRef> {
    if game.source != SourceId::Epic {
        return None;
    }
    let extra = game.extra.as_ref()?;
    let text = |key: &str| {
        extra
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    Some(EpicGameRef {
        app_name: text("epicAppName")?,
        namespace: text("epicNamespace")?,
        catalog_item_id: text("epicCatalogItemId")?,
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderSizeOptions {
    pub deadline_ms: Option<i64>,
}

fn epoch_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Blocking file work off the async threads; None when it could not run.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    crate::main_process::spawn_blocking(work).await.ok()
}

/// One folder's listing: how many entries, its subfolders and its files (links and junctions left out).
struct Listing {
    entries: usize,
    folders: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

fn list_folder(dir: &Path) -> std::io::Result<Listing> {
    let mut out = Listing {
        entries: 0,
        folders: Vec::new(),
        files: Vec::new(),
    };
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        out.entries += 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            out.folders.push(entry.path());
        } else if kind.is_file() {
            out.files.push(entry.path());
        }
    }
    Ok(out)
}

/// Total bytes of the files under `dir`, links and junctions not followed; None when the folder is unreadable, holds
/// more than MAX_ENTRIES entries, or takes longer than the deadline to walk.
pub async fn folder_size(dir: impl AsRef<Path>, options: FolderSizeOptions) -> Option<i64> {
    let deadline = epoch_ms() + options.deadline_ms.unwrap_or(WALK_DEADLINE_MS);
    let mut total: i64 = 0;
    let mut entries = 0;
    let mut root = true;
    let mut pending = vec![dir.as_ref().to_path_buf()];
    while let Some(current) = pending.pop() {
        if epoch_ms() > deadline {
            return None;
        }
        let is_root = std::mem::take(&mut root);
        let list = match blocking(move || list_folder(&current)).await {
            Some(Ok(list)) => list,
            _ if is_root => return None,
            _ => continue,
        };
        entries += list.entries;
        if entries > MAX_ENTRIES {
            return None;
        }
        pending.extend(list.folders);
        // PORT-NOTE: the same number of stats in flight as the TS, but as one job per slice of the folder's files
        // instead of one per file.
        let mut files = list.files;
        let slice = files.len().div_ceil(STAT_BATCH).max(1);
        let mut jobs = Vec::new();
        while !files.is_empty() {
            let rest = files.split_off(slice.min(files.len()));
            let batch = std::mem::replace(&mut files, rest);
            jobs.push(blocking(move || {
                batch
                    .iter()
                    .map(|p| std::fs::symlink_metadata(p).map_or(0, |m| m.len() as i64))
                    .sum::<i64>()
            }));
        }
        total += join_all(jobs).await.into_iter().flatten().sum::<i64>();
    }
    Some(total)
}

async fn file_bytes(path: &str) -> i64 {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_file() => meta.len() as i64,
        _ => 0,
    }
}

/// The file's extension in lower case, without the dot ('' when it has none).
fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn is_sheet(path: &str) -> bool {
    matches!(extension(path).as_str(), "m3u" | "cue")
}

/// A disc game's playlist or cue sheet is a few bytes; the game is the files it names. An .m3u's .cue entries name
/// their own data tracks in turn.
fn sheet_bytes(path: String, depth: u32) -> BoxFuture<'static, i64> {
    async move {
        let text = match tokio::fs::read(&path).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => return 0,
        };
        let own = file_bytes(&path).await;
        let base = Path::new(&path)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let named = if extension(&path) == "m3u" {
            parse_m3u(&text, &base)
        } else {
            parse_cue_files(&text, &base)
        };
        let mut total = own;
        for file in named.into_iter().collect::<IndexSet<String>>() {
            total += if depth == 0 && is_sheet(&file) {
                sheet_bytes(file, 1).await
            } else {
                file_bytes(&file).await
            };
        }
        total
    }
    .boxed()
}

async fn default_path_size(path: String) -> Option<PathSize> {
    let info = tokio::fs::metadata(&path).await.ok()?;
    if info.is_file() {
        let bytes = if is_sheet(&path) {
            sheet_bytes(path, 0).await
        } else {
            info.len() as i64
        };
        return Some(PathSize {
            bytes,
            folder: false,
        });
    }
    if !info.is_dir() {
        return None;
    }
    let bytes = folder_size(&path, FolderSizeOptions::default()).await?;
    Some(PathSize {
        bytes,
        folder: true,
    })
}

fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Folders that hold far more than one game: a drive root, the user's own folders, Program Files, Windows and the
/// app-data folders. A manual game whose exe sits in one of them (a game on the Desktop, a tool in System32) has no
/// install folder of its own to add up.
pub fn is_shared_folder(dir: impl AsRef<Path>) -> bool {
    is_shared_folder_in(dir.as_ref(), &process_env)
}

/// [`is_shared_folder`] with the environment given.
pub(crate) fn is_shared_folder_in(dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let norm = |p: &Path| -> String {
        resolve(p)
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    let target = norm(dir);
    // `parse(resolve(dir)).root`
    let root: PathBuf = resolve(dir)
        .components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
        .collect();
    if target == norm(&root) {
        return true;
    }
    // Anything inside Windows itself.
    let windows = env("SystemRoot").or_else(|| env("windir"));
    if let Some(windows) = windows.filter(|w| !w.is_empty()) {
        let root = norm(Path::new(&windows));
        if target == root
            || target.starts_with(&format!("{root}\\"))
            || target.starts_with(&format!("{root}/"))
        {
            return true;
        }
    }
    let home = crate::util::paths::home_dir();
    let var = |name: &str| env(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let shared = [
        Some(home.clone()).filter(|h| !h.as_os_str().is_empty()),
        Some(home.join("Desktop")),
        Some(home.join("Downloads")),
        Some(home.join("Documents")),
        Some(home.join("OneDrive")),
        Some(home.join("OneDrive").join("Desktop")),
        var("ProgramFiles"),
        var("ProgramFiles(x86)"),
        var("ProgramW6432"),
        var("ProgramData"),
        var("APPDATA"),
        var("LOCALAPPDATA"),
        var("LOCALAPPDATA").map(|p| p.join("Programs")),
        var("PUBLIC"),
        var("PUBLIC").map(|p| p.join("Desktop")),
    ];
    shared.iter().flatten().any(|p| norm(p) == target)
}

/// A folder with game folders in it (two or more subfolders with an exe of their own), or a Steam library root.
async fn holds_several_games(dir: &str) -> bool {
    let name = dir.trim_end_matches(['\\', '/']).to_lowercase();
    if name.ends_with("steamapps")
        || name.ends_with("steamapps\\common")
        || name.ends_with("steamapps/common")
    {
        return true;
    }
    let dir = PathBuf::from(dir);
    blocking(move || {
        let Ok(list) = list_folder(&dir) else {
            return false;
        };
        let mut games = 0;
        for folder in list.folders {
            // An unreadable subfolder is not counted.
            let Ok(inner) = std::fs::read_dir(&folder) else {
                continue;
            };
            let has_exe = inner.flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .ends_with(".exe")
            });
            if has_exe {
                games += 1;
                if games >= 2 {
                    return true;
                }
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

fn positive(value: Option<&Value>) -> Option<i64> {
    value
        .filter(|v| v.is_number())
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|n| n as i64)))
        .filter(|n| *n > 0)
}

/// The size the game's client recorded (Steam, Epic); None when it has none.
fn recorded_size(game: &Game) -> Option<i64> {
    let extra = game.extra.as_ref()?;
    match game.source {
        SourceId::Steam => positive(extra.get("sizeOnDisk")),
        SourceId::Epic => positive(extra.get("epicInstallSize")),
        _ => None,
    }
}

/// The recompilation the game is played from (its disc image is gone), if any.
fn recomp_of(game: &Game) -> Option<String> {
    recomp_in_place_of(game).filter(|id| !id.is_empty())
}

/// A game this PC can size: an installed game, or one whose recompilation stands in for its disc image (it is played
/// from the recompilation's folder).
fn sizable(game: Option<&Game>) -> bool {
    game.is_some_and(|g| g.installed || recomp_in_place_of(g).is_some())
}

/// What is measured for the game: its ROM path (a dumped PS4 game: its whole folder, not the eboot.bin it starts
/// from), or its install folder. A size stored for another path is measured again, so a PS4 game sized by its
/// eboot.bin before is corrected by the next pass.
fn measured_path(game: &Game) -> Option<String> {
    if game.source != SourceId::Rom {
        return game.install_dir.clone();
    }
    game.rom_path
        .as_deref()
        .filter(|path| !path.is_empty())
        .and_then(|path| rom_game_folder(path, game))
        .filter(|folder| !folder.is_empty())
        .or_else(|| game.rom_path.clone())
}

/// The title Steam is asked about: the user's own, else the game's.
fn match_title(game: &Game) -> String {
    game.user
        .title_override
        .as_deref()
        .map(js_trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(&game.title)
        .to_string()
}

/// The title a not-installed game is matched to Steam by (another store's game; never a Steam game, a ROM or a manual
/// game); None when it is not matched by title at all.
fn match_key_of(game: &Game) -> Option<String> {
    if matches!(
        game.source,
        SourceId::Steam | SourceId::Rom | SourceId::Manual
    ) {
        return None;
    }
    let key: String = same_game_key(&match_title(game));
    Some(key).filter(|key| !key.is_empty())
}

/// True when measuring needs a walk or a read (anything but the client's own record).
fn needs_disk(game: &Game) -> bool {
    recorded_size(game).is_none()
}

/// The game's Steam app id (steam_store.rs).
fn steam_app(game: &Game) -> Option<i64> {
    steam_app_id_of(game)
}

/// The GOG product id of a GOG game (`game.extra?.gogProductId ?? game.externalId`).
fn gog_id(game: &Game) -> Option<String> {
    if game.source != SourceId::Gog {
        return None;
    }
    let id = match game.extra.as_ref().and_then(|e| e.get("gogProductId")) {
        None | Some(Value::Null) => game.external_id.clone(),
        Some(Value::String(id)) => id.clone(),
        Some(other) => other.to_string(),
    };
    Some(id).filter(|id| !id.is_empty())
}

/// The size a storage record holds (0 is none).
fn storage_bytes(storage: Option<&GameMetadataStorage>) -> Option<i64> {
    storage.and_then(|s| s.bytes).filter(|bytes| *bytes != 0)
}

fn is_unmeasurable(size: &Size) -> bool {
    size.unmeasurable == Some(true)
}

fn unmeasurable_size(path: String, measured_at: String) -> Size {
    Size {
        bytes: 0,
        how: GameInstallSizeHow::Folder,
        path: Some(path),
        measured_at,
        unmeasurable: Some(true),
    }
}

/// `Number(text.slice(0, 4))`, when it is a year.
fn year_of(date: Option<&str>) -> Option<i64> {
    let head: String = date?.chars().take(4).collect();
    js_trim(&head)
        .parse::<f64>()
        .ok()
        .filter(|year| *year > 0.0)
        .map(|year| year as i64)
}

pub(super) fn describe_size(bytes: Option<i64>) -> String {
    match bytes {
        None => "no size".to_string(),
        Some(bytes) => {
            // `toFixed(2)`: a tie goes up (Rust's `{:.2}` sends it to the even digit).
            let hundredths = ((i128::from(bytes) * 100 + (1 << 29)) >> 30).max(0);
            format!("{}.{:02} GB", hundredths / 100, hundredths % 100)
        }
    }
}

/// What a game in flight is doing (a lookup, a folder walk), for the status line and the slow-step report.
struct InFlight {
    title: String,
    step: String,
    since: i64,
    started: i64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Count {
    done: usize,
    total: usize,
}

/// The games a measure pass is for.
#[derive(Debug, Clone)]
enum Wanted {
    All,
    Ids(IndexSet<String>),
}

impl Wanted {
    fn has(&self, id: &str) -> bool {
        match self {
            Wanted::All => true,
            Wanted::Ids(ids) => ids.contains(id),
        }
    }

    fn with(self, more: Wanted) -> Wanted {
        match (self, more) {
            (Wanted::Ids(mut ids), Wanted::Ids(more)) => {
                ids.extend(more);
                Wanted::Ids(ids)
            }
            _ => Wanted::All,
        }
    }
}

/// Which stores a store_size lookup heard from.
#[derive(Debug, Clone, Copy, Default)]
struct Tally {
    answered: bool,
    failed: bool,
}

type SizeRun = Run<Result<Option<Size>, Arc<anyhow::Error>>>;

struct TokenMemo {
    at: i64,
    value: Run<Option<String>>,
}

#[derive(Default)]
struct State {
    disposed: bool,
    /// scan_all ran this session (one start-up scan per run).
    scanned_all: bool,
    epic_token: Option<EpicTokenFn>,
    /// Whether the last ask for the Epic token found one: Epic games then go to the fast lane.
    epic_signed_in: bool,
    /// The answer of the last token ask, kept EPIC_TOKEN_MEMO_MS: a whole pass of Epic games asks once, and a refresh
    /// that keeps failing (Epic's account service down) is not retried for every game.
    token_memo: Option<TokenMemo>,
    /// Games whose Epic lookup failed this run, and when Epic may be asked about them again.
    epic_retry_at: HashMap<String, i64>,
    /// Epic lookups that failed in a row: at EPIC_GIVE_UP, Epic is left alone until `epic_paused_until`.
    epic_fails_in_row: u32,
    epic_paused_until: i64,
    /// Games the fast lane asked Epic about before handing them to the store lane: not asked twice.
    epic_asked: HashSet<String>,
    inflight: IndexMap<String, InFlight>,
    heartbeat: Option<AbortHandle>,
    /// One measurement per game at a time: the pass and a panel open (or the store lane) share it.
    sizing: HashMap<String, SizeRun>,
    /// Games of the running measure / lookup pass, for 'install-size:progress'.
    measure_count: Count,
    fill_count: Count,
    /// One pass at a time; ids asked for while it runs join the next one.
    running: Option<Run<()>>,
    queued: Option<Wanted>,
    refreshing: HashMap<String, Run<Option<Game>>>,
    /// What the fast lane already learned about the games it handed to the store lane.
    handed_over: HashMap<String, Tally>,
    filling: Option<Run<()>>,
    fill_again: bool,
    /// The last pass gave up (offline, rate limited): its retry, already scheduled.
    retry_timer: Option<AbortHandle>,
    last_progress: i64,
    paused: bool,
    /// Folders being added up right now, by game id (a big one takes a while): the latest is named on the bar.
    walking: IndexMap<String, String>,
}

struct Inner {
    library: Arc<dyn InstallSizeLibrary>,
    log: Logger,
    events: Option<Arc<EventBus>>,
    trace: Arc<DiagLog>,
    recomp_dir: Option<RecompDirFn>,
    measure_folder: FolderSizeFn,
    measure_path: PathSizeFn,
    steam_details: SteamDetailsFn,
    raw_exact: SteamInstallSizeFn,
    raw_gog: GogInstallSizeFn,
    raw_search: SteamAppIdByTitleFn,
    raw_epic: EpicInstallSizeFn,
    epic_timeout_ms: u64,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    env: EnvFn,
    /// Every store answer goes through the local cache: a re-import, a second copy or a reset library asks no store.
    /// Without a file (tests), no cache at all: every lookup reaches the injected fetchers.
    cache: Option<SizeCache>,
    /// Steam's store (search, appdetails) allows about 200 calls per 5 minutes per IP and the metadata scraper uses
    /// it too: the size lookups that need it go one at a time, 2.5 s apart. api.steamcmd.net and GOG have their own,
    /// faster limiters (store_sizes.rs).
    store_gate: Option<Arc<RateLimiter>>,
    state: Mutex<State>,
    /// Held while a progress report is worked out and sent, so two threads' reports cannot arrive in the wrong order.
    reporting: ReentrantMutex<()>,
}

pub struct InstallSizeService {
    inner: Arc<Inner>,
}

impl InstallSizeService {
    /// Measure the installed games (all of them when `game_ids` is None) in the background, one at a time.
    pub fn measure(&self, game_ids: Option<Vec<String>>) -> Run<()> {
        self.inner.measure(game_ids)
    }

    /// The game panel opened: an installed game without a current size is measured now; one that is not installed gets
    /// the store's storage requirement. Resolves with the game as it is afterwards.
    pub fn refresh(&self, game_id: &str) -> Run<Option<Game>> {
        self.inner.refresh(game_id)
    }

    /// Fill the store size of every game that is not installed (and of installed games that cannot be measured) in
    /// the background, so the Library can sort and filter by size. Resolves when the pass is done.
    pub fn fill_store_sizes(&self) -> Run<()> {
        self.inner.fill_store_sizes()
    }

    /// The one full scan of a run (at startup): only what has no size yet (new games, moved installs, earlier
    /// failures); later scans, imports and panel opens only fill what this run has not done yet.
    pub fn scan_all(&self) -> Run<()> {
        {
            let mut state = self.inner.state.lock();
            if state.scanned_all || state.disposed {
                return done_run();
            }
            state.scanned_all = true;
        }
        drop(self.inner.measure(None));
        self.inner.fill_store_sizes()
    }

    /// The signed-in Epic account's access token (None when signed out): Epic games are then sized from Epic's own
    /// build manifests, exactly, before any Steam match.
    pub fn use_epic_account(&self, access_token: EpicTokenFn) {
        self.inner.state.lock().epic_token = Some(access_token);
    }

    /// Stop the background work (at once) and write the size cache (when awaited).
    pub fn dispose(&self) -> BoxFuture<'static, ()> {
        let (heartbeat, retry) = {
            let mut state = self.inner.state.lock();
            state.disposed = true;
            (state.heartbeat.take(), state.retry_timer.take())
        };
        for timer in [heartbeat, retry].into_iter().flatten() {
            timer.abort();
        }
        let inner = self.inner.clone();
        async move {
            if let Some(cache) = &inner.cache {
                cache.flush().await;
            }
        }
        .boxed()
    }
}

fn done_run() -> Run<()> {
    async {}.boxed().shared()
}

/// Starts `work` now and gives a handle on it that several callers can await.
fn start<T: Clone + Default + Send + Sync + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> Run<T> {
    let task = spawn_awaited(work);
    async move { task.await.unwrap_or_default() }
        .boxed()
        .shared()
}

pub fn create_install_size_service(
    deps: InstallSizeDeps,
    options: InstallSizeOptions,
) -> InstallSizeService {
    let cache = deps
        .cache_file
        .as_ref()
        .map(|file| create_size_cache(Some(file.clone()), deps.log.clone()));
    let store_gate = deps
        .cache_file
        .as_ref()
        .map(|_| Arc::new(RateLimiter::new(0.4, 1.0)));
    InstallSizeService {
        inner: Arc::new(Inner {
            library: deps.library,
            log: deps.log,
            events: deps.events,
            trace: deps.trace.unwrap_or_else(|| Arc::new(NO_DIAG)),
            recomp_dir: deps.recomp_dir,
            measure_folder: options.folder_size.unwrap_or_else(|| {
                Arc::new(|dir| {
                    async move { Ok(folder_size(dir, FolderSizeOptions::default()).await) }.boxed()
                })
            }),
            measure_path: options.path_size.unwrap_or_else(|| {
                Arc::new(|path| async move { Ok(default_path_size(path).await) }.boxed())
            }),
            steam_details: options.steam_details.unwrap_or_else(|| {
                Arc::new(|app_id| async move { load_steam_app_details(app_id).await }.boxed())
            }),
            raw_exact: options.steam_install_size.unwrap_or_else(|| {
                Arc::new(|app_id| async move { steamcmd_install_size(app_id).await }.boxed())
            }),
            raw_gog: options.gog_install_size.unwrap_or_else(|| {
                Arc::new(|id: String| async move { gog_install_size(&id).await }.boxed())
            }),
            raw_search: options.steam_app_id_by_title.unwrap_or_else(|| {
                Arc::new(|title: String| async move { steam_app_id_by_title(&title).await }.boxed())
            }),
            raw_epic: options.epic_install_size.unwrap_or_else(|| {
                Arc::new(|token: String, game: EpicGameRef| {
                    async move { epic_install_size(&token, &game).await }.boxed()
                })
            }),
            epic_timeout_ms: options.epic_timeout_ms.unwrap_or(EPIC_STEP_MS),
            now: options.now.unwrap_or_else(|| Arc::new(epoch_ms)),
            env: options.env.unwrap_or_else(|| Arc::new(process_env)),
            cache,
            store_gate,
            state: Mutex::new(State::default()),
            reporting: ReentrantMutex::new(()),
        }),
    }
}

// --- clocks, logs and progress -------------------------------------------------------------------------------------

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    /// `new Date().toISOString()`.
    fn now_iso(&self) -> String {
        DateTime::<Utc>::from_timestamp_millis(self.now())
            .unwrap_or_else(Utc::now)
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    /// `Date.now() - Date.parse(iso) < ttl`.
    fn younger_than(&self, iso: &str, ttl: i64) -> bool {
        date_parse_ms(iso).is_some_and(|at| self.now() - at < ttl)
    }

    fn disposed(&self) -> bool {
        self.state.lock().disposed
    }

    fn begin(&self, game: &Game) {
        let now = self.now();
        self.state.lock().inflight.insert(
            game.id.clone(),
            InFlight {
                title: game.title.clone(),
                step: "start".to_string(),
                since: now,
                started: now,
            },
        );
    }

    fn step(&self, game_id: &str, what: &str) {
        let now = self.now();
        if let Some(entry) = self.state.lock().inflight.get_mut(game_id) {
            entry.step = what.to_string();
            entry.since = now;
        }
    }

    fn end(&self, game_id: &str, result: &str) {
        let entry = self.state.lock().inflight.shift_remove(game_id);
        if let Some(entry) = entry {
            self.trace.line(&format!(
                "{game_id} \"{}\": {result} ({} ms)",
                entry.title,
                self.now() - entry.started
            ));
        }
    }

    /// A status line every HEARTBEAT_MS while anything runs: the counts, and every step that has taken too long.
    fn start_heartbeat(self: &Arc<Self>) {
        let mut state = self.state.lock();
        if state.heartbeat.is_some() || state.disposed {
            return;
        }
        let weak = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(HEARTBEAT_MS)).await;
                let Some(inner) = Weak::upgrade(&weak) else {
                    return;
                };
                if !inner.heartbeat() {
                    return;
                }
            }
        });
        state.heartbeat = Some(task.abort_handle());
    }

    /// One status line; false when nothing runs any more (the heartbeat stops).
    fn heartbeat(&self) -> bool {
        let now = self.now();
        let (line, more) = {
            let mut state = self.state.lock();
            let count = |what: &str, count: Count| {
                if count.total > 0 {
                    format!(" {what} {}/{}", count.done, count.total)
                } else {
                    String::new()
                }
            };
            let slow: Vec<String> = state
                .inflight
                .iter()
                .filter(|(_, e)| now - e.since >= SLOW_STEP_MS)
                .map(|(id, e)| {
                    let seconds = ((now - e.since) as f64 / 1000.0).round();
                    format!("{id} \"{}\" {} for {seconds} s", e.title, e.step)
                })
                .collect();
            let line = format!(
                "status:{}{}, {} in flight{}",
                count("measure", state.measure_count),
                count("lookups", state.fill_count),
                state.inflight.len(),
                if slow.is_empty() {
                    String::new()
                } else {
                    format!("; slow: {}", slow.join("; "))
                }
            );
            let more = state.running.is_some() || state.filling.is_some();
            if !more {
                state.heartbeat = None;
            }
            (line, more)
        };
        self.trace.line(&line);
        more
    }

    /// One report for both passes (the measuring of installed games and the lookups of the others): the bottom bar and
    /// the Library header show their sum. Throttled, except the first and last report of a pass (`force`).
    fn report(&self, force: bool) {
        let _in_order = self.reporting.lock();
        let now = self.now();
        let payload = {
            let mut state = self.state.lock();
            if !force && now - state.last_progress < PROGRESS_INTERVAL_MS {
                return;
            }
            state.last_progress = now;
            if state.disposed {
                return;
            }
            let done = (state.measure_count.done + state.fill_count.done) as i64;
            let total = (state.measure_count.total + state.fill_count.total) as i64;
            InstallSizeProgressPayload {
                remaining: total - done,
                done,
                total,
                paused: state.paused.then_some(true),
                current: if total > done {
                    state.walking.values().last().cloned()
                } else {
                    None
                },
            }
        };
        if let Some(events) = &self.events {
            events.emit(PlayOutEvent::InstallSizeProgress(payload));
        }
    }
}

// --- the stores ----------------------------------------------------------------------------------------------------

impl Inner {
    /// The cached answer for `key`, else what `fetch` (not started yet) gives.
    async fn cached(
        &self,
        key: String,
        fetch: BoxFuture<'static, anyhow::Result<Option<i64>>>,
    ) -> anyhow::Result<Option<i64>> {
        match &self.cache {
            Some(cache) => cache.get(&key, move || fetch, None).await,
            None => fetch.await,
        }
    }

    async fn store_turn(gate: Option<Arc<RateLimiter>>) {
        if let Some(gate) = gate {
            gate.take().await;
        }
    }

    async fn steam_exact(&self, app_id: i64) -> anyhow::Result<Option<i64>> {
        let fetch = self.raw_exact.clone();
        self.cached(
            format!("steam:v{STEAM_SIZE_RULES}:{app_id}"),
            async move { fetch(app_id).await }.boxed(),
        )
        .await
    }

    async fn gog_size(&self, product_id: String) -> anyhow::Result<Option<i64>> {
        let fetch = self.raw_gog.clone();
        self.cached(
            format!("gog:{product_id}"),
            async move { fetch(product_id).await }.boxed(),
        )
        .await
    }

    // Title matches and requirements do not change with an update: the month-long cache stands.
    async fn steam_search(&self, title: String) -> anyhow::Result<Option<i64>> {
        let fetch = self.raw_search.clone();
        let gate = self.store_gate.clone();
        self.cached(
            format!("search:{}", same_game_key(&title)),
            async move {
                Self::store_turn(gate).await;
                fetch(title).await
            }
            .boxed(),
        )
        .await
    }

    async fn steam_requirement(&self, app_id: i64) -> anyhow::Result<Option<i64>> {
        let fetch = self.steam_details.clone();
        let gate = self.store_gate.clone();
        self.cached(
            format!("req:{app_id}"),
            async move {
                Self::store_turn(gate).await;
                Ok(fetch(app_id)
                    .await?
                    .and_then(|details| steam_storage_requirement(&details)))
            }
            .boxed(),
        )
        .await
    }

    async fn steam_year(&self, app_id: i64) -> anyhow::Result<Option<i64>> {
        let fetch = self.steam_details.clone();
        let gate = self.store_gate.clone();
        self.cached(
            format!("year:{app_id}"),
            async move {
                Self::store_turn(gate).await;
                let details = fetch(app_id).await?;
                let date = details
                    .as_ref()
                    .and_then(|d| d.release_date.as_ref())
                    .and_then(|r| r.date.as_deref());
                Ok(year_of(parse_steam_release_date(date).as_deref()))
            }
            .boxed(),
        )
        .await
    }

    fn epic_token_now(self: &Arc<Self>, refresh: bool) -> Run<Option<String>> {
        let now = self.now();
        let mut state = self.state.lock();
        if !refresh {
            if let Some(memo) = &state.token_memo {
                if now - memo.at < EPIC_TOKEN_MEMO_MS {
                    return memo.value.clone();
                }
            }
        }
        let ask = state.epic_token.clone();
        let inner = self.clone();
        // A token function that fails (TS: throws; here: panics) is logged and gives no token.
        let value = async move {
            let asked = catch_panic_async(async move {
                match ask {
                    Some(ask) => ask(Some(refresh)).await,
                    None => None,
                }
            });
            let token = asked
                .await
                .unwrap_or_else(|panic| {
                    let why = playout_shared::panics::panic_text(&*panic);
                    inner.log.debug(format!("epic token failed: {why}"));
                    None
                })
                .filter(|token| !token.is_empty());
            inner.state.lock().epic_signed_in = token.is_some();
            token
        }
        .boxed()
        .shared();
        state.token_memo = Some(TokenMemo {
            at: now,
            value: value.clone(),
        });
        value
    }

    /// A build's size, and whether optional (tagged) content makes it an upper bound: two cache entries, one fetch.
    async fn epic_size(&self, token: String, game: EpicGameRef) -> anyhow::Result<EpicAnswer> {
        let optional: Arc<Mutex<Option<i64>>> = Arc::default();
        let app_name = game.app_name.clone();
        let fetch = self.raw_epic.clone();
        let found_optional = optional.clone();
        let bytes = self
            .cached(
                format!("epic:{app_name}"),
                async move {
                    let found = fetch(token, game).await?;
                    *found_optional.lock() = found.as_ref().map(|f| f.optional);
                    Ok(found.map(|f| f.bytes))
                }
                .boxed(),
            )
            .await?;
        let extra = self
            .cached(
                format!("epic-optional:{app_name}"),
                async move { Ok(Some(optional.lock().unwrap_or(0))) }.boxed(),
            )
            .await?;
        Ok(EpicAnswer {
            bytes,
            approximate: extra.is_some_and(|n| n != 0),
        })
    }

    /// Epic's answer for this game is on record: a size found is kept, an answer of "none" (no Windows build) stands
    /// for a month, like the other stores' "none".
    fn epic_answered(&self, game: &Game) -> bool {
        let Some(storage) = &game.metadata.storage else {
            return false;
        };
        storage.epic_checked == Some(true)
            && (storage.how == Some(GameMetadataStorageHow::Epic)
                || self.younger_than(&storage.checked_at, STORAGE_TTL_MS))
    }

    /// Epic should be asked about this game now (it failed recently, or Epic is not answering: not yet).
    fn epic_due(&self, game: &Game) -> bool {
        if epic_ref_of(game).is_none() || self.epic_answered(game) {
            return false;
        }
        let now = self.now();
        let state = self.state.lock();
        state.epic_retry_at.get(&game.id).copied().unwrap_or(0) <= now
            && state.epic_paused_until <= now
    }

    /// An Epic game whose own manifest was not asked yet while signed in (its size so far, if any, is a Steam match).
    fn wants_epic(&self, game: &Game) -> bool {
        let signed_in = self.state.lock().epic_signed_in;
        signed_in && self.epic_due(game)
    }

    fn epic_failed(&self, game: &Game, err: &anyhow::Error) -> EpicAsk {
        let why = describe_error(err);
        self.log
            .debug(format!("epic size of {} failed: {why}", game.id));
        self.trace.line(&format!(
            "{} \"{}\": epic failed: {why}",
            game.id, game.title
        ));
        let now = self.now();
        let paused = {
            let mut state = self.state.lock();
            // The Steam match still gives the game a size meanwhile.
            state
                .epic_retry_at
                .insert(game.id.clone(), now + EPIC_RETRY_MS);
            state.epic_fails_in_row += 1;
            let paused = state.epic_fails_in_row >= EPIC_GIVE_UP;
            if paused {
                state.epic_paused_until = now + FILL_RETRY_MS;
                state.epic_fails_in_row = 0;
            }
            paused
        };
        if paused {
            self.trace.line(&format!(
                "epic: {EPIC_GIVE_UP} lookups failed in a row; Epic left alone for 15 min"
            ));
        }
        EpicAsk::Failed
    }

    /// Epic's figure for a game (bytes None: no Windows build); Failed when Epic could not answer in time (the game is
    /// then left alone for EPIC_RETRY_MS, and a run of failures pauses Epic); SignedOut when signed out of Epic.
    async fn ask_epic(self: &Arc<Self>, game: &Game, epic_ref: EpicGameRef) -> EpicAsk {
        self.step(&game.id, "epic");
        let inner = self.clone();
        // The token (a refresh, when it is about to expire) counts toward Epic's budget too.
        let lookup = async move {
            let Some(token) = inner.epic_token_now(false).await else {
                return Ok(None);
            };
            match inner.epic_size(token, epic_ref.clone()).await {
                Ok(answer) => Ok(Some(answer)),
                // Epic refused the token before it expired (revoked, signed out elsewhere): one refresh, one more try.
                Err(err)
                    if err
                        .downcast_ref::<HttpError>()
                        .is_some_and(|http| http.status == 401) =>
                {
                    let Some(fresh) = inner.epic_token_now(true).await else {
                        anyhow::bail!("Epic refused the sign-in and it could not be renewed");
                    };
                    inner.epic_size(fresh, epic_ref).await.map(Some)
                }
                Err(err) => Err(err),
            }
        };
        // A panic is Epic's failure as well, also in a lookup that is no longer waited for.
        let mut lookup: BoxFuture<'static, anyhow::Result<Option<EpicAnswer>>> =
            crate::main_process::caught(lookup).boxed();
        // Epic's step has its own budget, well inside the lane's minute per game: a silent Epic is an Epic failure (and
        // the Steam match goes on), never a timed-out game that counts toward stopping the lane.
        let budget = Duration::from_millis(self.epic_timeout_ms);
        match tokio::time::timeout(budget, &mut lookup).await {
            Err(_) => {
                // Its answer may still land in the cache.
                tokio::spawn(lookup);
                self.epic_failed(
                    game,
                    &anyhow::anyhow!(
                        "no answer within {} s",
                        self.epic_timeout_ms as f64 / 1000.0
                    ),
                )
            }
            Ok(Err(err)) => self.epic_failed(game, &err),
            Ok(Ok(None)) => EpicAsk::SignedOut,
            Ok(Ok(Some(answer))) => {
                let mut state = self.state.lock();
                state.epic_fails_in_row = 0;
                state.epic_retry_at.remove(&game.id);
                EpicAsk::Answer(answer)
            }
        }
    }
}

// --- measuring installed games -------------------------------------------------------------------------------------

impl Inner {
    /// A folder's stored measure stands: found sizes for good, a failed one for a week.
    fn folder_stands(&self, size: &Size) -> bool {
        !is_unmeasurable(size) || self.younger_than(&size.measured_at, FOLDER_TTL_MS)
    }

    /// The stored size still describes the game: the client's current record, or a measurement of the same path. A
    /// found size is kept for good (measured again only when the game moves or is installed anew); a folder that could
    /// not be added up is tried again weekly.
    fn current(&self, game: &Game) -> bool {
        let Some(size) = &game.install_size else {
            return false;
        };
        // Played from its recompilation: its folder's measure stands (a panel open checks the folder is still there).
        if recomp_of(game).is_some() {
            return size.how == GameInstallSizeHow::Folder && self.folder_stands(size);
        }
        if let Some(recorded) = recorded_size(game) {
            return size.how == GameInstallSizeHow::Store && size.bytes == recorded;
        }
        if size.how == GameInstallSizeHow::Store || size.path != measured_path(game) {
            return false;
        }
        self.folder_stands(size)
    }

    /// The game's size now; None when it is not installed or has nothing at all to measure. A game whose folder cannot
    /// be added up (a shared folder, too many files, unreadable) gets an `unmeasurable` entry, tried again in a week.
    fn size_of(self: &Arc<Self>, game: &Game) -> SizeRun {
        let mut state = self.state.lock();
        if let Some(running) = state.sizing.get(&game.id) {
            return running.clone();
        }
        let inner = self.clone();
        let game = game.clone();
        let id = game.id.clone();
        let task: SizeRun = async move {
            let size = crate::main_process::caught(inner.measure_game(&game)).await;
            inner.state.lock().sizing.remove(&game.id);
            size.map_err(Arc::new)
        }
        .boxed()
        .shared();
        state.sizing.insert(id, task.clone());
        task
    }

    /// The bar names this game while it is measured, wherever the measuring was started from (a pass, a panel open).
    async fn while_walking<T>(&self, game: &Game, work: impl Future<Output = T>) -> T {
        self.state
            .lock()
            .walking
            .insert(game.id.clone(), game.title.clone());
        self.report(true);
        crate::main_process::finally(work, || {
            self.state.lock().walking.shift_remove(&game.id);
            self.report(true);
        })
        .await
    }

    async fn measure_game(&self, game: &Game) -> anyhow::Result<Option<Size>> {
        // A recompilation standing in for the game: the recompilation's folder is what it takes on disk now.
        if let Some(recomp_id) = recomp_of(game) {
            return self.measure_recomp(game, &recomp_id).await;
        }
        if !game.installed {
            return Ok(None);
        }
        if self.current(game) {
            return Ok(game.install_size.clone());
        }
        let measured_at = self.now_iso();
        if let Some(recorded) = recorded_size(game) {
            return Ok(Some(Size {
                bytes: recorded,
                how: GameInstallSizeHow::Store,
                path: game.install_dir.clone(),
                measured_at,
                unmeasurable: None,
            }));
        }
        let Some(path) = measured_path(game).filter(|path| !path.is_empty()) else {
            return Ok(None);
        };
        self.step(&game.id, &format!("walk {path}"));
        self.while_walking(game, self.walk_game(game, path, measured_at))
            .await
            .map(Some)
    }

    async fn walk_game(
        &self,
        game: &Game,
        path: String,
        measured_at: String,
    ) -> anyhow::Result<Size> {
        let measured = |bytes: i64, how: GameInstallSizeHow| Size {
            bytes,
            how,
            path: Some(path.clone()),
            measured_at: measured_at.clone(),
            unmeasurable: None,
        };
        let unmeasurable = || unmeasurable_size(path.clone(), measured_at.clone());
        if game.source == SourceId::Rom {
            return Ok(match (self.measure_path)(path.clone()).await? {
                None => unmeasurable(),
                Some(found) if found.folder => measured(found.bytes, GameInstallSizeHow::Folder),
                Some(found) => measured(found.bytes, GameInstallSizeHow::File),
            });
        }
        if is_shared_folder_in(Path::new(&path), &*self.env) {
            return Ok(unmeasurable());
        }
        // A manual game's folder is its exe's folder, which can be a whole games folder: adding that up is not its size.
        if game.source == SourceId::Manual && holds_several_games(&path).await {
            return Ok(unmeasurable());
        }
        Ok(match (self.measure_folder)(path.clone()).await? {
            None => unmeasurable(),
            Some(bytes) => measured(bytes, GameInstallSizeHow::Folder),
        })
    }

    /// The size of a game played from its recompilation: that recompilation's install folder, kept until it moves.
    async fn measure_recomp(&self, game: &Game, recomp_id: &str) -> anyhow::Result<Option<Size>> {
        let known = match &self.recomp_dir {
            Some(recomp_dir) => recomp_dir(recomp_id).await,
            None => None,
        };
        let Some(dir) = known else {
            return Ok(None);
        };
        let size = game.install_size.as_ref();
        let Some(dir) = dir else {
            // The recompilation is gone (deleted): its folder's size no longer describes the game. The disc image's
            // last size (rom_removed) is shown again.
            if size.is_some_and(|s| s.how == GameInstallSizeHow::Folder) {
                self.library.clear_install_size(&game.id);
            }
            return Ok(None);
        };
        let path = dir.to_string_lossy().into_owned();
        if let Some(size) = size {
            if size.how == GameInstallSizeHow::Folder
                && size.path.as_deref() == Some(path.as_str())
                && self.folder_stands(size)
            {
                return Ok(Some(size.clone()));
            }
        }
        let measured_at = self.now_iso();
        self.step(&game.id, &format!("walk {path} (recompilation)"));
        let found = self
            .while_walking(game, (self.measure_path)(path.clone()))
            .await?;
        Ok(Some(match found {
            None => unmeasurable_size(path, measured_at),
            Some(found) => Size {
                bytes: found.bytes,
                how: GameInstallSizeHow::Folder,
                path: Some(path),
                measured_at,
                unmeasurable: None,
            },
        }))
    }

    async fn pass(self: &Arc<Self>, ids: &Wanted) {
        let games: Vec<Game> = self
            .library
            .games()
            .into_iter()
            .filter(|g| sizable(Some(g)) && ids.has(&g.id))
            .collect();
        let installed = games.len();
        // The client records first (instant, batched), then the walks, each written as soon as it is done: a 150 GB
        // modded install must not hold back the sizes of the games behind it.
        let (walks, mut ordered): (Vec<Game>, Vec<Game>) = games.into_iter().partition(needs_disk);
        let records = ordered.len();
        ordered.extend(walks);
        // Only games without a current size count on the bar (new, moved, or never measured): a library whose sizes are
        // all known shows no bar at all.
        let work: HashSet<String> = ordered
            .iter()
            .filter(|g| !self.current(g))
            .map(|g| g.id.clone())
            .collect();
        self.state.lock().measure_count = Count {
            done: 0,
            total: work.len(),
        };
        if !work.is_empty() {
            self.report(true);
        }
        self.trace.line(&format!(
            "measure: {} installed game(s), {} without a current size",
            ordered.len(),
            work.len()
        ));
        self.start_heartbeat();
        let measured = self.measure_all(&ordered, records, &work).await;
        self.state.lock().measure_count = Count::default();
        self.report(true);
        // None: disposed meanwhile.
        let Some(measured) = measured else { return };
        self.log.info(format!(
            "install sizes: {measured} of {installed} installed game(s)"
        ));
        self.trace.line(&format!(
            "measure done: {measured} of {installed} installed game(s) have a size"
        ));
    }

    /// How many of the games have a size; None when the service was disposed on the way.
    async fn measure_all(
        self: &Arc<Self>,
        ordered: &[Game],
        records: usize,
        work: &HashSet<String>,
    ) -> Option<usize> {
        let mut batch: Vec<(String, GameInstallSize)> = Vec::new();
        let flush = |batch: &mut Vec<(String, GameInstallSize)>| {
            if !batch.is_empty() {
                self.library.set_install_sizes(std::mem::take(batch));
            }
        };
        let mut measured = 0;
        let mut worked = 0;
        for (index, game) in ordered.iter().enumerate() {
            if work.contains(&game.id) {
                self.state.lock().measure_count.done = worked;
                worked += 1;
                self.report(false);
            }
            if self.disposed() {
                return None;
            }
            // The records are on the cards before the first walk starts.
            if index == records {
                flush(&mut batch);
            }
            self.begin(game);
            let size = match self.size_of(game).await {
                Ok(size) => size,
                Err(err) => {
                    let why = describe_error(&err);
                    self.log
                        .debug(format!("install size of {} failed: {why}", game.id));
                    self.end(&game.id, &format!("measure error: {why}"));
                    continue;
                }
            };
            // Client records are instant and many: only the folder walks are logged one by one.
            if needs_disk(game) && work.contains(&game.id) {
                let result = if size.as_ref().is_some_and(is_unmeasurable) {
                    "folder could not be measured".to_string()
                } else {
                    format!("measured {}", describe_size(size.as_ref().map(|s| s.bytes)))
                };
                self.end(&game.id, &result);
            } else {
                self.state.lock().inflight.shift_remove(&game.id);
            }
            // Uninstalled or removed while the folder was being walked.
            let Some(size) = size.filter(|_| sizable(self.library.get_game(&game.id).as_ref()))
            else {
                continue;
            };
            if !is_unmeasurable(&size) {
                measured += 1;
            }
            batch.push((game.id.clone(), size));
            if needs_disk(game) || batch.len() >= WRITE_BATCH {
                flush(&mut batch);
            }
        }
        flush(&mut batch);
        Some(measured)
    }

    fn measure(self: &Arc<Self>, game_ids: Option<Vec<String>>) -> Run<()> {
        let wanted = match game_ids {
            Some(ids) => Wanted::Ids(ids.into_iter().collect()),
            None => Wanted::All,
        };
        let mut state = self.state.lock();
        if state.disposed {
            return done_run();
        }
        if let Some(running) = state.running.clone() {
            state.queued = Some(match state.queued.take() {
                Some(queued) => queued.with(wanted),
                None => wanted,
            });
            return running;
        }
        let inner = self.clone();
        // The task's first lock waits for this one: `running` is set before it can be cleared. `queued` is emptied here,
        // not in the task: ids asked for before the task gets its first turn must not be lost.
        state.queued = None;
        let run = start(async move {
            let mut next = wanted;
            loop {
                let passed = catch_panic_async(inner.pass(&next)).await;
                if passed.is_err() {
                    inner.log.error("install sizes: the measure pass failed");
                }
                let mut state = inner.state.lock();
                match state.queued.take() {
                    Some(queued) if passed.is_ok() && !state.disposed => next = queued,
                    _ => {
                        state.running = None;
                        return;
                    }
                }
            }
        });
        state.running = Some(run.clone());
        run
    }
}

// --- one game's size -----------------------------------------------------------------------------------------------

impl Inner {
    /// `store_ok` false: the fast lane, which must never wait on Steam's store (2.5 s a call): a game that needs the
    /// store (a title search, a release year, the storage requirement) comes back Deferred for the store lane.
    async fn refresh_one(
        self: Arc<Self>,
        game_id: String,
        store_ok: bool,
    ) -> Result<Option<Game>, Deferred> {
        let Some(game) = self.library.get_game(&game_id) else {
            return Ok(None);
        };
        if recomp_of(&game).is_some() {
            // Played from its recompilation: that folder's size (no store figure: the recompilation is not the store's
            // game).
            if let Ok(Some(size)) = self.size_of(&game).await {
                if sizable(self.library.get_game(&game_id).as_ref()) {
                    self.library
                        .set_install_sizes(vec![(game_id.clone(), size)]);
                }
            }
            return Ok(self.library.get_game(&game_id));
        }
        if !game.installed {
            return self.storage_for(game, store_ok).await;
        }
        // Installed since the last measurement, moved, or updated by its client: measured again.
        if !self.current(&game) {
            if let Ok(Some(size)) = self.size_of(&game).await {
                if self.library.get_game(&game_id).is_some_and(|g| g.installed) {
                    self.library
                        .set_install_sizes(vec![(game_id.clone(), size)]);
                }
            }
        }
        // A folder that cannot be added up still gets the store's figure, like a game that is not installed.
        match self.library.get_game(&game_id) {
            Some(after) if after.install_size.as_ref().is_some_and(is_unmeasurable) => {
                self.storage_for(after, store_ok).await
            }
            after => Ok(after),
        }
    }

    /// The store's size of the game in metadata.storage, unless it was checked within the month.
    async fn storage_for(
        self: &Arc<Self>,
        game: Game,
        store_ok: bool,
    ) -> Result<Option<Game>, Deferred> {
        let storage = game.metadata.storage.clone();
        // A partial answer (a source failed) is asked again the next day; a title change asks again at once, because
        // the Steam match was made by title.
        let same_title = storage
            .as_ref()
            .and_then(|s| s.match_key.as_deref())
            .filter(|key| !key.is_empty())
            .is_none_or(|key| match_key_of(&game).as_deref() == Some(key));
        // A panel opened before any pass: whether Epic is signed in is not known yet (an Epic game only).
        let signed_in = self.state.lock().epic_signed_in;
        if !signed_in && self.epic_due(&game) {
            self.epic_token_now(false).await;
        }
        // A size found is kept for good (a title change aside); a check that found none is tried again after its TTL.
        if let Some(storage) = &storage {
            if same_title
                && !self.wants_epic(&game)
                && !steam_size_stale(storage)
                && (storage_bytes(Some(storage)).is_some()
                    || self.younger_than(&storage.checked_at, storage_ttl(storage)))
            {
                return Ok(Some(game));
            }
        }
        // An Epic game, signed in to Epic: what the Launcher installs, read from the game's build manifest (exact).
        let asked_before = self.state.lock().epic_asked.remove(&game.id);
        let mut epic_checked = asked_before || self.epic_answered(&game);
        let mut from_epic: Option<EpicAnswer> = None;
        if let Some(epic_ref) = epic_ref_of(&game) {
            if !epic_checked && self.epic_due(&game) {
                if let EpicAsk::Answer(answer) = self.ask_epic(&game, epic_ref).await {
                    from_epic = Some(answer);
                    epic_checked = true;
                }
            }
        }
        // The size it has, when it still goes by the same title.
        let known = storage
            .clone()
            .filter(|s| same_title && storage_bytes(Some(s)).is_some());
        let epic_size = from_epic.and_then(|a| a.bytes.filter(|b| *b != 0).map(|b| (b, a)));
        let mut found = if let Some((bytes, answer)) = epic_size {
            GameMetadataStorage {
                bytes: Some(bytes),
                how: Some(GameMetadataStorageHow::Epic),
                approximate: answer.approximate.then_some(true),
                ..Default::default()
            }
        } else if let Some(known) = known {
            if steam_size_stale(&known) {
                // An exact Steam size from older depot rules: worked out again from Steam's depots only. A failed lookup
                // keeps the size it has (not recorded, so it is tried again), never the store page's estimate in its
                // place.
                match self.restale_steam_size(&game, &known).await {
                    Some(fresh) => fresh,
                    None => return Ok(Some(game)),
                }
            } else if epic_checked {
                // A game re-checked only for Epic's figure (it has a size already): Epic gave none, so the size it has
                // stands. The Steam lookup is not redone, where a passing failure could swap an exact match for an
                // estimate.
                known
            } else {
                return Ok(Some(game));
            }
        } else {
            match self.store_size(&game, store_ok).await {
                Err(Deferred) => {
                    // The store lane finishes it without asking Epic again.
                    if epic_checked {
                        self.state.lock().epic_asked.insert(game.id.clone());
                    }
                    return Err(Deferred);
                }
                // Every source failed (offline, rate limited): not recorded, so the next open asks again.
                Ok(None) => return Ok(Some(game)),
                // Epic has no Windows build of it (or no size): a Steam match stands, and Epic is not asked again this
                // month.
                Ok(Some(found)) => found,
            }
        };
        if epic_checked {
            found.epic_checked = Some(true);
        }
        found.checked_at = self.now_iso();
        let Some(latest) = self.library.get_game(&game.id) else {
            return Ok(None);
        };
        // The same answer as last time (the full scan re-asks every game): written quietly, no library:changed for the
        // UI to refetch thousands of unchanged games.
        let same = latest.metadata.storage.as_ref().is_some_and(|before| {
            before.bytes == found.bytes
                && before.how == found.how
                && before.steam_app_id == found.steam_app_id
                && before.partial == found.partial
                && before.match_key == found.match_key
                && before.epic_checked == found.epic_checked
                && before.approximate == found.approximate
        });
        Ok(self.library.apply_storage(&game.id, found, same))
    }

    /// A Steam size worked out by older depot rules, worked out again by the current ones from the same Steam app. The
    /// stored record with the new size (or the same one, when Steam lists no size now) and the current rules; None when
    /// the lookup failed or there is no app to ask, so the stored size stands and is tried again later.
    async fn restale_steam_size(
        &self,
        game: &Game,
        storage: &GameMetadataStorage,
    ) -> Option<GameMetadataStorage> {
        let app_id = if storage.how == Some(GameMetadataStorageHow::SteamMatch) {
            storage.steam_app_id
        } else {
            steam_app(game)
        }
        .filter(|id| *id != 0)?;
        self.step(&game.id, "steam");
        let exact = match self.steam_exact(app_id).await {
            Ok(exact) => exact.filter(|bytes| *bytes != 0),
            Err(err) => {
                let why = describe_error(&err);
                self.log.debug(format!(
                    "steam size of {} (older rules) failed: {why}",
                    game.id
                ));
                self.trace.line(&format!(
                    "{} \"{}\": steam (older rules) failed: {why}",
                    game.id, game.title
                ));
                return None;
            }
        };
        Some(GameMetadataStorage {
            bytes: exact.or(storage.bytes),
            steam_rules: Some(STEAM_SIZE_RULES),
            ..storage.clone()
        })
    }

    /// Asks one source and notes whether it answered; None for no answer, or one of "none" (0 is none).
    async fn attempt(
        &self,
        game: &Game,
        tally: &mut Tally,
        what: &str,
        ask: impl Future<Output = anyhow::Result<Option<i64>>>,
    ) -> Option<i64> {
        self.step(&game.id, what);
        match ask.await {
            Ok(answer) => {
                tally.answered = true;
                answer.filter(|n| *n != 0)
            }
            Err(err) => {
                let why = describe_error(&err);
                self.log
                    .debug(format!("{what} size of {} failed: {why}", game.id));
                self.trace.line(&format!(
                    "{} \"{}\": {what} failed: {why}",
                    game.id, game.title
                ));
                tally.failed = true;
                None
            }
        }
    }

    fn defer(&self, game: &Game, tally: Tally) -> Deferred {
        self.state.lock().handed_over.insert(game.id.clone(), tally);
        Deferred
    }

    /// A not-installed game's size from its store: what Steam would install, else the GOG installer, else Steam's disk
    /// space requirement. An empty record when the stores answered with none; None when none of them could be reached.
    /// (`checked_at` is the caller's to set.)
    async fn store_size(
        &self,
        game: &Game,
        store_ok: bool,
    ) -> Result<Option<GameMetadataStorage>, Deferred> {
        // A game the fast lane handed over: its steamcmd / GOG answers are known (and failed or empty); not asked twice.
        let carried = if store_ok {
            self.state.lock().handed_over.remove(&game.id)
        } else {
            None
        };
        let mut tally = carried.unwrap_or_default();
        // The game's own Steam app (a Steam game, or one the scrapers matched to Steam): what Steam installs.
        let own = steam_app(game);
        if let (Some(own), None) = (own, carried) {
            let ask = self.steam_exact(own);
            if let Some(exact) = self.attempt(game, &mut tally, "steam", ask).await {
                return Ok(Some(GameMetadataStorage {
                    bytes: Some(exact),
                    how: Some(GameMetadataStorageHow::Steam),
                    steam_rules: Some(STEAM_SIZE_RULES),
                    ..Default::default()
                }));
            }
        }
        if let (Some(gog_id), None) = (gog_id(game), carried) {
            let ask = self.gog_size(gog_id);
            if let Some(installer) = self.attempt(game, &mut tally, "gog", ask).await {
                return Ok(Some(GameMetadataStorage {
                    bytes: Some(installer),
                    how: Some(GameMetadataStorageHow::Gog),
                    ..Default::default()
                }));
            }
        }
        // Another store's game with no size of its own: the same game on Steam (a Steam copy in the library, else the
        // Steam game with exactly this title) is about the same install.
        // Manual games are titled from exe and folder names, which match unrelated Steam games too easily.
        let mut matched: Option<i64> = None;
        let match_key = match_key_of(game);
        if let (None, Some(key)) = (own, &match_key) {
            let copies: Vec<Game> = self
                .library
                .games()
                .into_iter()
                .filter(|g| {
                    g.source == SourceId::Steam
                        && g.id != game.id
                        && same_game_key(&g.title) == *key
                })
                .collect();
            // Two Steam games of that name in the library (a remake and its original): neither is known to be this one.
            match copies.as_slice() {
                [copy] => matched = steam_app(copy),
                [] => {
                    if !store_ok {
                        return Err(self.defer(game, tally));
                    }
                    let ask = self.steam_search(match_title(game));
                    matched = self.attempt(game, &mut tally, "steam match", ask).await;
                }
                _ => {}
            }
            // A remake can be the only Steam game of that name ("Dead Space" 2023 for the 2008 game): when both release
            // years are known they must agree, give or take a year.
            let year = year_of(game.metadata.release_date.as_deref());
            if let (Some(app_id), Some(year)) = (matched, year) {
                if !store_ok {
                    return Err(self.defer(game, tally));
                }
                // Cached like the sizes: a re-run of the pass does not ask the store for every year again.
                match self.steam_year(app_id).await {
                    Ok(Some(steam_year)) if (steam_year - year).abs() > 1 => matched = None,
                    Ok(_) => {}
                    Err(err) => self.log.debug(format!(
                        "steam release year of {app_id} failed: {}",
                        describe_error(&err)
                    )),
                }
            }
            if let Some(app_id) = matched {
                let ask = self.steam_exact(app_id);
                if let Some(exact) = self.attempt(game, &mut tally, "steam", ask).await {
                    return Ok(Some(GameMetadataStorage {
                        bytes: Some(exact),
                        how: Some(GameMetadataStorageHow::SteamMatch),
                        steam_app_id: Some(app_id),
                        match_key,
                        steam_rules: Some(STEAM_SIZE_RULES),
                        ..Default::default()
                    }));
                }
            }
        }
        if let Some(required) = own.or(matched) {
            if !store_ok {
                return Err(self.defer(game, tally));
            }
            let ask = self.steam_requirement(required);
            if let Some(bytes) = self
                .attempt(game, &mut tally, "steam requirement", ask)
                .await
            {
                return Ok(Some(GameMetadataStorage {
                    bytes: Some(bytes),
                    how: Some(GameMetadataStorageHow::Requirement),
                    steam_app_id: own.is_none().then_some(required),
                    partial: tally.failed.then_some(true),
                    match_key,
                    ..Default::default()
                }));
            }
        }
        if game.source == SourceId::Rom {
            return Ok(Some(GameMetadataStorage::default()));
        }
        // Not recorded only when every source asked failed; nothing to ask, or an answer of "none", is recorded.
        if tally.failed && !tally.answered {
            return Ok(None);
        }
        Ok(Some(GameMetadataStorage {
            partial: tally.failed.then_some(true),
            match_key,
            ..Default::default()
        }))
    }

    fn refresh(self: &Arc<Self>, game_id: &str) -> Run<Option<Game>> {
        let mut state = self.state.lock();
        if let Some(existing) = state.refreshing.get(game_id) {
            return existing.clone();
        }
        let inner = self.clone();
        let id = game_id.to_string();
        let run = start(async move {
            // With the store allowed, nothing is deferred: a game or None.
            let game = catch_panic_async(inner.clone().refresh_one(id.clone(), true))
                .await
                .ok()
                .and_then(Result::ok)
                .flatten();
            inner.state.lock().refreshing.remove(&id);
            game
        });
        state.refreshing.insert(game_id.to_string(), run.clone());
        run
    }
}

/// How long an answer without a size stands.
fn storage_ttl(storage: &GameMetadataStorage) -> i64 {
    if storage.partial == Some(true) {
        PARTIAL_TTL_MS
    } else {
        STORAGE_TTL_MS
    }
}

// --- the background lookups ----------------------------------------------------------------------------------------

/// One lane of the lookups (see `fill_pass`).
struct Lane<'a> {
    queue: &'a Mutex<VecDeque<Game>>,
    /// Where a game that needs Steam's store goes.
    store_queue: &'a Mutex<VecDeque<Game>>,
    store_ok: bool,
    /// The store lane keeps going while the fast lane may still hand it games.
    fast_finished: &'a AtomicBool,
    found: &'a AtomicU32,
    done: &'a AtomicU32,
    failed_in_row: AtomicU32,
    stop: AtomicBool,
}

impl Inner {
    /// Not installed (or not measurable) and no store size checked within its TTL: the background pass's work.
    fn needs_store_size(&self, game: &Game) -> bool {
        if game.installed && !game.install_size.as_ref().is_some_and(is_unmeasurable) {
            return false;
        }
        if matches!(game.source, SourceId::Rom | SourceId::Manual) {
            return false;
        }
        let Some(storage) = &game.metadata.storage else {
            return true;
        };
        if storage
            .match_key
            .as_deref()
            .is_some_and(|key| !key.is_empty() && match_key_of(game).as_deref() != Some(key))
        {
            return true;
        }
        // A Steam size from older depot rules (Black Desert counted nine copies of its client).
        if steam_size_stale(storage) {
            return true;
        }
        // An Epic game, signed in: its exact size from Epic replaces a Steam match, once.
        if self.wants_epic(game) {
            return true;
        }
        // Found once, kept: only the games still without a size are looked up again (after their TTL).
        if storage_bytes(Some(storage)).is_some() {
            return false;
        }
        date_parse_ms(&storage.checked_at).is_some_and(|at| self.now() - at >= storage_ttl(storage))
    }

    /// Answered by api.steamcmd.net or GOG alone (an own Steam app or a GOG game); the rest need Steam's store.
    fn fast_lane(&self, game: &Game) -> bool {
        steam_app(game).is_some() || self.wants_epic(game) || gog_id(game).is_some()
    }

    /// Looks up one game of a lane; false when it was handed to the store lane (and is counted there).
    async fn lane_game(self: &Arc<Self>, lane: &Lane<'_>, game: Game) -> bool {
        let Some(current) = self
            .library
            .get_game(&game.id)
            .filter(|g| self.needs_store_size(g))
        else {
            return true;
        };
        if lane.store_ok && self.state.lock().inflight.contains_key(&game.id) {
            self.step(&game.id, "store lane");
        } else {
            self.begin(&current);
        }
        let asked: BoxFuture<'static, Result<Option<Game>, Deferred>> = if lane.store_ok {
            self.refresh(&game.id).map(Ok).boxed()
        } else {
            self.clone().refresh_one(game.id.clone(), false).boxed()
        };
        // A panic fails this game only, not the whole pass.
        let mut lookup = catch_panic_async(asked).boxed();
        // One game cannot hold up the rest: past GAME_TIMEOUT_MS the worker moves on (the lookup may still land later)
        // and the log names the step it was stuck in.
        let limit = Duration::from_millis(GAME_TIMEOUT_MS);
        match tokio::time::timeout(limit, &mut lookup).await {
            Err(_) => {
                tokio::spawn(lookup);
                let stuck = self
                    .state
                    .lock()
                    .inflight
                    .get(&game.id)
                    .map_or_else(|| "unknown step".to_string(), |e| e.step.clone());
                self.end(
                    &game.id,
                    &format!(
                        "gave up after {} s, stuck in: {stuck}",
                        GAME_TIMEOUT_MS / 1000
                    ),
                );
                lane.failed_in_row.fetch_add(1, Ordering::SeqCst);
            }
            Ok(Err(panic)) => {
                let why = playout_shared::panics::panic_text(&*panic);
                self.log
                    .debug(format!("install size of {} failed: {why}", game.id));
                self.end(&game.id, &format!("error: {why}"));
                lane.failed_in_row.fetch_add(1, Ordering::SeqCst);
            }
            Ok(Ok(Err(Deferred))) => {
                // Needs Steam's store: the store lane finishes it; it is counted there.
                self.step(&game.id, "waiting for the store lane");
                lane.store_queue.lock().push_back(game);
                return false;
            }
            Ok(Ok(Ok(after))) => {
                let storage = after.as_ref().and_then(|g| g.metadata.storage.as_ref());
                if storage_bytes(storage).is_some() {
                    lane.found.fetch_add(1, Ordering::SeqCst);
                }
                // Nothing recorded: every store it asked failed.
                if after.as_ref().is_some_and(|g| self.needs_store_size(g)) {
                    lane.failed_in_row.fetch_add(1, Ordering::SeqCst);
                    self.end(&game.id, "every store failed");
                } else {
                    lane.failed_in_row.store(0, Ordering::SeqCst);
                    let how = storage
                        .and_then(|s| s.how)
                        .map(|how| format!(" ({})", how.as_str()))
                        .unwrap_or_default();
                    let size = describe_size(storage.and_then(|s| s.bytes));
                    self.end(&game.id, &format!("{size}{how}"));
                }
            }
        }
        if lane.failed_in_row.load(Ordering::SeqCst) >= FILL_GIVE_UP {
            lane.stop.store(true, Ordering::SeqCst);
        }
        true
    }

    async fn lane_worker(self: &Arc<Self>, lane: &Lane<'_>) {
        while !self.disposed() && !lane.stop.load(Ordering::SeqCst) {
            // Read before the queue: the fast lane's last game is in the queue by the time it says it is finished.
            let last = !lane.store_ok || lane.fast_finished.load(Ordering::SeqCst);
            let next = lane.queue.lock().pop_front();
            let Some(game) = next else {
                if last {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            if !self.lane_game(lane, game).await {
                continue;
            }
            let done = lane.done.fetch_add(1, Ordering::SeqCst) + 1;
            self.state.lock().fill_count.done = done as usize;
            self.report(false);
            // Answers from the cache take no time: let the other tasks breathe between them.
            tokio::task::yield_now().await;
        }
    }

    /// Resolves false when a lane gave up after FILL_GIVE_UP games in a row could not be looked up.
    async fn fill_pass(self: &Arc<Self>) -> bool {
        // Signed in to Epic or not decides which Epic games are asked again and which lane they go to.
        self.epic_token_now(false).await;
        // Games without any size first: they are the ones missing from the Size filter and sort. Re-checks of known
        // sizes (the full scan) follow.
        let mut ordered: Vec<Game> = self
            .library
            .games()
            .into_iter()
            .filter(|g| self.needs_store_size(g))
            .collect();
        if ordered.is_empty() {
            return true;
        }
        let has_size = |g: &Game| storage_bytes(g.metadata.storage.as_ref()).is_some();
        ordered.sort_by_key(has_size);
        let total = ordered.len();
        self.log.info(format!(
            "install sizes: looking up {total} game(s) that are not installed"
        ));
        {
            let mut state = self.state.lock();
            state.paused = false;
            state.fill_count = Count { done: 0, total };
        }
        self.report(true);
        self.trace.line(&format!(
            "lookups: {total} game(s) that are not installed, {} without any size yet",
            ordered.iter().filter(|g| !has_size(g)).count()
        ));
        self.start_heartbeat();

        // Two lanes. The fast lane asks api.steamcmd.net and GOG only, FILL_CONCURRENCY at a time; a game that needs
        // Steam's store (no steamcmd size, a title match, a release year, the storage requirement) moves to the store
        // lane, which goes one game at a time behind the store's pacing. A slow store never holds up the fast lane.
        let (fast, slow): (VecDeque<Game>, VecDeque<Game>) =
            ordered.into_iter().partition(|g| self.fast_lane(g));
        let fast_queue = Mutex::new(fast);
        let store_queue = Mutex::new(slow);
        let fast_finished = AtomicBool::new(false);
        let found = AtomicU32::new(0);
        let done = AtomicU32::new(0);
        let lane = |store_ok: bool| Lane {
            queue: if store_ok { &store_queue } else { &fast_queue },
            store_queue: &store_queue,
            store_ok,
            fast_finished: &fast_finished,
            found: &found,
            done: &done,
            failed_in_row: AtomicU32::new(0),
            stop: AtomicBool::new(false),
        };
        let fast_lane = lane(false);
        let store_lane = lane(true);
        join(
            async {
                join_all((0..FILL_CONCURRENCY).map(|_| self.lane_worker(&fast_lane))).await;
                fast_finished.store(true, Ordering::SeqCst);
            },
            self.lane_worker(&store_lane),
        )
        .await;
        if fast_lane.stop.load(Ordering::SeqCst) || store_lane.stop.load(Ordering::SeqCst) {
            // The count stays up while the retry waits: those games still have no fresh size.
            let left = self
                .library
                .games()
                .iter()
                .filter(|g| self.needs_store_size(g))
                .count();
            {
                let mut state = self.state.lock();
                state.paused = true;
                state.fill_count = Count {
                    done: 0,
                    total: left,
                };
            }
            self.report(true);
            self.log.info(format!(
                "install sizes: the stores are not answering; trying again in {} min",
                FILL_RETRY_MS / 60_000
            ));
            self.trace.line(&format!(
                "lookups paused: {left} game(s) left; the stores are not answering; retry in 15 min"
            ));
            return false;
        }
        self.state.lock().fill_count = Count::default();
        self.report(true);
        let found = found.load(Ordering::SeqCst);
        self.log.info(format!(
            "install sizes: {found} of {total} game(s) that are not installed have a size"
        ));
        self.trace.line(&format!(
            "lookups done: {found} of {total} game(s) have a size"
        ));
        true
    }

    /// The one retry after a pass that gave up.
    fn schedule_retry(self: &Arc<Self>) -> AbortHandle {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(FILL_RETRY_MS as u64)).await;
            if let Some(inner) = Weak::upgrade(&weak) {
                inner.state.lock().retry_timer = None;
                drop(inner.fill_store_sizes());
            }
        })
        .abort_handle()
    }

    fn fill_store_sizes(self: &Arc<Self>) -> Run<()> {
        let mut state = self.state.lock();
        if state.disposed {
            return done_run();
        }
        if let Some(filling) = state.filling.clone() {
            state.fill_again = true;
            return filling;
        }
        let inner = self.clone();
        // Cleared here, not in the task: a call made before the task gets its first turn asks for one more pass.
        state.fill_again = false;
        let run = start(async move {
            loop {
                let passed = catch_panic_async(inner.fill_pass()).await;
                if passed.is_err() {
                    inner.log.error("install sizes: the lookup pass failed");
                }
                let mut state = inner.state.lock();
                if matches!(passed, Ok(true)) && state.fill_again && !state.disposed {
                    state.fill_again = false;
                    continue;
                }
                // Gave up: one retry later, not an immediate re-run over the same failing games.
                if matches!(passed, Ok(false)) && !state.disposed && state.retry_timer.is_none() {
                    state.retry_timer = Some(inner.schedule_retry());
                }
                state.filling = None;
                return;
            }
        });
        state.filling = Some(run.clone());
        run
    }
}
