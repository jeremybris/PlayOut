//! The library: games, platforms and scan states, in library.json (port of `src/main/store/library-store.ts`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::api::Unsubscribe;
use playout_shared::convert::without_xiso_suffix;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    Game, GameMedia, GameMetadata, GameMetadataStatus, Platform, PlatformKind, SourceId,
    StoreSourceId,
};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Map, Value};
use tracing::{error, warn};

use super::bounded::FlushableStore;
use super::json_store::{JsonStore, JsonStoreOptions};
use super::kept_parts::KeptRecords;
use crate::emulation::rom_scanner::stale_game_folder_size;
use crate::util::text::{clean_rom_title, sort_title};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SourceState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scan_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What `set_source_state` lays over a source's state: a field left `None` stays as it is, `Some(None)` clears it
/// and `Some(Some(..))` sets it.
///
/// PORT-NOTE: TS passed a SourceState and spread it over the old one, where a key given as `undefined` (the scans'
/// `{ lastScanAt, error: undefined }` after a good scan) cleared the field and a key left out (`{ error }` after a
/// failed one) kept it. A plain `Option` cannot tell those two apart, so the patch says which it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourceStatePatch {
    pub last_scan_at: Option<Option<String>>,
    pub error: Option<Option<String>>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryFile {
    /// Always 1.
    pub version: u32,
    pub games: IndexMap<String, Game>,
    pub platforms: IndexMap<String, Platform>,
    pub sources: IndexMap<String, SourceState>,
    /// What the file holds that the records above cannot (kept_parts.rs): written back with them.
    #[serde(skip)]
    kept_games: KeptRecords,
    #[serde(skip)]
    kept_platforms: KeptRecords,
    #[serde(skip)]
    kept_sources: KeptRecords,
}

impl Serialize for LibraryFile {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut file = serializer.serialize_struct("LibraryFile", 4)?;
        file.serialize_field("version", &self.version)?;
        file.serialize_field("games", &self.kept_games.with(&self.games))?;
        file.serialize_field("platforms", &self.kept_platforms.with(&self.platforms))?;
        file.serialize_field("sources", &self.kept_sources.with(&self.sources))?;
        file.end()
    }
}

impl LibraryFile {
    /// A ROM game's record moved to another id (a converted ROM): what the file held of it that the record cannot
    /// goes along, but for the old file's size.
    pub(crate) fn keep_for_moved_game(&mut self, from_id: &str, to_id: &str) {
        self.kept_games.move_to(from_id, to_id);
        self.kept_games.forget_field(to_id, "installSize");
    }
}

/// The records of a game that keep the fields they do not know themselves (`unknown` in shared types/games.rs).
const OPEN_GAME_RECORDS: &[&[&str]] = &[
    &["metadata"],
    &["media"],
    &["user"],
    &["user", "launch"],
    &["user", "performance"],
];

/// The Xbox app's platform used to have the id 'xbox', which is also ES-DE's id for the emulated original Xbox: the
/// two shared one platform row, so emulated Xbox games were taken for store games (no Filters > Platform entry, the
/// old Xbox tab turned into a store filter). The store's games move to its own platform id; the 'xbox' row, when it
/// is the store's, goes (the ROM scan registers the emulated system's row again).
pub fn migrate_xbox_store_platform(
    games: &mut IndexMap<String, Game>,
    platforms: &mut IndexMap<String, Platform>,
) {
    let Some(store_platform) = STORE_PLATFORMS.get(&StoreSourceId::Xbox) else {
        return;
    };
    let store_id = store_platform.id.clone();
    let mut store_games = false;
    for game in games.values_mut() {
        if game.source == SourceId::Xbox && game.platform_id == "xbox" {
            game.platform_id = store_id.clone();
        }
        if game.source == SourceId::Xbox {
            store_games = true;
        }
    }
    if platforms
        .get("xbox")
        .is_some_and(|platform| platform.kind == PlatformKind::Store)
    {
        platforms.shift_remove("xbox");
    }
    if store_games && !platforms.contains_key(&store_id) {
        platforms.insert(store_id, store_platform.clone());
    }
}

/// Node's `path` separators: both slashes on Windows, the forward one elsewhere.
fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// The length of a path's root: `/`, and on Windows a drive (`C:`) with the separator after it.
fn root_len(path: &str) -> usize {
    let bytes = path.as_bytes();
    if cfg!(windows) && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return if bytes.len() > 2 && is_sep(bytes[2] as char) {
            3
        } else {
            2
        };
    }
    usize::from(path.starts_with(is_sep))
}

