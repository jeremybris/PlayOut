//! The favourites list kept in the Emulation folder (<Emulation>\PlayOut\Favorites\<PC>.json), so favourites outlive
//! PlayOut: the Emulation folder is the user's (Documents\Emulation by default, never in the install or data folder),
//! an uninstall leaves it, and a reinstall that starts without library.json gets its favourites back from it as the
//! games come back (scans, imports). It also rides the two-way Emulation folder sync to paired PCs.
//!
//! One file per PC, written only by that PC, so the sync (which keeps the newer copy of a whole file) never makes one
//! PC's changes overwrite another's. Each file is a set of entries, one per game id: a favourite, or a removal (a
//! favourite turned off, kept with its time for a year so an older "on" in another PC's file does not bring it back).
//! Reading merges every file per game by the newest change (favorites_sync.rs pick_favorite: the same rule as the
//! live favourites exchange with paired PCs). Other PCs' files are read only while Settings › Streaming › Sync
//! favourites is on; this PC's own file always is.
//!
//! Game ids are stable across a reinstall (store id; a ROM's path inside the roms folder). An entry whose id is not
//! in the library is kept and matched again later. Only for the sources whose id can change (a manual game: its exe
//! moved; a ROM: its file moved to another folder) does it fall back to the one game of that source and platform
//! with the same title (a ROM: the same file name); a store game (Steam, Epic, GOG…) is matched by its id alone, so
//! an old favourite never lands on another game of the same name. Entries dated more than a day ahead of this PC's
//! clock are ignored (favorites_sync.rs MAX_FUTURE_MS: a wrong clock must not win forever).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::Game;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::logger::Logger;
use crate::services::library_service::LibraryService;
use crate::streaming::favorites_sync::{
    favorite_at_ms, pick_favorite, FavoriteState, MAX_FUTURE_MS,
};
use crate::streaming::remote_library::title_key;
use crate::util::fs::{rename_retry, RenameRetryOptions};

/// `join('PlayOut', 'Favorites')`: with this platform's separator.
#[cfg(windows)]
pub const FAVORITES_DIR: &str = "PlayOut\\Favorites";
#[cfg(not(windows))]
pub const FAVORITES_DIR: &str = "PlayOut/Favorites";

