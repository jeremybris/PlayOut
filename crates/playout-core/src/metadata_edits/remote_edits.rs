//! Port of `src/main/metadata-edits/remote-edits.ts`.
//!
//! The user's metadata edits of host-only games (a paired host's `remote:` games, which have no record on this PC):
//! userData/remote-metadata-edits.json. LibraryService lays them over the host's metadata (viewRemote) the way a
//! local game's own edit is laid over its scraped metadata: host < cloud < this edit.
//!
//! An edit is stored under a stable identity, the game's cloud key (game_metadata_key: the same for this game on
//! every host and for this PC's own copy after a download), else `host-game:<the host's id of it>` (no host id in
//! it: a re-paired host keeps its games' edits). The host's ids of the game are kept with it, so a download that
//! comes back under another key still finds it (adopt).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};
use indexmap::{IndexMap, IndexSet};
use parking_lot::{Mutex, ReentrantMutex};
use playout_shared::api::Unsubscribe;
use playout_shared::metadata_cloud::same_metadata_value;
use playout_shared::metadata_edit::{
    game_metadata_key, MetadataEdit, MetadataEditField, METADATA_EDIT_FIELDS,
};
use playout_shared::types::{Game, GameUserData};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::error;

use super::schema::safe_parse_metadata_edit;
use crate::i18n::t_main;
use crate::store::json_store::{JsonStore, JsonStoreOptions};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEditEntry {
    /// The edited fields, the title among them (a host game has no titleOverride of this PC's).
    pub edit: MetadataEdit,
    /// The hosts' ids of the game (HostGame.id).
    pub host_game_ids: Vec<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEditsFile {
    /// Always 1.
    pub version: u32,
    pub games: IndexMap<String, RemoteEditEntry>,
}

/// What RemoteMetadataEdits needs of its JSON store (the TS `Pick<JsonStore<RemoteEditsFile>, 'get' | 'set'>`).
pub trait RemoteEditsStore: Send + Sync {
    /// A copy of the document.
    fn get(&self) -> RemoteEditsFile;

    /// Mutate in place and schedule a write. Returns a copy of the document. The mutator must not call back into
    /// the store.
    fn set(&self, mutator: &mut dyn FnMut(&mut RemoteEditsFile)) -> RemoteEditsFile;

    /// Look at the document without copying it where the store can (port helper: the library looks an edit up for
    /// every host game it shows). `f` must not call back into the store.
    fn read(&self, f: &mut dyn FnMut(&RemoteEditsFile)) {
        f(&self.get())
    }
}

impl RemoteEditsStore for JsonStore<RemoteEditsFile> {
    fn get(&self) -> RemoteEditsFile {
        JsonStore::get(self)
    }

    fn set(&self, mutator: &mut dyn FnMut(&mut RemoteEditsFile)) -> RemoteEditsFile {
        JsonStore::set(self, |draft| mutator(draft))
    }

    fn read(&self, f: &mut dyn FnMut(&RemoteEditsFile)) {
        JsonStore::read(self, |data| f(data))
    }
}

pub fn empty_remote_edits() -> RemoteEditsFile {
    RemoteEditsFile {
        version: 1,
        games: IndexMap::new(),
    }
}

/// `Object.entries` of a value that is `typeof 'object'`: an object's keys, or an array's indexes.
fn entries_of(value: &Value) -> Vec<(String, &Value)> {
    match value {
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v)).collect(),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => Vec::new(),
    }
}