/// Node's `path.basename(path)`.
fn basename(path: &str) -> &str {
    let rest = &path[root_len(path)..];
    let rest = rest.trim_end_matches(is_sep);
    match rest.rfind(is_sep) {
        Some(index) => &rest[index + 1..],
        None => rest,
    }
}

/// Node's `path.dirname(path)`.
fn dirname(path: &str) -> &str {
    let root = root_len(path);
    let rest = path[root..].trim_end_matches(is_sep);
    match rest.rfind(is_sep) {
        Some(index) => {
            let dir = rest[..index].trim_end_matches(is_sep);
            &path[..root + dir.len()]
        }
        None if root > 0 => &path[..root],
        None => ".",
    }
}

/// JS white space, what `String.prototype.trim` strips.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

/// Before PlayOut 0.1.63 every .bin in a dumped PS4 game folder was a game: the folder's eboot.bin was titled
/// "eboot" (and scraped under that name), its other .bin files were games of their own. The eboot.bin record keeps
/// its id (the scan still lists that file), so its play time, sessions and favourite stay; here it takes the
/// folder's title, and metadata or art fetched for "eboot" is dropped and fetched again under the real title. The
/// other .bin records go with the next ROM scan (or stay greyed when they carry user history).
pub fn migrate_ps4_eboot_titles(games: &mut IndexMap<String, Game>) {
    for game in games.values_mut() {
        if game.source != SourceId::Rom || game.platform_id != "ps4" {
            continue;
        }
        let Some(rom_path) = game.rom_path.as_deref().filter(|path| !path.is_empty()) else {
            continue;
        };
        if basename(rom_path).to_lowercase() != "eboot.bin" {
            continue;
        }
        if js_trim(&game.title).to_lowercase() != "eboot" {
            continue;
        }
        let title = clean_rom_title(basename(dirname(rom_path)), Some(false)).title;
        game.sort_title = sort_title(&title);
        game.title = title;
        if game.metadata_status != GameMetadataStatus::None {
            game.metadata = GameMetadata::default();
            game.media = GameMedia::default();
            // 'pending' is resumed by the metadata service at startup (or reset to 'none' with auto-scrape off).
            game.metadata_status = GameMetadataStatus::Pending;
        }
    }
}

/// A trimmed Xbox image ("Halo (USA).xiso.iso", what Trim Games and Convert make of "Halo (USA).iso") was titled
/// "Halo.xiso": its file name less only the last extension. The ".xiso" goes (the scan now leaves it out too), so
/// the game is "Halo" again for recompilation matching (rematched at start), copies and search. Metadata and art
/// stay: a converted game carried them over from the full dump, scraped under its real name. A game whose lookup
/// found nothing (failed, or done with nothing found) is looked up again under the real title. The user's title is
/// theirs: untouched.
pub fn migrate_xiso_titles(games: &mut IndexMap<String, Game>) {
    let filled = |text: &Option<String>| text.as_deref().is_some_and(|text| !text.is_empty());
    for game in games.values_mut() {
        if game.source != SourceId::Rom {
            continue;
        }
        let trimmed = js_trim(&game.title);
        let title = js_trim(&without_xiso_suffix(trimmed)).to_string();
        if title == trimmed {
            continue;
        }
        game.sort_title = sort_title(&title);
        game.title = title;
        let found = filled(&game.metadata.description)
            || filled(&game.metadata.short_description)
            || filled(&game.media.cover)
            || filled(&game.media.hero);
        if game.metadata_status == GameMetadataStatus::Failed
            || (game.metadata_status == GameMetadataStatus::Done && !found)
        {
            // 'pending' is resumed by the metadata service at startup (or reset to 'none' with auto-scrape off).
            game.metadata_status = GameMetadataStatus::Pending;
        }
    }
}

/// Before PlayOut measured a dumped PS4 game's whole folder, its size was that of its eboot.bin (a few MB):
/// dropped, so the game page and the Library show no size until the install-size pass measures the folder.
pub fn drop_stale_game_folder_sizes(games: &mut IndexMap<String, Game>) {
    for game in games.values_mut() {
        if stale_game_folder_size(game) {
            game.install_size = None;
        }
    }
}

fn empty_library() -> LibraryFile {
    LibraryFile {
        version: 1,
        games: IndexMap::new(),
        platforms: IndexMap::new(),
        sources: IndexMap::new(),
        kept_games: KeptRecords::default(),
        kept_platforms: KeptRecords::default(),
        kept_sources: KeptRecords::default(),
    }
}