/// Removals older than this are dropped from this PC's file.
pub const TOMBSTONE_KEEP_MS: i64 = 365 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FavoriteFileEntry {
    pub id: String,
    pub favorite: bool,
    /// When it last changed (ms; 0 = a favourite from before the time was kept).
    pub at: i64,
    pub source: String,
    pub platform_id: String,
    pub title: String,
    /// The store's id (a ROM: its path inside the roms folder).
    pub external_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FavoritesFile {
    /// Always 1.
    pub version: u32,
    pub pc: String,
    pub entries: Vec<FavoriteFileEntry>,
}

/// A string's length as JavaScript counts it (UTF-16 code units): what the entry schema's limits are in.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `z.string().max(max).default('')`: absent is '', anything but a string of at most `max` is invalid.
fn optional_text(item: &serde_json::Map<String, Value>, key: &str, max: usize) -> Option<String> {
    match item.get(key) {
        None => Some(String::new()),
        Some(Value::String(text)) if utf16_len(text) <= max => Some(text.clone()),
        Some(_) => None,
    }
}

/// The entry schema (zod in the original): `None` for an invalid entry. Unknown fields are dropped.
fn parse_entry(item: &Value) -> Option<FavoriteFileEntry> {
    let item = item.as_object()?;
    let id = match item.get("id") {
        Some(Value::String(id)) if (1..=1024).contains(&utf16_len(id)) => id.clone(),
        _ => return None,
    };
    let favorite = item.get("favorite")?.as_bool()?;
    // `z.number().finite().min(0)`.
    // PORT-NOTE: the time is an integer here (ms); a fractional one, which PlayOut never writes, loses its fraction.
    let at = match item.get("at") {
        Some(Value::Number(n)) => n.as_f64().filter(|v| v.is_finite() && *v >= 0.0)? as i64,
        _ => return None,
    };
    Some(FavoriteFileEntry {
        id,
        favorite,
        at,
        source: optional_text(item, "source", 64)?,
        platform_id: optional_text(item, "platformId", 128)?,
        title: optional_text(item, "title", 1024)?,
        external_id: optional_text(item, "externalId", 4096)?,
    })
}

/// The UTF-16 code unit of the `\uXXXX` escape `text` starts with.
fn escaped_unit(text: &str) -> Option<u32> {
    let digits = text.get(..6)?.strip_prefix("\\u")?;
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// JSON text with each escaped half of a surrogate pair standing alone replaced by U+FFFD.
pub(crate) fn without_lone_surrogates(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let take = match escaped_unit(rest) {
            Some(0xD800..=0xDBFF) if matches!(escaped_unit(&rest[6..]), Some(0xDC00..=0xDFFF)) => {
                12
            }
            Some(0xD800..=0xDFFF) => {
                out.push_str("\\ufffd");
                rest = &rest[6..];
                continue;
            }
            Some(_) => 6,
            // Another escape: the backslash and the character after it.
            None => 1 + rest[1..].chars().next().map_or(0, char::len_utf8),
        };
        out.push_str(&rest[..take]);
        rest = &rest[take..];
    }
    out.push_str(rest);
    out
}

/// A file's entries, checked (invalid entries dropped); empty when it is not a favourites file.
pub fn parse_favorites_file(text: &str) -> Vec<FavoriteFileEntry> {
    // PORT-NOTE: JSON.parse takes half a surrogate pair (a title cut in the middle of an emoji, as JSON.stringify
    // writes it); serde_json refuses the whole text, which would lose every favourite in the file. No Rust string can
    // hold one, so it is read as U+FFFD.
    let Ok(raw) = serde_json::from_str::<Value>(text)
        .or_else(|_| serde_json::from_str::<Value>(&without_lone_surrogates(text)))
    else {
        return Vec::new();
    };
    let Some(entries) = raw
        .as_object()
        .and_then(|doc| doc.get("entries"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    entries.iter().filter_map(parse_entry).collect()
}

/// The file name of a PC's file (its computer name, kept to safe characters).
pub fn pc_file_name(pc: &str) -> String {
    // `pc.replace(/[^A-Za-z0-9._-]+/g, '_')`: each run of other characters becomes one '_'.
    let mut safe = String::with_capacity(pc.len());
    let mut in_run = false;
    for c in pc.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            safe.push(c);
            in_run = false;
        } else if !in_run {
            safe.push('_');
            in_run = true;
        }
    }
    let safe = safe.trim_start_matches('.');
    let safe = if safe.is_empty() { "PC" } else { safe };
    // ASCII only by now: 64 characters are 64 bytes.
    let end = safe.len().min(64);
    format!("{}.json", &safe[..end])
}

pub fn favorites_dir(emulation_dir: impl AsRef<Path>) -> PathBuf {
    emulation_dir.as_ref().join("PlayOut").join("Favorites")
}

/// Whether `rel` (a path inside the Emulation folder, either slash) is a favourites file.
pub fn is_favorites_file_path(rel: &str) -> bool {
    const PREFIX: &str = "playout/favorites/";
    let p = rel.replace('\\', "/");
    let p = p.trim_start_matches('/').to_lowercase();
    match p.strip_prefix(PREFIX) {
        Some(rest) => p.ends_with(".json") && !rest.contains('/'),
        None => false,
    }
}

/// Entries without those dated more than MAX_FUTURE_MS ahead of `now_ms` (a PC whose clock ran ahead).
pub fn without_future_entries(
    entries: &[FavoriteFileEntry],
    now_ms: i64,
) -> Vec<FavoriteFileEntry> {
    entries
        .iter()
        .filter(|e| e.at <= now_ms.saturating_add(MAX_FUTURE_MS))
        .cloned()
        .collect()
}

/// A game's favourite time (favorites_sync.rs favorite_at_ms).
fn at_ms(game: &Game) -> i64 {
    favorite_at_ms(game)
}

/// A game's entry as the library has it now.
pub fn entry_of(game: &Game) -> FavoriteFileEntry {
    FavoriteFileEntry {
        id: game.id.clone(),
        favorite: game.favorite,
        at: at_ms(game),
        source: game.source.as_str().to_string(),
        platform_id: game.platform_id.clone(),
        title: game.title.clone(),
        external_id: game.external_id.clone(),
    }
}

/// Whether a game's favourite is worth an entry: a favourite, or one turned on or off at a known time.
fn worth_keeping(game: &Game) -> bool {
    game.favorite || at_ms(game) > 0
}

/// Which of two entries for one game wins: the newer change; equal times: the favourite.
fn newer<'a>(a: &'a FavoriteFileEntry, b: &'a FavoriteFileEntry) -> &'a FavoriteFileEntry {
    if a.at != b.at {
        return if a.at > b.at { a } else { b };
    }
    if b.favorite && !a.favorite {
        b
    } else {
        a
    }
}

/// Every file's entries as one set: per game id, the newest change.
pub fn merge_entries(lists: &[Vec<FavoriteFileEntry>]) -> IndexMap<String, FavoriteFileEntry> {
    let mut out: IndexMap<String, FavoriteFileEntry> = IndexMap::new();
    for list in lists {
        for entry in list {
            let winner = match out.get(&entry.id) {
                Some(had) => newer(had, entry).clone(),
                None => entry.clone(),
            };
            out.insert(entry.id.clone(), winner);
        }
    }
    out
}

/// What [`fallback_key`] reads of a game or of an entry (the original took any object with these four fields).
pub trait FallbackKeySource {
    fn source(&self) -> &str;
    fn platform_id(&self) -> &str;
    fn title(&self) -> &str;
    fn external_id(&self) -> &str;
}

impl FallbackKeySource for Game {
    fn source(&self) -> &str {
        self.source.as_str()
    }
    fn platform_id(&self) -> &str {
        &self.platform_id
    }
    fn title(&self) -> &str {
        &self.title
    }
    fn external_id(&self) -> &str {
        &self.external_id
    }
}

impl FallbackKeySource for FavoriteFileEntry {
    fn source(&self) -> &str {
        &self.source
    }
    fn platform_id(&self) -> &str {
        &self.platform_id
    }
    fn title(&self) -> &str {
        &self.title
    }
    fn external_id(&self) -> &str {
        &self.external_id
    }
}

impl<T: FallbackKeySource + ?Sized> FallbackKeySource for &T {
    fn source(&self) -> &str {
        (**self).source()
    }
    fn platform_id(&self) -> &str {
        (**self).platform_id()
    }
    fn title(&self) -> &str {
        (**self).title()
    }
    fn external_id(&self) -> &str {
        (**self).external_id()
    }
}

/// Node's `path.basename` of a path whose separators are all '/' (on Windows a leading drive, "c:", is no part of
/// the name, as with `path.win32.basename`).
fn basename_of(path: &str) -> &str {
    let mut rest = path;
    if cfg!(windows) {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            rest = &rest[2..];
        }
    }
    let trimmed = rest.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(at) => &trimmed[at + 1..],
        None => trimmed,
    }
}