/// The file as read: every entry validated, a malformed one dropped.
pub fn normalize_remote_edits(raw: &Value) -> RemoteEditsFile {
    let mut out = empty_remote_edits();
    let Some(games) = raw.as_object().and_then(|file| file.get("games")) else {
        return out;
    };
    for (key, value) in entries_of(games) {
        // `key.length`: UTF-16 code units.
        if key.is_empty() || key.encode_utf16().count() > 300 {
            continue;
        }
        // An array has no `edit`, so it is dropped as an entry without one is.
        let Some(entry) = value.as_object() else {
            continue;
        };
        let Some(edit) = entry.get("edit").and_then(safe_parse_metadata_edit) else {
            continue;
        };
        if edit.is_empty() {
            continue;
        }
        let ids: IndexSet<String> = match entry.get("hostGameIds") {
            Some(Value::Array(ids)) => ids
                .iter()
                .filter_map(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .collect(),
            _ => IndexSet::new(),
        };
        out.games.insert(
            key,
            RemoteEditEntry {
                edit,
                host_game_ids: ids.into_iter().take(20).collect(),
                updated_at: entry
                    .get("updatedAt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            },
        );
    }
    out
}

/// The JSON store behind RemoteMetadataEdits (userData/remote-metadata-edits.json).
pub fn remote_edits_json_store(file: &Path) -> JsonStore<RemoteEditsFile> {
    JsonStore::new(
        JsonStoreOptions::new(file, empty_remote_edits)
            .normalize(|raw| Some(normalize_remote_edits(&raw)))
            .debounce_ms(400),
    )
}

/// The host's id of a `remote:` game (RemoteGameInfo.hostGameId), else its own id.
fn host_game_id_of(game: &Game) -> String {
    match &game.remote {
        Some(remote) if !remote.host_game_id.is_empty() => remote.host_game_id.clone(),
        _ => game.id.clone(),
    }
}

/// The store key of a host game's edit: its cloud key, else `host-game:<host's id>`. None only for a game with
/// neither (never for a real host game).
pub fn remote_edit_key(game: &Game) -> Option<String> {
    if let Some(key) = game_metadata_key(game) {
        return Some(key);
    }
    let id = host_game_id_of(game);
    (!id.is_empty()).then(|| format!("host-game:{id}"))
}

/// What `String.prototype.trim` strips: JavaScript's white space and line terminators.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// A host game as its host offers it, as this PC's "scraped" layer: the host owner's name for it
/// (user.titleOverride) is its title here, and it has no user data of this PC's. Returns a copy.
pub fn host_layer(game: &Game) -> Game {
    let mut layer = game.clone();
    let title = game.user.title_override.as_deref().map(js_trim);
    if let Some(title) = title.filter(|title| !title.is_empty()) {
        layer.title = title.to_string();
    }
    layer.user = GameUserData::default();
    layer
}

/// `edit` with the fields of `fields` (all of them when absent) taken out.
fn without(edit: &MetadataEdit, fields: Option<&[MetadataEditField]>) -> MetadataEdit {
    let mut next = edit.clone();
    for field in fields.unwrap_or(METADATA_EDIT_FIELDS) {
        next.clear(*field);
    }
    next
}

type Listener = Arc<dyn Fn() + Send + Sync>;

/// An entry as `find` gives it: the key it is stored under and a copy of it.
type Found = (String, RemoteEditEntry);

pub struct RemoteMetadataEdits {
    store: Arc<dyn RemoteEditsStore>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Held from reading an entry to writing it back, so two changes at once (the user's save and the cloud's tidy)
    /// cannot undo each other: in the original one thread ran each of them whole. Released before the listeners are
    /// told; reentrant, as a listener of the store itself may call back.
    changing: ReentrantMutex<()>,
    listeners: Arc<Mutex<Vec<(u64, Listener)>>>,
    next_listener: AtomicU64,
}

impl RemoteMetadataEdits {
    /// PORT-NOTE: the original's optional second parameter (`now`, the clock, `Date.now` when left out) is
    /// [`RemoteMetadataEdits::with_now`] here.
    pub fn new(store: Arc<dyn RemoteEditsStore>) -> Self {
        Self::with_now(store, || Utc::now().timestamp_millis())
    }

    /// `new` with its own clock (epoch milliseconds).
    pub fn with_now(
        store: Arc<dyn RemoteEditsStore>,
        now: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        RemoteMetadataEdits {
            store,
            now: Arc::new(now),
            changing: ReentrantMutex::new(()),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_listener: AtomicU64::new(0),
        }
    }

    /// Run `f` over the stored document.
    fn with_file<R>(&self, f: impl FnOnce(&RemoteEditsFile) -> R) -> R {
        let mut f = Some(f);
        let mut result = None;
        self.store.read(&mut |file| {
            if let Some(f) = f.take() {
                result = Some(f(file));
            }
        });
        match result {
            Some(result) => result,
            // A store whose `read` never calls back: read a copy instead.
            None => {
                let file = self.store.get();
                match f.take() {
                    Some(f) => f(&file),
                    None => unreachable!("`f` is only taken together with a result"),
                }
            }
        }
    }

    pub fn size(&self) -> usize {
        self.with_file(|file| file.games.len())
    }

    /// The stored entry of a host game: by its key, else by the host's id of it.
    fn find(&self, game: &Game) -> Option<Found> {
        let key = remote_edit_key(game);
        let host_id = host_game_id_of(game);
        self.with_file(|file| {
            if let Some(key) = key {
                if let Some(entry) = file.games.get(&key) {
                    return Some((key, entry.clone()));
                }
            }
            file.games
                .iter()
                .find(|(_, entry)| entry.host_game_ids.contains(&host_id))
                .map(|(k, entry)| (k.clone(), entry.clone()))
        })
    }

    /// The user's edit of a host game (title included); empty when it has none.
    pub fn get(&self, game: &Game) -> MetadataEdit {
        self.find(game)
            .map(|(_, entry)| entry.edit)
            .unwrap_or_default()
    }

    /// Save the user's edit of a host game: each field of `edit` replaces the same field (an empty title removes the
    /// title edit); the fields of `clear` lose theirs first. Returns the whole edit afterwards.
    pub fn set(
        &self,
        game: &Game,
        edit: &MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<MetadataEdit> {
        let changing = self.changing.lock();
        let found = self.find(game);
        let before = found
            .as_ref()
            .map(|(_, entry)| entry.edit.clone())
            .unwrap_or_default();
        let mut next = match clear {
            Some(clear) if !clear.is_empty() => without(&before, Some(clear)),
            _ => before,
        };
        for field in METADATA_EDIT_FIELDS.iter().copied() {
            if !edit.has(field) {
                continue;
            }
            next.copy_field_from(edit, field);
        }
        if next
            .title
            .as_deref()
            .is_some_and(|title| js_trim(title).is_empty())
        {
            next = without(&next, Some(&[MetadataEditField::Title]));
        }
        let edit = self.write(game, found, next)?;
        drop(changing);
        self.notify();
        Ok(edit)
    }

    /// Remove the user's edit of `fields` (all of them when absent). Returns the whole edit afterwards.
    pub fn clear(
        &self,
        game: &Game,
        fields: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<MetadataEdit> {
        let changing = self.changing.lock();
        let Some(found) = self.find(game) else {
            return Ok(MetadataEdit::default());
        };
        let edit = without(&found.1.edit, fields);
        let edit = self.write(game, Some(found), edit)?;
        drop(changing);
        self.notify();
        Ok(edit)
    }

    /// Store `edit` as the game's. The caller holds `changing`, and tells the listeners once it let go of it.
    fn write(
        &self,
        game: &Game,
        found: Option<Found>,
        edit: MetadataEdit,
    ) -> anyhow::Result<MetadataEdit> {
        // An entry first stored under `host-game:<id>` (or an older cloud key) moves to the game's cloud key once it
        // has one, so the cloud's confirmation of a published edit (tidy, by that key) finds it.
        let key = game_metadata_key(game)
            .or_else(|| found.as_ref().map(|(key, _)| key.clone()))
            .or_else(|| remote_edit_key(game));
        let Some(key) = key else {
            return Err(anyhow::anyhow!(t_main("mainApp.edits.unknownGame", None)));
        };
        let host_id = host_game_id_of(game);
        let updated_at = iso_string((self.now)());
        self.store.set(&mut |d| {
            if let Some((found_key, _)) = &found {
                if *found_key != key {
                    d.games.shift_remove(found_key);
                }
            }
            if edit.is_empty() {
                d.games.shift_remove(&key);
                return;
            }
            let mut ids: IndexSet<String> = found
                .as_ref()
                .map(|(_, entry)| entry.host_game_ids.iter().cloned().collect())
                .unwrap_or_default();
            ids.insert(host_id.clone());
            // `[...ids].slice(-20)`: the last 20.
            let skip = ids.len().saturating_sub(20);
            d.games.insert(
                key.clone(),
                RemoteEditEntry {
                    edit: edit.clone(),
                    host_game_ids: ids.into_iter().skip(skip).collect(),
                    updated_at: updated_at.clone(),
                },
            );
        });
        Ok(edit)
    }

    /// The cloud now carries `fields` under the cloud key `key` (the owner's write, confirmed by all.json): the entry
    /// stored under that key drops each field whose value is the same, so later cloud approvals of it are not hidden
    /// behind it. Returns the fields dropped.
    pub fn tidy(&self, key: &str, fields: &MetadataEdit) -> Vec<MetadataEditField> {
        let changing = self.changing.lock();
        let Some(entry) = self.with_file(|file| file.games.get(key).cloned()) else {
            return Vec::new();
        };
        let same: Vec<MetadataEditField> = METADATA_EDIT_FIELDS
            .iter()
            .copied()
            .filter(|f| {
                entry.edit.has(*f)
                    && fields.has(*f)
                    && same_metadata_value(entry.edit.value(*f).as_ref(), fields.value(*f).as_ref())
            })
            .collect();
        if same.is_empty() {
            return Vec::new();
        }
        let edit = without(&entry.edit, Some(&same));
        self.store.set(&mut |d| {
            if edit.is_empty() {
                d.games.shift_remove(key);
            } else if let Some(stored) = d.games.get_mut(key) {
                stored.edit = edit.clone();
            }
        });
        drop(changing);
        self.notify();
        same
    }

    /// The edit a game this PC just got from a host (a downloaded ROM) takes over: the entry with the same cloud key,
    /// else the one that has `host_game_id`. The entry stays (the host's card keeps its edit should it come back).
    pub fn for_local(&self, local: &Game, host_game_id: Option<&str>) -> Option<MetadataEdit> {
        let key = game_metadata_key(local);
        self.with_file(|file| {
            if let Some(entry) = key.as_ref().and_then(|key| file.games.get(key)) {
                return Some(entry.edit.clone());
            }
            let host_game_id = host_game_id.filter(|id| !id.is_empty())?;
            file.games
                .values()
                .find(|entry| entry.host_game_ids.iter().any(|id| id == host_game_id))
                .map(|entry| entry.edit.clone())
        })
    }

    pub fn on_change(&self, listener: impl Fn() + Send + Sync + 'static) -> Unsubscribe {
        let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
        self.listeners.lock().push((id, Arc::new(listener)));
        let listeners = Arc::downgrade(&self.listeners);
        Box::new(move || {
            if let Some(listeners) = listeners.upgrade() {
                listeners.lock().retain(|(other, _)| *other != id);
            }
        })
    }

    fn notify(&self) {
        let listeners: Vec<Listener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            // A listener that fails does not keep the others from hearing (the original's try / catch).
            if crate::main_process::catch_panic(|| listener()).is_err() {
                error!("remote metadata edits listener failed");
            }
        }
    }
}

/// `new Date(ms).toISOString()`.
///
/// PORT-NOTE: a time JavaScript's Date cannot hold made the original throw; here it reads as the epoch.
fn iso_string(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}