/// `r.<key>` when it is an object, else an empty one.
fn take_object(fields: &mut Map<String, Value>, key: &str) -> Map<String, Value> {
    match fields.remove(key) {
        Some(Value::Object(object)) => object,
        _ => Map::new(),
    }
}

/// The entries of a saved record as T. `dropped` counts the entries that are no T (null entries, which TS skipped
/// over, are left out without counting).
///
/// PORT-NOTE: TS kept every entry as it was, unchecked. A typed store cannot hold an entry that is no T: it is left
/// out and logged, `kept` writes it back with the next save, and the file is backed up first (LibraryStore::load).
fn read_record<T: serde::de::DeserializeOwned + Serialize>(
    what: &str,
    raw: Map<String, Value>,
    kept: &mut KeptRecords,
    dropped: &AtomicUsize,
) -> IndexMap<String, T> {
    let mut out = IndexMap::with_capacity(raw.len());
    for (key, value) in raw {
        if value.is_null() {
            continue;
        }
        match T::deserialize(&value) {
            Ok(entry) => {
                kept.note(&key, &value, &entry, &[]);
                out.insert(key, entry);
            }
            Err(err) => {
                dropped.fetch_add(1, Ordering::Relaxed);
                error!(target: "store", "library.json: {what} {key} cannot be read and is left out: {err}");
                kept.keep_unread(key, value);
            }
        }
    }
    out
}