/// The key an entry is matched by when its id is not in the library; `None` for sources whose ids never change (the
/// stores'): those match by id only.
pub fn fallback_key<E: FallbackKeySource + ?Sized>(e: &E) -> Option<String> {
    if e.source() == "rom" {
        let file = basename_of(&e.external_id().replace('\\', "/")).to_lowercase();
        return if file.is_empty() {
            None
        } else {
            Some(format!("rom|{}|{}", e.platform_id(), file))
        };
    }
    if e.source() != "manual" {
        return None;
    }
    let title = title_key(e.title());
    if title.is_empty() {
        None
    } else {
        Some(format!("manual|{}|{}", e.platform_id(), title))
    }
}

/// One favourite to set in the library (what [`plan_restore`] returns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreChange {
    pub id: String,
    pub favorite: bool,
    pub at: i64,
}

/// Whether the entry's change wins over the library's (pick_favorite says 'theirs').
fn entry_wins(game: &Game, entry: &FavoriteFileEntry) -> bool {
    let mine = FavoriteState {
        favorite: game.favorite,
        at: at_ms(game),
    };
    let theirs = FavoriteState {
        favorite: entry.favorite,
        at: entry.at,
    };
    pick_favorite(&mine, &theirs, false).as_str() == "theirs"
}

/// The favourites to set in the library from the merged entries: for each game, its entry (by id), else the newest of
/// the entries that fall back to it (it being the one game matching their key, with no entry of its own), set when
/// that entry's change wins over the library's (pick_favorite).
pub fn plan_restore(
    games: &[Game],
    entries: &IndexMap<String, FavoriteFileEntry>,
) -> Vec<RestoreChange> {
    let by_id: HashMap<&str, &Game> = games.iter().map(|g| (g.id.as_str(), g)).collect();
    let mut by_key: HashMap<String, Vec<&Game>> = HashMap::new();
    for g in games {
        if entries.contains_key(&g.id) {
            continue;
        }
        let Some(key) = fallback_key(g) else { continue };
        by_key.entry(key).or_default().push(g);
    }
    // One entry per game: its own, or the newest of those falling back to it (never the map's order).
    let mut chosen: IndexMap<&str, (&Game, &FavoriteFileEntry)> = IndexMap::new();
    for entry in entries.values() {
        let game: &Game = match by_id.get(entry.id.as_str()).copied() {
            Some(game) => game,
            None => {
                let candidates = fallback_key(entry).and_then(|key| by_key.get(&key));
                match candidates {
                    Some(list) if list.len() == 1 => list[0],
                    _ => continue,
                }
            }
        };
        let had: Option<&FavoriteFileEntry> = chosen.get(game.id.as_str()).map(|&(_, had)| had);
        let picked: &FavoriteFileEntry = match had {
            Some(had) => newer(had, entry),
            None => entry,
        };
        chosen.insert(game.id.as_str(), (game, picked));
    }
    let mut out = Vec::new();
    for (game, entry) in chosen.values() {
        if !entry_wins(game, entry) {
            continue;
        }
        out.push(RestoreChange {
            id: game.id.clone(),
            favorite: entry.favorite,
            at: entry.at,
        });
    }
    out
}

