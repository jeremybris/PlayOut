// GOG games the user hid in GOG Galaxy 2.0. Galaxy keeps the choice in `UserReleaseProperties.isHidden` of its
// SQLite database, keyed by release key (`gog_<productId>` for GOG's own games; other stores' games carry their own
// prefixes and are not read here). Recipe and rules: docs/research/store-accounts.md §3.2 D.
//
// The database is read with `rusqlite` (SQLite bundled), and only from a temporary copy of `galaxy-2.0.db` with its
// `-wal` and `-shm` files: Galaxy holds the live files open in WAL mode, and nothing here may lock or write them. The
// copy (which also holds Galaxy's per-game authorizations) lives in a private temp folder only for the read and is
// deleted right after it; only release keys are queried. Galaxy's user ids exceed 2^53, so they are compared as text.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use futures::future::{join_all, BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use playout_shared::types::{Game, SourceId};
use regex::Regex;
use serde_json::{json, Value};

use crate::host::{host, HostEvent};
use crate::logger::{create_logger, Logger};
use crate::util::fs::{stat_safe, Stats, StatsExt, RM_RETRY};
use crate::util::paths::known_folders;
use crate::util::real_fs::rm;

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("gog"));

const DB_FILE: &str = "galaxy-2.0.db";
const SIDE_FILES: [&str; 2] = ["-wal", "-shm"];

const HIDDEN_QUERY: &str = "
  SELECT releaseKey FROM UserReleaseProperties
  WHERE isHidden = 1
    AND releaseKey LIKE 'gog\\_%' ESCAPE '\\'
    AND CAST(userId AS TEXT) IN (SELECT CAST(id AS TEXT) FROM Users)";

pub fn default_galaxy_storage_dir() -> PathBuf {
    known_folders()
        .program_data
        .join("GOG.com")
        .join("Galaxy")
        .join("storage")
}

// PORT-NOTE: TS loaded `node:sqlite` behind a runtime guard (`loadSqlite`) and answered null, with a warning, when
// that Node build had none. SQLite is compiled into this program, so that branch is gone.

static RELEASE_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^gog_([0-9]+)$").expect("a valid pattern"));

/// Product ids from Galaxy release keys; anything that is not `gog_<digits>` is ignored.
pub fn hidden_product_ids(rows: &[Value]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for row in rows {
        let Some(key) = row.get("releaseKey").and_then(Value::as_str) else {
            continue;
        };
        if let Some(found) = RELEASE_KEY.captures(key) {
            ids.insert(found[1].to_string());
        }
    }
    ids
}

/// Copies one file (`fs.copyFile`): the seam the tests watch and delay.
pub type CopyFileFn =
    Arc<dyn Fn(PathBuf, PathBuf) -> BoxFuture<'static, io::Result<()>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct GalaxyHiddenOptions {
    /// Galaxy's storage folder (tests); default `%ProgramData%\GOG.com\Galaxy\storage`.
    pub storage_dir: Option<PathBuf>,
    pub log: Option<Logger>,
    /// PORT-NOTE: not in TS, whose tests replaced `fs.copyFile` itself. Default: `tokio::fs::copy`.
    pub copy_file: Option<CopyFileFn>,
}

const COPY_PREFIX: &str = "playout-galaxy-hidden-copy-";
/// Copies taken while Galaxy was writing are thrown away and taken again, this many times in all.
const COPY_ATTEMPTS: u32 = 3;

type HiddenIds = Arc<HashSet<String>>;

struct Cache {
    stamp: String,
    ids: HiddenIds,
}

/// The answer of one read, as every caller sharing it gets it (`Err`: the read's task died).
type ReadFuture = Shared<BoxFuture<'static, Result<Option<HiddenIds>, String>>>;

struct Inflight {
    db: PathBuf,
    id: u64,
    promise: ReadFuture,
}