/// The fields every Game has, with neutral values: what a saved record that lacks some of them is laid over.
fn blank_game(key: &str, raw: &Map<String, Value>) -> Value {
    let text = |name: &str| {
        raw.get(name)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let id = text("id").unwrap_or(key);
    // `${source}:${externalId}`
    let (source, external_id) = id.split_once(':').unwrap_or(("", id));
    let source = source.parse::<SourceId>().unwrap_or(SourceId::Manual);
    let title = text("title").unwrap_or(id);
    json!({
        "id": id,
        "source": source.as_str(),
        "externalId": external_id,
        "platformId": "",
        "title": title,
        "sortTitle": sort_title(title),
        "installed": false,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "1970-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    })
}

/// Set (or, with None, remove) the value at `path` in `target`; returns what was there.
fn set_at(target: &mut Value, path: &[&str], value: Option<Value>) -> Option<Value> {
    let (name, parents) = path.split_last()?;
    let mut fields = target.as_object_mut()?;
    for parent in parents {
        fields = fields.get_mut(*parent)?.as_object_mut()?;
    }
    match value {
        Some(value) => fields.insert((*name).to_string(), value),
        None => fields.shift_remove(*name),
    }
}

/// Put a saved value into `game` (which reads as a Game before and after). A number that must be whole is rounded;
/// one that still does not fit is left out and named in `lost`: a record field by field, a list entry by entry, so
/// one value this version does not know (a newer PlayOut's) costs nothing around it.
fn put_saved(game: &mut Value, path: &[&str], value: &Value, lost: &mut Vec<String>) {
    // Nothing saved: the neutral value stays.
    if value.is_null() {
        return;
    }
    let previous = set_at(game, path, Some(value.clone()));
    if Game::deserialize(&*game).is_ok() {
        return;
    }
    if let Some(number) = value.as_f64().filter(|_| value.is_f64()) {
        set_at(game, path, Some(Value::from(number.round() as i64)));
        if Game::deserialize(&*game).is_ok() {
            return;
        }
    }
    match value {
        Value::Object(fields) => {
            set_at(game, path, Some(json!({})));
            if Game::deserialize(&*game).is_ok() {
                for (name, field) in fields {
                    let mut inner = path.to_vec();
                    inner.push(name.as_str());
                    put_saved(game, &inner, field, lost);
                }
                return;
            }
        }
        Value::Array(entries) => {
            let mut readable = Vec::with_capacity(entries.len());
            for entry in entries {
                set_at(game, path, Some(json!([entry])));
                if Game::deserialize(&*game).is_ok() {
                    readable.push(entry.clone());
                }
            }
            if !readable.is_empty() {
                set_at(game, path, Some(Value::Array(readable)));
                if Game::deserialize(&*game).is_ok() {
                    lost.push(path.join("."));
                    return;
                }
            }
        }
        _ => {}
    }
    set_at(game, path, previous);
    lost.push(path.join("."));
}

/// A saved game that does not read as a Game as it is: its fields that do, over neutral values, and the names of
/// those that do not. None when it is no record at all.
fn mend_game(key: &str, raw: &Value) -> Option<(Game, Vec<String>)> {
    let fields = raw.as_object()?;
    let mut game = blank_game(key, fields);
    let mut lost = Vec::new();
    for (name, value) in fields {
        put_saved(&mut game, &[name.as_str()], value, &mut lost);
    }
    Game::deserialize(&game).ok().map(|game| (game, lost))
}

/// The saved games. `dropped` counts the ones of which something had to be left out.
///
/// PORT-NOTE: TS kept a record that lacks a field, or holds one of another shape, as it was; losing the whole game
/// here (its play time, favourite and edits) over one field would be a change for the worse, so the rest of it is
/// kept (mend_game), and `kept` writes back what was left out.
fn read_games(
    raw: Map<String, Value>,
    kept: &mut KeptRecords,
    dropped: &AtomicUsize,
) -> IndexMap<String, Game> {
    let mut out = IndexMap::with_capacity(raw.len());
    for (key, value) in raw {
        if value.is_null() {
            continue;
        }
        let err = match Game::deserialize(&value) {
            Ok(game) => {
                kept.note(&key, &value, &game, OPEN_GAME_RECORDS);
                out.insert(key, game);
                continue;
            }
            Err(err) => err,
        };
        match mend_game(&key, &value) {
            Some((game, lost)) => {
                if !lost.is_empty() {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    error!(
                        target: "store",
                        "library.json: game {key}: {} cannot be read and is left out: {err}",
                        lost.join(", ")
                    );
                }
                kept.note(&key, &value, &game, OPEN_GAME_RECORDS);
                out.insert(key, game);
            }
            None => {
                dropped.fetch_add(1, Ordering::Relaxed);
                error!(target: "store", "library.json: game {key} cannot be read and is left out: {err}");
                kept.keep_unread(key, value);
            }
        }
    }
    out
}

fn normalize(raw: Value, dropped: &AtomicUsize) -> Option<LibraryFile> {
    // `typeof r !== 'object'`: an array passes, and reads as an empty library.
    let mut fields = match raw {
        Value::Object(fields) => fields,
        Value::Array(_) => Map::new(),
        _ => return None,
    };
    let mut games = take_object(&mut fields, "games");
    // MobyGames scores, IGDB ratings and Backloggd ratings were replaced by `reviewScore` (Steam, then IGDB), and
    // Nucleus Co-op was removed (its handler match `metadata.coop` and Co-Op setup `user.coop`): theirs go with
    // the next save, so they never reach a streaming client either.
    for game in games.values_mut() {
        if let Some(Value::Object(metadata)) = game.get_mut("metadata") {
            metadata.shift_remove("moby");
            metadata.shift_remove("igdbRating");
            metadata.shift_remove("backloggdRating");
            metadata.shift_remove("coop");
        }
        if let Some(Value::Object(user)) = game.get_mut("user") {
            user.shift_remove("coop");
        }
    }
    let mut file = empty_library();
    let mut games: IndexMap<String, Game> = read_games(games, &mut file.kept_games, dropped);
    let mut platforms: IndexMap<String, Platform> = read_record(
        "platform",
        take_object(&mut fields, "platforms"),
        &mut file.kept_platforms,
        dropped,
    );
    migrate_xbox_store_platform(&mut games, &mut platforms);
    // The store's 'xbox' row went: what is kept of it is not the emulated system's, whose row takes that id.
    file.kept_platforms.forget_missing(&platforms);
    let metadata_before: Vec<(String, GameMetadata)> = file
        .kept_games
        .keys()
        .filter_map(|key| Some((key.clone(), games.get(key)?.metadata.clone())))
        .collect();
    migrate_ps4_eboot_titles(&mut games);
    // Metadata fetched for "eboot" went, so what is kept of it goes too.
    for (key, before) in metadata_before {
        if games.get(&key).is_some_and(|game| game.metadata != before) {
            file.kept_games.forget_field(&key, "metadata");
            file.kept_games.forget_field(&key, "media");
        }
    }
    migrate_xiso_titles(&mut games);
    drop_stale_game_folder_sizes(&mut games);
    file.games = games;
    file.platforms = platforms;
    file.sources = read_record(
        "source",
        take_object(&mut fields, "sources"),
        &mut file.kept_sources,
        dropped,
    );
    Some(file)
}

pub struct LibraryStore {
    store: JsonStore<LibraryFile>,
    /// How many entries of the file the last load had to leave out (see read_record and read_games).
    dropped: Arc<AtomicUsize>,
}

impl LibraryStore {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        let dropped = Arc::new(AtomicUsize::new(0));
        let counter = dropped.clone();
        LibraryStore {
            store: JsonStore::new(
                JsonStoreOptions::new(file, empty_library)
                    .normalize(move |raw| {
                        counter.store(0, Ordering::Relaxed);
                        normalize(raw, &counter)
                    })
                    .debounce_ms(400)
                    // The cover lane sets media every 250 ms for minutes: still persist every few seconds (a
                    // kill or a crash then loses a few seconds of landed covers, not the whole run).
                    .max_wait_ms(3000)
                    // 55 MB on a big library, read only by PlayOut: no indentation (11 MB less to build and
                    // write on each save).
                    .compact(true),
            ),
            dropped,
        }
    }

    pub async fn load(&self) -> anyhow::Result<LibraryFile> {
        let file = self.store.load().await?;
        // What could not be read is written back as it was, but this version works without it: keep the file as it
        // was beside it too (`.bak`), as for a corrupt one. Once: a value only a newer PlayOut knows stays in the
        // file, and every start would add another copy.
        if self.dropped.swap(0, Ordering::Relaxed) > 0 && !self.store.has_backup().await {
            if let Err(err) = self.store.back_up_file().await {
                warn!(target: "store", "Could not back up {}: {err:#}", self.store.file().display());
            }
        }
        Ok(file)
    }

    pub fn games(&self) -> Vec<Game> {
        self.store.read(|d| d.games.values().cloned().collect())
    }

    pub fn get_game(&self, id: &str) -> Option<Game> {
        self.store.read(|d| d.games.get(id).cloned())
    }

    /// Look at the library without copying it (port helper: `games()` copies every game). `f` must not call back
    /// into this store.
    pub fn read<R>(&self, f: impl FnOnce(&LibraryFile) -> R) -> R {
        self.store.read(f)
    }

    pub fn upsert(&self, game: Game) -> Game {
        self.store.mutate(|d| {
            d.games.insert(game.id.clone(), game.clone());
        });
        game
    }

    /// Apply a mutation to one game; returns the game or None when it does not exist.
    pub fn patch(&self, id: &str, mutate: impl FnOnce(&mut Game)) -> Option<Game> {
        // No write is scheduled (and no listener told) for a game that is not there.
        if !self.store.read(|d| d.games.contains_key(id)) {
            return None;
        }
        self.store.mutate(|d| {
            let game = d.games.get_mut(id)?;
            mutate(game);
            Some(game.clone())
        })
    }

    pub fn remove(&self, id: &str) -> bool {
        let exists = self.store.read(|d| d.games.contains_key(id));
        if exists {
            self.store.mutate(|d| {
                d.games.shift_remove(id);
                d.kept_games.forget(id);
            });
        }
        exists
    }

    pub fn platforms(&self) -> Vec<Platform> {
        self.store.read(|d| d.platforms.values().cloned().collect())
    }

    pub fn set_platform(&self, platform: Platform) {
        self.store.mutate(|d| {
            d.kept_platforms.forget(&platform.id);
            d.platforms.insert(platform.id.clone(), platform);
        });
    }

    pub fn source_state(&self, id: &str) -> SourceState {
        self.store
            .read(|d| d.sources.get(id).cloned().unwrap_or_default())
    }

    pub fn set_source_state(&self, id: &str, state: SourceStatePatch) {
        self.store.mutate(|d| {
            let current = d.sources.entry(id.to_string()).or_default();
            if let Some(last_scan_at) = state.last_scan_at {
                current.last_scan_at = last_scan_at;
            }
            if let Some(error) = state.error {
                current.error = error;
            }
        });
    }

    /// Bulk mutation with a single write.
    pub fn transaction<R>(&self, mutate: impl FnOnce(&mut LibraryFile) -> R) -> R {
        self.store.mutate(|d| {
            let result = mutate(d);
            d.kept_games.forget_missing(&d.games);
            d.kept_platforms.forget_missing(&d.platforms);
            result
        })
    }

    pub fn on_change(&self, listener: impl Fn() + Send + Sync + 'static) -> Unsubscribe {
        self.store.on_change(move |_| listener())
    }

    /// `flush()` that tells whether the write reached the disk (false = it failed); never fails.
    pub async fn try_flush(&self) -> bool {
        self.store.try_flush().await
    }

    pub async fn flush(&self) {
        self.store.flush().await
    }
}

#[async_trait]
impl FlushableStore for LibraryStore {
    async fn try_flush(&self) -> bool {
        LibraryStore::try_flush(self).await
    }
}