/// This PC's file from the library and the file as it was: every game with a favourite (or a known change) as the
/// library has it, plus the earlier entries of games the library does not have now (they come back with the game),
/// removals older than TOMBSTONE_KEEP_MS dropped. Sorted by id, so an unchanged list writes the same text.
pub fn build_own_entries(
    games: &[Game],
    previous: &[FavoriteFileEntry],
    now_ms: i64,
) -> Vec<FavoriteFileEntry> {
    let mut out: IndexMap<String, FavoriteFileEntry> = IndexMap::new();
    for e in previous {
        out.insert(e.id.clone(), e.clone());
    }
    for g in games {
        if worth_keeping(g) {
            out.insert(g.id.clone(), entry_of(g));
        }
    }
    let mut list: Vec<FavoriteFileEntry> = out
        .into_values()
        .filter(|e| e.favorite || e.at == 0 || now_ms.saturating_sub(e.at) < TOMBSTONE_KEEP_MS)
        .collect();
    // JavaScript's `<` on strings: by UTF-16 code units (the order the file has always been written in).
    list.sort_by(|a, b| a.id.encode_utf16().cmp(b.id.encode_utf16()));
    list
}

/// Writes `text` to `file` through one fixed sibling (`<file>.playout-new`, left out of the Emulation sync).
pub async fn write_file_atomic(file: impl AsRef<Path>, text: &str) -> anyhow::Result<()> {
    let file = file.as_ref();
    let mut tmp = file.as_os_str().to_os_string();
    tmp.push(".playout-new");
    let tmp = PathBuf::from(tmp);
    tokio::fs::write(&tmp, text.as_bytes())
        .await
        .with_context(|| format!("writing {}", tmp.display()))?;
    rename_retry(&tmp, file, RenameRetryOptions::default())
        .await
        .with_context(|| format!("renaming {} to {}", tmp.display(), file.display()))?;
    Ok(())
}

/// What the backup uses of the library (TS: an object with `games` and `setSyncedFavorite`); LibraryService is one.
pub trait FavoritesLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn set_synced_favorite(&self, id: &str, favorite: bool, at_ms: i64) -> bool;
}

impl FavoritesLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn set_synced_favorite(&self, id: &str, favorite: bool, at_ms: i64) -> bool {
        LibraryService::set_synced_favorite(self, id, favorite, at_ms)
    }
}