/// Last answer, reused while the database files are unchanged (the copy is 100+ MB).
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
/// The read in progress: overlapping syncs (startup, scan, import) share it instead of each copying the database.
static INFLIGHT: Mutex<Option<Inflight>> = Mutex::new(None);
static NEXT_READ: AtomicU64 = AtomicU64::new(1);

/// The read's `.finally`: forgets the read in progress however it ends (a panic and a stopped runtime included), so
/// a read that died is not handed to every later caller.
struct ClearInflight(u64);

impl Drop for ClearInflight {
    fn drop(&mut self) {
        let mut inflight = INFLIGHT.lock();
        if inflight
            .as_ref()
            .is_some_and(|current| current.id == self.0)
        {
            *inflight = None;
        }
    }
}

/// Copy folders that exist right now, removed synchronously if the process exits mid-read.
static LIVE_COPIES: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static SWEPT_LEFTOVERS: AtomicBool = AtomicBool::new(false);
static EXIT_HOOK: AtomicBool = AtomicBool::new(false);

fn stamp_of(files: &[Option<Stats>]) -> String {
    files
        .iter()
        .map(|s| match s {
            Some(s) => format!("{}:{}", s.len(), s.mtime_ms()),
            None => "-".to_string(),
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// `path + suffix` (the side files sit next to the database under its name plus a suffix).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

async fn stat_all(db: &Path) -> Vec<Option<Stats>> {
    let mut files = vec![db.to_path_buf()];
    files.extend(SIDE_FILES.iter().map(|suffix| with_suffix(db, suffix)));
    join_all(files.into_iter().map(stat_safe)).await
}

/// Copies left by an earlier run that was killed mid-read: they hold Galaxy's authorizations, so they go.
async fn sweep_leftovers() {
    if SWEPT_LEFTOVERS.swap(true, Ordering::SeqCst) {
        return;
    }
    let tmp = std::env::temp_dir();
    let mut names: Vec<String> = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(&tmp).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    let stale: Vec<PathBuf> = {
        let live = LIVE_COPIES.lock();
        names
            .iter()
            .filter(|name| name.starts_with(COPY_PREFIX))
            .map(|name| tmp.join(name))
            .filter(|path| !live.contains(path))
            .collect()
    };
    join_all(stale.iter().map(|path| remove_copy(path, &LOG))).await;
}

async fn remove_copy(path: &Path, logger: &Logger) {
    // Defender and the indexer briefly hold freshly written large files open.
    if let Err(err) = rm(path, RM_RETRY).await {
        logger.warn(format!(
            "gog: cannot delete the temporary Galaxy copy {}: {err}",
            path.display()
        ));
    }
    LIVE_COPIES.lock().remove(path);
}

/// Removes every copy folder that exists right now, without waiting (`process.once('exit', ...)`): the program is
/// ending in the middle of a read.
pub fn remove_live_copies_sync() {
    let paths: Vec<PathBuf> = LIVE_COPIES.lock().iter().cloned().collect();
    for path in paths {
        // Exiting: nothing more to do when it fails.
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// PORT-NOTE: TS hooked the process's `exit` event when the module loaded. Here the hook is the host's will-quit
/// event, taken the first time a copy is made (no copy exists before that). An end without that event
/// (`AppHost::exit`) calls [`remove_live_copies_sync`] itself.
fn hook_exit() {
    if EXIT_HOOK.swap(true, Ordering::SeqCst) {
        return;
    }
    // Kept for the life of the program: the returned unsubscribe is never called.
    let _unsubscribe = host().state().subscribe(Arc::new(|event: &HostEvent| {
        if matches!(event, HostEvent::WillQuit) {
            remove_live_copies_sync();
        }
    }));
}

/// `fs.mkdtemp(prefix)`: a new folder named `prefix` plus six random characters.
async fn mkdtemp(prefix: &Path) -> io::Result<PathBuf> {
    let mut tries = 0;
    loop {
        let suffix: String = {
            use rand::distributions::Alphanumeric;
            use rand::Rng;
            rand::thread_rng()
                .sample_iter(&Alphanumeric)
                .take(6)
                .map(char::from)
                .collect()
        };
        let path = with_suffix(prefix, &suffix);
        match tokio::fs::create_dir(&path).await {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && tries < 16 => tries += 1,
            Err(err) => return Err(err),
        }
    }
}

fn default_copy_file() -> CopyFileFn {
    Arc::new(|from: PathBuf, to: PathBuf| {
        async move { tokio::fs::copy(&from, &to).await.map(|_| ()) }.boxed()
    })
}

/// GOG product ids hidden in Galaxy for the signed-in Galaxy user. An empty set when Galaxy's database does not
/// exist (Galaxy not installed: nothing is hidden there). `None` when the answer is unknown (database unreadable or
/// changing too fast to copy, no signed-in user).
///
/// PORT-NOTE: the read runs as a task of its own, as the TS promise did (it goes on, and removes its copy, when the
/// caller stops waiting). `Err` only when that task died.
pub async fn read_galaxy_hidden_gog_ids(
    options: GalaxyHiddenOptions,
) -> anyhow::Result<Option<HashSet<String>>> {
    let db = options
        .storage_dir
        .clone()
        .unwrap_or_else(default_galaxy_storage_dir)
        .join(DB_FILE);
    let promise = {
        let mut inflight = INFLIGHT.lock();
        match inflight.as_ref() {
            Some(current) if current.db == db => current.promise.clone(),
            _ => {
                let id = NEXT_READ.fetch_add(1, Ordering::SeqCst);
                let logger = options.log.clone().unwrap_or_else(|| LOG.clone());
                let copy_file = options.copy_file.clone().unwrap_or_else(default_copy_file);
                let task = crate::main_process::spawn_awaited({
                    let db = db.clone();
                    async move {
                        let _clear = ClearInflight(id);
                        read_once(&db, &logger, &copy_file).await
                    }
                });
                let promise: ReadFuture = async move { task.await.map_err(|err| err.to_string()) }
                    .boxed()
                    .shared();
                *inflight = Some(Inflight {
                    db: db.clone(),
                    id,
                    promise: promise.clone(),
                });
                promise
            }
        }
    };
    let ids = promise
        .await
        .map_err(|message| anyhow::anyhow!("reading Galaxy's hidden games stopped: {message}"))?;
    Ok(ids.map(|ids| (*ids).clone()))
}

/// What one copy of the database gave.
enum Attempt {
    /// Galaxy wrote during the copy; the files' state after it.
    Changed(Vec<Option<Stats>>),
    Answer(Option<HiddenIds>),
}

/// The two queries, on the copy. The number of rows of the first (0 or 1) and the rows of the second.
fn query_copy(path: &Path) -> rusqlite::Result<(usize, Vec<Value>)> {
    use rusqlite::types::ValueRef;
    use rusqlite::{Connection, OpenFlags};

    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let users = {
        let mut statement = conn.prepare("SELECT 1 FROM Users LIMIT 1")?;
        let mut rows = statement.query([])?;
        let mut count = 0;
        while rows.next()?.is_some() {
            count += 1;
        }
        count
    };
    let rows = {
        let mut statement = conn.prepare(HIDDEN_QUERY)?;
        let mut rows = statement.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let key = match row.get_ref(0)? {
                ValueRef::Text(text) => Value::String(String::from_utf8_lossy(text).into_owned()),
                _ => Value::Null,
            };
            out.push(json!({ "releaseKey": key }));
        }
        out
    };
    // Dropped here: the connection closes whether the queries worked or not.
    Ok((users, rows))
}

async fn attempt(
    db: &Path,
    before: &[Option<Stats>],
    copy_dir: &mut Option<PathBuf>,
    copy_file: &CopyFileFn,
) -> anyhow::Result<Attempt> {
    let dir = mkdtemp(&std::env::temp_dir().join(COPY_PREFIX)).await?;
    LIVE_COPIES.lock().insert(dir.clone());
    *copy_dir = Some(dir.clone());
    hook_exit();
    copy_file(db.to_path_buf(), dir.join(DB_FILE)).await?;
    for (i, suffix) in SIDE_FILES.iter().enumerate() {
        if before.get(i + 1).is_some_and(Option::is_some) {
            copy_file(
                with_suffix(db, suffix),
                dir.join(format!("{DB_FILE}{suffix}")),
            )
            .await?;
        }
    }
    // Galaxy wrote or checkpointed during the copy: the three files may not belong to one moment, and SQLite
    // would read such a mix without an error. Take the copy again.
    let after = stat_all(db).await;
    if stamp_of(&after) != stamp_of(before) {
        return Ok(Attempt::Changed(after));
    }
    let copy = dir.join(DB_FILE);
    let (users, rows) = crate::main_process::spawn_blocking(move || query_copy(&copy)).await??;
    // Signed out of Galaxy: whose choices these would be is unknown.
    if users == 0 {
        return Ok(Attempt::Answer(None));
    }
    let ids: HiddenIds = Arc::new(hidden_product_ids(&rows));
    *CACHE.lock() = Some(Cache {
        stamp: format!("{}|{}", db.display(), stamp_of(before)),
        ids: ids.clone(),
    });
    Ok(Attempt::Answer(Some(ids)))
}

async fn read_once(db: &Path, logger: &Logger, copy_file: &CopyFileFn) -> Option<HiddenIds> {
    sweep_leftovers().await;
    let mut before = stat_all(db).await;
    if !before
        .first()
        .and_then(Option::as_ref)
        .is_some_and(|s| s.is_file())
    {
        return Some(Arc::new(HashSet::new()));
    }
    {
        let cache = CACHE.lock();
        if let Some(cache) = cache.as_ref() {
            if cache.stamp == format!("{}|{}", db.display(), stamp_of(&before)) {
                return Some(cache.ids.clone());
            }
        }
    }

    for _attempt in 1..=COPY_ATTEMPTS {
        let mut copy_dir: Option<PathBuf> = None;
        let outcome = attempt(db, &before, &mut copy_dir, copy_file).await;
        if let Some(dir) = copy_dir {
            remove_copy(&dir, logger).await;
        }
        match outcome {
            Ok(Attempt::Changed(after)) => before = after,
            Ok(Attempt::Answer(ids)) => return ids,
            Err(err) => {
                logger.warn(format!(
                    "gog: cannot read hidden games from {}: {err}",
                    db.display()
                ));
                return None;
            }
        }
    }
    logger.warn(format!(
        "gog: {} kept changing while it was copied; hidden games not read this time",
        db.display()
    ));
    None
}

/// Every GOG game hidden at either end: in Galaxy or in the user's gog.com library. The account import records the
/// gog.com flag as `extra.gogHidden` on each game it lists; it counts only while the game is still in the account's
/// listing (`owned`), so signing out or a game leaving the account does not keep a stale flag alive.
///
/// `galaxy` `None` (Galaxy's answer unknown): the games already hidden by a store stay hidden, since some of them may
/// be Galaxy's, and only the gog.com flags are applied.
pub fn gog_hidden_ids(galaxy: Option<&HashSet<String>>, games: &[Game]) -> HashSet<String> {
    let mut ids: HashSet<String> = galaxy.cloned().unwrap_or_default();
    for game in games {
        if game.source != SourceId::Gog {
            continue;
        }
        let gog_hidden = game
            .extra
            .as_ref()
            .and_then(|extra| extra.get("gogHidden"))
            .and_then(Value::as_bool)
            == Some(true);
        if game.owned == Some(true) && gog_hidden {
            ids.insert(game.external_id.clone());
        } else if galaxy.is_none() && game.hidden_by_store == Some(true) {
            ids.insert(game.external_id.clone());
        }
    }
    ids
}

/// Forget the cached answer (tests).
pub fn reset_galaxy_hidden_cache() {
    *CACHE.lock() = None;
    SWEPT_LEFTOVERS.store(false, Ordering::SeqCst);
}