pub struct FavoritesBackupDeps {
    pub library: Arc<dyn FavoritesLibrary>,
    /// The Emulation folder in use.
    pub emulation_dir: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    /// This PC's name (its file's name).
    pub pc: String,
    /// Read the other PCs' files too (Settings › Streaming › Sync favourites).
    pub read_others: Arc<dyn Fn() -> bool + Send + Sync>,
    pub log: Logger,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Wait after a library change before writing (ms).
    pub debounce_ms: Option<u64>,
    /// Nothing is read or written meanwhile (the Emulation folder is being moved); tried again later.
    pub paused: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// What this PC's file was last written as.
struct LastWritten {
    file: PathBuf,
    text: String,
}

/// The debounce timer (`setTimeout` in the original). A newer `schedule` or a clear makes an older wait stale: it
/// then ends without doing anything, which is what `clearTimeout` did.
#[derive(Default)]
struct Timer {
    generation: u64,
    armed: bool,
}

/// The two lists a read of the favourites folder gives.
struct FilesRead {
    own: Vec<FavoriteFileEntry>,
    others: Vec<Vec<FavoriteFileEntry>>,
}

struct Inner {
    deps: FavoritesBackupDeps,
    debounce_ms: u64,
    /// This PC's file name.
    own: String,
    last_written: Mutex<Option<LastWritten>>,
    timer: Mutex<Timer>,
    restore_wanted: AtomicBool,
    /// One read or write at a time, in the order asked for (the original's promise chain).
    serial: tokio::sync::Mutex<()>,
    disposed: AtomicBool,
    /// The runtime the backup was made on, for changes noted from a thread that has none.
    runtime: Option<tokio::runtime::Handle>,
}

/// The names in a folder, in the order Node's `readdir` gives them (sorted by bytes, but on Windows as the file
/// system lists them).
async fn list_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut items = tokio::fs::read_dir(dir).await?;
    let mut names = Vec::new();
    while let Some(item) = items.next_entry().await? {
        names.push(item.file_name().to_string_lossy().into_owned());
    }
    if !cfg!(windows) {
        names.sort();
    }
    Ok(names)
}

impl Inner {
    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => chrono::Utc::now().timestamp_millis(),
        }
    }

    async fn read_files(&self, dir: &Path) -> FilesRead {
        let mut mine: Vec<FavoriteFileEntry> = Vec::new();
        let mut others: Vec<Vec<FavoriteFileEntry>> = Vec::new();
        let own_lower = self.own.to_lowercase();
        // A folder that cannot be listed (to its end) is an empty one.
        let names = list_names(dir).await.unwrap_or_default();
        for name in names {
            let lower = name.to_lowercase();
            if !lower.ends_with(".json") {
                continue;
            }
            // A file that cannot be read is skipped. Text as Node decodes it: invalid UTF-8 never fails.
            let Ok(bytes) = tokio::fs::read(dir.join(&name)).await else {
                continue;
            };
            let entries = parse_favorites_file(&String::from_utf8_lossy(&bytes));
            if lower == own_lower {
                mine = entries;
            } else {
                others.push(entries);
            }
        }
        FilesRead { own: mine, others }
    }

    async fn restore(&self) -> anyhow::Result<usize> {
        let dir = favorites_dir((self.deps.emulation_dir)());
        let files = self.read_files(&dir).await;
        let mut lists: Vec<Vec<FavoriteFileEntry>> = vec![files.own];
        if (self.deps.read_others)() {
            lists.extend(files.others);
        }
        let lists: Vec<Vec<FavoriteFileEntry>> = lists
            .iter()
            .map(|list| without_future_entries(list, self.now()))
            .collect();
        let changes = plan_restore(&self.deps.library.games(), &merge_entries(&lists));
        for c in &changes {
            self.deps
                .library
                .set_synced_favorite(&c.id, c.favorite, c.at);
        }
        if !changes.is_empty() {
            self.deps.log.info(format!(
                "favourites: {} restored from {}",
                changes.len(),
                dir.display()
            ));
        }
        Ok(changes.len())
    }

    async fn write(&self) -> anyhow::Result<()> {
        let dir = favorites_dir((self.deps.emulation_dir)());
        let file = dir.join(&self.own);
        let existing: Option<String> = tokio::fs::read(&file)
            .await
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        let previous = match &existing {
            Some(text) => parse_favorites_file(text),
            None => Vec::new(),
        };
        let entries = build_own_entries(&self.deps.library.games(), &previous, self.now());
        let nothing = entries.is_empty() && previous.is_empty();
        let doc = FavoritesFile {
            version: 1,
            pc: self.deps.pc.clone(),
            entries,
        };
        let text = format!("{}\n", stringify_indent_1(&doc)?);
        {
            let last = self.last_written.lock();
            if last
                .as_ref()
                .is_some_and(|last| last.file == file && last.text == text)
            {
                return Ok(());
            }
        }
        // Nothing to keep and no file yet: no empty file.
        if nothing {
            return Ok(());
        }
        if existing.as_deref() != Some(text.as_str()) {
            tokio::fs::create_dir_all(&dir)
                .await
                .with_context(|| format!("creating {}", dir.display()))?;
            write_file_atomic(&file, &text).await?;
        }
        *self.last_written.lock() = Some(LastWritten { file, text });
        Ok(())
    }

    /// `clearTimeout(timer); timer = null`.
    fn clear_timer(&self) {
        let mut timer = self.timer.lock();
        timer.armed = false;
        timer.generation = timer.generation.wrapping_add(1);
    }

    fn schedule(self: &Arc<Self>) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let Some(runtime) = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone())
        else {
            self.deps
                .log
                .warn("favourites file could not be written: no runtime to wait on");
            return;
        };
        let mine = {
            let mut timer = self.timer.lock();
            timer.generation = timer.generation.wrapping_add(1);
            timer.armed = true;
            timer.generation
        };
        let inner = Arc::clone(self);
        let wait = Duration::from_millis(self.debounce_ms);
        // Detached: nothing waits on it (the original's `timer.unref()`).
        runtime.spawn(async move {
            tokio::time::sleep(wait).await;
            {
                let mut timer = inner.timer.lock();
                if !timer.armed || timer.generation != mine {
                    return;
                }
                timer.armed = false;
            }
            let again = inner.restore_wanted.swap(false, Ordering::SeqCst);
            if let Err(err) = crate::main_process::caught(inner.run(again)).await {
                inner
                    .deps
                    .log
                    .warn_with("favourites file could not be written", format!("{err:#}"));
            }
        });
    }

    /// Boxed: `run` schedules a wait that calls `run` again.
    fn run(self: &Arc<Self>, with_restore: bool) -> BoxFuture<'static, anyhow::Result<usize>> {
        let inner = Arc::clone(self);
        async move {
            let _serial = inner.serial.lock().await;
            if inner.deps.paused.as_ref().is_some_and(|paused| paused()) {
                // The Emulation folder is moving: tried again once it stands at its new place.
                if with_restore {
                    inner.restore_wanted.store(true, Ordering::SeqCst);
                }
                inner.schedule();
                return Ok(0);
            }
            let mut restored = 0;
            if with_restore {
                restored = inner.restore().await?;
            }
            inner.write().await?;
            Ok(restored)
        }
        .boxed()
    }
}

/// `JSON.stringify(doc, null, 1)`.
fn stringify_indent_1<T: Serialize>(doc: &T) -> anyhow::Result<String> {
    let mut buffer = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, formatter);
    doc.serialize(&mut serializer)?;
    Ok(String::from_utf8(buffer)?)
}

pub struct FavoritesBackup {
    inner: Arc<Inner>,
}

impl FavoritesBackup {
    /// Restores from the files, then writes this PC's file.
    pub async fn start(&self) {
        if let Err(err) = self.inner.run(true).await {
            self.inner.deps.log.warn_with(
                "favourites file could not be read or written",
                format!("{err:#}"),
            );
        }
    }

    /// The library changed (any favourite change, games added): written soon; `restore` also re-reads the files.
    pub fn note_library_changed(&self, restore: bool) {
        if self.inner.disposed.load(Ordering::SeqCst) {
            return;
        }
        if restore {
            self.inner.restore_wanted.store(true, Ordering::SeqCst);
        }
        self.inner.schedule();
    }

    /// Restore from the files now (games came back), then write. Resolves when done.
    pub async fn restore_now(&self) -> anyhow::Result<usize> {
        self.inner.run(true).await
    }

    /// Write this PC's file now.
    ///
    /// PORT-NOTE: never an error, as in the original (a failure is logged); a `Result` because the shutdown chain in
    /// main_process.rs runs it with `?` among steps that can fail.
    pub async fn flush(&self) -> anyhow::Result<()> {
        self.inner.clear_timer();
        let restore = self.inner.restore_wanted.load(Ordering::SeqCst);
        if let Err(err) = self.inner.run(restore).await {
            self.inner
                .deps
                .log
                .warn_with("favourites file could not be written", format!("{err:#}"));
        }
        self.inner.restore_wanted.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn dispose(&self) {
        self.inner.disposed.store(true, Ordering::SeqCst);
        self.inner.clear_timer();
    }
}

pub fn create_favorites_backup(deps: FavoritesBackupDeps) -> FavoritesBackup {
    let debounce_ms = deps.debounce_ms.unwrap_or(1500);
    let own = pc_file_name(&deps.pc);
    FavoritesBackup {
        inner: Arc::new(Inner {
            deps,
            debounce_ms,
            own,
            last_written: Mutex::new(None),
            timer: Mutex::new(Timer::default()),
            restore_wanted: AtomicBool::new(false),
            serial: tokio::sync::Mutex::new(()),
            disposed: AtomicBool::new(false),
            runtime: tokio::runtime::Handle::try_current().ok(),
        }),
    }
}
