//! Every read and write of the game library (port of `src/main/services/library-service.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::anyhow;
use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::BoxFuture;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::metadata_edit::{
    effective_game, game_metadata_key, local_metadata_edit, metadata_layers, with_metadata_edit,
    without_metadata_edit, MetadataEdit, MetadataEditField, MetadataLayers, METADATA_EDIT_FIELDS,
};
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    Game, GameInstallSize, GameInstallSizeHow, GameMedia, GameMetadata, GameMetadataStatus,
    GameRecompInfo, GameRomRemoved, GameUserData, GameUserPatch, LaunchOption, LaunchOptionSource,
    LaunchSpec, LibraryChangedPayload, LibraryChangedReason, LibrarySnapshot, MediaKind, OwnedGame,
    Platform, PlayOutEvent, PlaySession, ScannedGame, SessionEndedPayload, SessionStartedPayload,
    SourceId, StoreSourceId, TrackingSpec,
};
use serde::Serialize;
use serde_json::Value;
use tracing::error;

use crate::convert::god::locale_compare;
use crate::emulation::ps3_installed::PS3_HDD_EXTRA;
use crate::events::EventBus;
use crate::game_database::files::date_parse_ms;
use crate::i18n::t_main;
use crate::installs::install_uri::{install_launch_spec, IdSource};
use crate::main_process::{catch_panic, caught};
use crate::metadata_edits::cloud_overlay::MetadataCloudOverlay;
use crate::metadata_edits::remote_edits::{host_layer, remote_edit_key, RemoteMetadataEdits};
use crate::store::library_store::{LibraryStore, SourceState, SourceStatePatch};
use crate::store::sessions_store::SessionsStore;
use crate::util::ids::make_game_id;
use crate::util::text::{js_trim, sort_title};

/// The metadata record field by field, for the merges TS wrote over `Object.entries(metadata)`.
mod metadata_fields;

use metadata_fields::{apply_fields, clear_field, fill_missing_fields, has_field};

// PORT-NOTE: where TS excluded kinds from MediaKind by type (`Exclude<MediaKind, 'screenshot' | 'video'>`), the plain
// MediaKind is used; a kind a method does not take ('screenshot' has no single media URL) changes nothing there.

/// A provider's local art file for one game; handed to the metadata service as a cover-lane seed (`ArtSeed`).
/// Never 'screenshot' or 'video'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalMediaImport {
    pub game_id: String,
    pub kind: MediaKind,
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeResult {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub new_game_ids: Vec<String>,
    /// Local art reported by the provider; the caller passes it to `metadata.enqueue` as seeds.
    pub local_media: Vec<LocalMediaImport>,
}

/// Never 'screenshot' or 'video'.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteMediaImport {
    pub game_id: String,
    pub kind: MediaKind,
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeOwnedResult {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub new_game_ids: Vec<String>,
    /// Store art URLs for games whose media of that kind is still empty; the caller passes them to
    /// `metadata.enqueue` as seeds.
    pub remote_media: Vec<RemoteMediaImport>,
}

/// `MediaBatchItem.quality`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaBatchItemQuality {
    /// A cover below 600x900 the full lane may upgrade.
    Small,
    /// Clears that marker.
    Full,
}

/// One landed piece of art (or one URL that answered 404) for `set_media_batch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaBatchItem {
    pub game_id: String,
    /// Never 'screenshot'.
    pub kind: MediaKind,
    /// The landed media:// URL; absent for a negative item (`missing`).
    pub url: Option<String>,
    /// Which source supplied it (an `ArtSourceId`, or a scraper id).
    pub source: Option<String>,
    /// 'small' marks a cover below 600x900 the full lane may upgrade; 'full' clears that marker.
    pub quality: Option<MediaBatchItemQuality>,
    /// A seed or direct URL that answered 404: appended to `metadata.sources['art:<kind>:missing']` so the next
    /// import or start does not download it again (ARCHITECTURE.md §4.6 "Art pipeline").
    pub missing: Option<String>,
}

/// How many 404ed URLs `art:<kind>:missing` remembers per kind (a Steam seed plus its fallback is two).
const MISSING_URLS_KEPT: usize = 8;

/// The URLs recorded as missing for a game and kind (`art:<kind>:missing`, space-separated).
pub fn missing_art_urls(game: &Game, kind: MediaKind) -> Vec<String> {
    game.metadata
        .sources
        .as_ref()
        .and_then(|sources| sources.get(&format!("art:{}:missing", kind.as_str())))
        .map(|value| {
            value
                .split(' ')
                .filter(|url| !url.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSession {
    pub session_id: String,
    pub game_id: String,
    pub started_at: String,
}

/// Called after the user saved (or removed part of) a game's metadata edit (set_metadata_edit / clear_metadata_edit),
/// with the game as shown (LibraryService.view), its cloud key and its whole local edit afterwards (empty: no edit
/// left). The metadata cloud publishes it (the owner) or suggests it (anyone else). Errors are logged, never thrown
/// back.
pub type MetadataEditedHook = Arc<
    dyn Fn(
            &Game,
            Option<&str>,
            &MetadataEdit,
            &MetadataEditChange,
        ) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

/// What a save did: `set` = the fields saved (set_metadata_edit); `cleared` = the fields removed
/// (clear_metadata_edit; None = all, when `set` is None too).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetadataEditChange {
    pub set: Option<MetadataEdit>,
    pub cleared: Option<Vec<MetadataEditField>>,
}

/// `LibraryService::merge_scan`'s options.
#[derive(Debug, Clone, Default)]
pub struct MergeScanOptions {
    /// Default true.
    pub mark_missing: Option<bool>,
    /// Games the scan did not look for.
    pub keep: Option<HashSet<String>>,
}

/// `LibraryService::merge_owned`'s options.
#[derive(Debug, Clone, Default)]
pub struct MergeOwnedOptions {
    pub keep_ids: Option<HashSet<String>>,
}

/// `LibraryService::update_game`'s options.
#[derive(Debug, Clone, Default)]
pub struct UpdateGameOptions {
    pub by_user: Option<bool>,
}

/// `LibraryService::apply_imported_state`'s state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportedState {
    pub favorite: Option<bool>,
    pub hidden: Option<bool>,
    pub play_count: Option<i64>,
    pub playtime_minutes: Option<i64>,
    pub last_played: Option<String>,
    pub emulator_id: Option<String>,
}

/// `LibraryService::add_recomp_game`'s input.
#[derive(Debug, Clone, PartialEq)]
pub struct AddRecompGameInput {
    pub title_key: String,
    pub title: String,
    pub platform_id: String,
    pub recomp: GameRecompInfo,
}

/// `LibraryService::add_recomp_entry_game`'s input.
#[derive(Debug, Clone, PartialEq)]
pub struct AddRecompEntryGameInput {
    pub recomp_id: String,
    pub title: String,
    pub platform_id: String,
    pub recomp: GameRecompInfo,
    pub favorite: bool,
    pub description: String,
    pub developer: String,
}

/// `LibraryService::apply_metadata`'s update. A field that is `None` is not touched.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ApplyMetadataUpdate {
    pub title: Option<String>,
    pub metadata: Option<GameMetadata>,
    pub media: Option<GameMedia>,
    pub status: Option<GameMetadataStatus>,
}

/// The other name callers know [`ApplyMetadataUpdate`] by.
pub type MetadataUpdate = ApplyMetadataUpdate;

/// `ApplyMetadataOptions.reason`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ApplyMetadataReason {
    #[default]
    Metadata,
    Import,
}

impl From<ApplyMetadataReason> for LibraryChangedReason {
    fn from(reason: ApplyMetadataReason) -> Self {
        match reason {
            ApplyMetadataReason::Metadata => LibraryChangedReason::Metadata,
            ApplyMetadataReason::Import => LibraryChangedReason::Import,
        }
    }
}

/// `LibraryService::apply_metadata`'s options.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ApplyMetadataOptions {
    pub overwrite: Option<bool>,
    pub replace_sources: Option<bool>,
    pub reason: Option<ApplyMetadataReason>,
    /// Write without `library:changed`: the caller coalesces its own events (the full lane's per-game writes).
    pub quiet: Option<bool>,
}

/// `LibraryService::clear_metadata_field`'s options.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClearMetadataFieldOptions {
    pub quiet: Option<bool>,
}

/// `LibraryService::set_media_batch`'s options.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetMediaBatchOptions {
    pub quiet: Option<bool>,
}

/// One session for `LibraryService::add_synced_sessions`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncedSession {
    pub id: String,
    pub game_id: String,
    pub started_at: String,
    pub ended_at: String,
    pub minutes: i64,
    pub store: Option<String>,
}

/// One entry for `LibraryService::set_synced_last_played`.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncedLastPlayed {
    pub id: String,
    pub at_ms: i64,
}

/// Listeners in the order they came (a JS Set). They are copied out of the lock before they are called.
struct ListenerSet<F: ?Sized>(Arc<Mutex<ListenerList<F>>>);

struct ListenerList<F: ?Sized> {
    next_id: u64,
    listeners: Vec<(u64, Arc<F>)>,
}

impl<F: ?Sized> Clone for ListenerSet<F> {
    fn clone(&self) -> Self {
        ListenerSet(self.0.clone())
    }
}

impl<F: ?Sized + Send + Sync + 'static> ListenerSet<F> {
    fn new() -> Self {
        ListenerSet(Arc::new(Mutex::new(ListenerList {
            next_id: 0,
            listeners: Vec::new(),
        })))
    }

    fn add(&self, listener: Arc<F>) -> Unsubscribe {
        let id = {
            let mut list = self.0.lock();
            list.next_id += 1;
            let id = list.next_id;
            list.listeners.push((id, listener));
            id
        };
        let weak = Arc::downgrade(&self.0);
        Box::new(move || {
            if let Some(list) = weak.upgrade() {
                list.lock().listeners.retain(|(other, _)| *other != id);
            }
        })
    }

    fn all(&self) -> Vec<Arc<F>> {
        self.0
            .lock()
            .listeners
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect()
    }
}

type RemoteViewListeners = ListenerSet<dyn Fn() + Send + Sync>;

fn notify_remote_view(listeners: &RemoteViewListeners) {
    for listener in listeners.all() {
        if catch_panic(|| listener()).is_err() {
            error!("remote view listener failed");
        }
    }
}

fn library_changed(reason: LibraryChangedReason, game_ids: Option<Vec<String>>) -> PlayOutEvent {
    PlayOutEvent::LibraryChanged(LibraryChangedPayload {
        reason,
        game_ids,
        moved_to: None,
    })
}

/// `{ reason: 'remove', gameIds: [from], movedTo: { [from]: to } }`.
fn library_moved(from: &str, to: &str) -> PlayOutEvent {
    PlayOutEvent::LibraryChanged(LibraryChangedPayload {
        reason: LibraryChangedReason::Remove,
        game_ids: Some(vec![from.to_string()]),
        moved_to: Some(IndexMap::from([(from.to_string(), to.to_string())])),
    })
}

fn unknown_game(id: &str) -> anyhow::Error {
    anyhow!("Unknown game {id}")
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `new Date(ms).toISOString()`; None for a time that cannot be written (the original threw).
fn iso_of(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// The text when JS takes it as true (present and not empty).
fn truthy(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// `candidate && (!current || candidate > current)`: the later of two ISO dates, compared as text.
fn is_later(candidate: &Option<String>, current: &Option<String>) -> bool {
    match (truthy(candidate), truthy(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// `game.media[kind]` ('screenshot' is no key of GameMedia).
fn media_slot(media: &GameMedia, kind: MediaKind) -> Option<&Option<String>> {
    match kind {
        MediaKind::Cover => Some(&media.cover),
        MediaKind::Hero => Some(&media.hero),
        MediaKind::Logo => Some(&media.logo),
        MediaKind::Icon => Some(&media.icon),
        MediaKind::Video => Some(&media.video),
        MediaKind::Screenshot => None,
    }
}

fn media_slot_mut(media: &mut GameMedia, kind: MediaKind) -> Option<&mut Option<String>> {
    match kind {
        MediaKind::Cover => Some(&mut media.cover),
        MediaKind::Hero => Some(&mut media.hero),
        MediaKind::Logo => Some(&mut media.logo),
        MediaKind::Icon => Some(&mut media.icon),
        MediaKind::Video => Some(&mut media.video),
        MediaKind::Screenshot => None,
    }
}

/// `!!game.media[kind]`.
fn has_media(game: &Game, kind: MediaKind) -> bool {
    media_slot(&game.media, kind).is_some_and(|url| truthy(url).is_some())
}

/// `!!game.user.customMedia?.[kind]`.
fn has_custom_media(game: &Game, kind: MediaKind) -> bool {
    game.user
        .custom_media
        .as_ref()
        .and_then(|media| media.get(&kind))
        .is_some_and(|file| !file.is_empty())
}

/// `{ ...target, ...extra }`, when there is an `extra`.
fn merge_extra(
    target: &mut Option<IndexMap<String, Value>>,
    extra: &Option<IndexMap<String, Value>>,
) {
    if let Some(extra) = extra {
        target.get_or_insert_with(IndexMap::new).extend(
            extra
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
}

/// A bare new record: not installed, nothing known, played or fetched yet.
#[allow(clippy::too_many_arguments)]
fn blank_game(
    id: String,
    source: SourceId,
    external_id: String,
    platform_id: String,
    title: String,
    launch: LaunchSpec,
    tracking: TrackingSpec,
    added_at: String,
) -> Game {
    Game {
        id,
        source,
        external_id,
        platform_id,
        sort_title: sort_title(&title),
        title,
        installed: false,
        owned: None,
        install_dir: None,
        exe_path: None,
        rom_path: None,
        rom_removed: None,
        launch,
        tracking,
        launch_options: None,
        launch_name: None,
        hidden: false,
        hidden_by_store: None,
        favorite: false,
        favorite_at: None,
        completed: None,
        playtime_minutes: 0,
        store_playtime_minutes: None,
        last_played: None,
        play_count: 0,
        added_at,
        metadata: GameMetadata::default(),
        media: GameMedia::default(),
        metadata_status: GameMetadataStatus::None,
        user: GameUserData::default(),
        extra: None,
        remote: None,
        install_size: None,
        unknown: Default::default(),
    }
}

/// All reads and writes of the game library go through this service so that events are emitted consistently.
pub struct LibraryService {
    store: Arc<LibraryStore>,
    sessions: Arc<SessionsStore>,
    events: Arc<EventBus>,
    cloud: Mutex<Option<Arc<MetadataCloudOverlay>>>,
    cloud_off: Mutex<Option<Unsubscribe>>,
    edited_hook: Mutex<Option<MetadataEditedHook>>,
    remote_edits: Mutex<Option<Arc<RemoteMetadataEdits>>>,
    remote_view_listeners: RemoteViewListeners,
    favorite_listeners: ListenerSet<dyn Fn(&str) + Send + Sync>,
    /// How many times set_install_sizes wrote a game (the TS tests spied on the store's `patch`).
    #[cfg(test)]
    pub(super) size_writes: std::sync::atomic::AtomicUsize,
}

impl LibraryService {
    pub fn new(
        store: Arc<LibraryStore>,
        sessions: Arc<SessionsStore>,
        events: Arc<EventBus>,
    ) -> Self {
        LibraryService {
            store,
            sessions,
            events,
            cloud: Mutex::new(None),
            cloud_off: Mutex::new(None),
            edited_hook: Mutex::new(None),
            remote_edits: Mutex::new(None),
            remote_view_listeners: ListenerSet::new(),
            favorite_listeners: ListenerSet::new(),
            #[cfg(test)]
            size_writes: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn emit_changed(&self, reason: LibraryChangedReason, game_ids: Option<Vec<String>>) {
        self.events.emit(library_changed(reason, game_ids));
    }

    /// `library:changed` for one game.
    fn emit_game(&self, reason: LibraryChangedReason, id: &str) {
        self.emit_changed(reason, Some(vec![id.to_string()]));
    }

    /// Called after the user turned a game's favourite on or off here (update_game with `by_user`), not after an
    /// import or a favourite taken from a paired PC: the favourites sync (streaming/favorites_sync.rs) sends the
    /// change soon.
    pub fn on_user_favorite(&self, listener: impl Fn(&str) + Send + Sync + 'static) -> Unsubscribe {
        self.favorite_listeners.add(Arc::new(listener))
    }

    /// The metadata cloud's corrections (metadata_edits/cloud_overlay.rs), laid over the scraped metadata of every
    /// game shown (view). A change of the cloud emits `library:changed` for the games it touches.
    pub fn set_cloud_overlay(&self, overlay: impl Into<Option<Arc<MetadataCloudOverlay>>>) {
        let overlay = overlay.into();
        let off = self.cloud_off.lock().take();
        if let Some(off) = off {
            off();
        }
        *self.cloud.lock() = overlay.clone();
        let Some(overlay) = overlay else {
            return;
        };
        let store = self.store.clone();
        let events = self.events.clone();
        let remote_view_listeners = self.remote_view_listeners.clone();
        let off = overlay.on_change(move |keys| {
            let changed: HashSet<&str> = keys.iter().map(String::as_str).collect();
            let game_ids: Vec<String> = store.read(|d| {
                d.games
                    .values()
                    .filter(|g| {
                        game_metadata_key(g).is_some_and(|key| changed.contains(key.as_str()))
                    })
                    .map(|g| g.id.clone())
                    .collect()
            });
            if !game_ids.is_empty() {
                events.emit(library_changed(
                    LibraryChangedReason::Metadata,
                    Some(game_ids),
                ));
            }
            // Host-only games show the cloud too (view_remote): the streaming service builds them again.
            notify_remote_view(&remote_view_listeners);
        });
        *self.cloud_off.lock() = Some(off);
    }

    /// The user's edits of host-only games (metadata_edits/remote_edits.rs), laid over the hosts' metadata
    /// (view_remote).
    pub fn set_remote_metadata_edits(&self, edits: impl Into<Option<Arc<RemoteMetadataEdits>>>) {
        *self.remote_edits.lock() = edits.into();
    }

    /// Called when what a host-only game shows may have changed without a new offer (a saved edit, the cloud): the
    /// streaming service builds the remote library again. Returns the unsubscribe.
    pub fn on_remote_view_change(
        &self,
        listener: impl Fn() + Send + Sync + 'static,
    ) -> Unsubscribe {
        self.remote_view_listeners.add(Arc::new(listener))
    }

    fn notify_remote_view(&self) {
        notify_remote_view(&self.remote_view_listeners);
    }

    fn remote_edits(&self) -> Option<Arc<RemoteMetadataEdits>> {
        self.remote_edits.lock().clone()
    }

    /// A host game (as its host offers it) with the user's own edit of it, as a game with user data.
    fn remote_with_edit(&self, game: &Game) -> Game {
        let mut base = host_layer(game);
        if let Some(edits) = self.remote_edits() {
            let edit = edits.get(&base);
            if !edit.is_empty() {
                base.user = with_metadata_edit(&base.user, &edit);
            }
        }
        base
    }

    /// A host-only game as PlayOut shows it: the host's metadata (its scraped layer here), the cloud's fields, then
    /// the user's own edit of it (RemoteMetadataEdits), the same precedence as a local game (view).
    pub fn view_remote(&self, game: &Game) -> Game {
        let with_edit = self.remote_with_edit(game);
        effective_game(&with_edit, self.remote_cloud_fields(game).as_ref()).into_owned()
    }

    /// A host-only game's three metadata layers (scraped = the host's), for the Edit sheet.
    pub fn remote_metadata_layers(&self, game: &Game) -> MetadataLayers {
        let with_edit = self.remote_with_edit(game);
        MetadataLayers {
            key: self.remote_cloud_key(game),
            ..metadata_layers(&with_edit, self.remote_cloud_fields(game).as_ref())
        }
    }

    /// A host-only game's cloud key: the host layer's game_metadata_key, except for a game its host added by its .exe
    /// (source 'manual'). The offer replaces that game's id with a stand-in hash (remote_library.rs offered_id), so
    /// its key would be `manual-<hash>`, which no PC's copy of the game has: it gets nothing from the cloud and sends
    /// it nothing.
    fn remote_cloud_key(&self, game: &Game) -> Option<String> {
        let base = host_layer(game);
        if base.source == SourceId::Manual {
            return None;
        }
        game_metadata_key(&base)
    }

    /// The cloud's fields for a host-only game (by remote_cloud_key). The host owner's own name for the game (its
    /// titleOverride, the host layer's title) stays above the cloud's title, as clients show the name the host's
    /// owner chose; the other fields come from the cloud as usual.
    fn remote_cloud_fields(&self, game: &Game) -> Option<MetadataEdit> {
        let cloud = self.cloud.lock().clone()?;
        let mut fields = cloud.get(self.remote_cloud_key(game).as_deref())?;
        let renamed = game
            .user
            .title_override
            .as_deref()
            .is_some_and(|title| !js_trim(title).is_empty());
        if fields.title.is_none() || !renamed {
            return Some(fields);
        }
        fields.title = None;
        (!fields.is_empty()).then_some(fields)
    }

    /// The metadata cloud confirmed `fields` under `key` (the owner's write, MetadataCloudService's tidy_local_edit):
    /// the user's edit of host-only games stored under that key drops the fields with the same value, and the host
    /// cards are built again. The title edit always stays: a host card whose host owner renamed the game never shows
    /// the cloud's title (remote_cloud_fields), so dropping it there would bring back the host owner's name.
    pub fn tidy_remote_metadata_edit(&self, key: &str, fields: &MetadataEdit) {
        let mut rest = fields.clone();
        rest.title = None;
        let Some(edits) = self.remote_edits() else {
            return;
        };
        if !edits.tidy(key, &rest).is_empty() {
            self.notify_remote_view();
        }
    }

    /// set_metadata_edit for a host-only game (`game` as its host offers it): the edit goes to RemoteMetadataEdits.
    pub fn set_remote_metadata_edit(
        &self,
        game: &Game,
        edit: MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        self.require_remote_edits()?
            .set(&host_layer(game), &edit, clear)?;
        Ok(self.after_remote_metadata_edit(
            game,
            MetadataEditChange {
                set: Some(edit),
                cleared: clear.filter(|c| !c.is_empty()).map(<[_]>::to_vec),
            },
        ))
    }

    /// clear_metadata_edit for a host-only game.
    pub fn clear_remote_metadata_edit(
        &self,
        game: &Game,
        fields: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        self.require_remote_edits()?
            .clear(&host_layer(game), fields)?;
        Ok(self.after_remote_metadata_edit(
            game,
            MetadataEditChange {
                set: None,
                cleared: fields.map(<[_]>::to_vec),
            },
        ))
    }

    fn require_remote_edits(&self) -> anyhow::Result<Arc<RemoteMetadataEdits>> {
        self.remote_edits()
            .ok_or_else(|| anyhow!(t_main("mainDelete.hostGamesReadOnly", None)))
    }

    fn after_remote_metadata_edit(&self, game: &Game, change: MetadataEditChange) -> Game {
        self.notify_remote_view();
        let shown = self.view_remote(game);
        // The cloud key only: a game without one (known only by its host's id, or a host's .exe-added game with its
        // stand-in key) is not shared with the cloud.
        if let Some(key) = self.remote_cloud_key(game).filter(|key| !key.is_empty()) {
            self.call_edited_hook(&shown, Some(&key), &self.remote_with_edit(game), &change);
        }
        shown
    }

    /// A game this PC just got from a host (a downloaded ROM) takes the user's edit of the host's copy: each field
    /// this PC's record has no edit of. The host copy's edit stays. Returns whether the record changed.
    pub fn adopt_remote_metadata_edit(&self, local_id: &str, host_game_id: Option<&str>) -> bool {
        let Some(local) = self.store.get_game(local_id) else {
            return false;
        };
        let Some(edits) = self.remote_edits().filter(|edits| edits.size() > 0) else {
            return false;
        };
        let Some(edit) = edits.for_local(&local, host_game_id) else {
            return false;
        };
        let mine = local_metadata_edit(&local);
        let mut take = MetadataEdit::default();
        for field in METADATA_EDIT_FIELDS.iter().copied() {
            if edit.has(field) && !mine.has(field) {
                take.copy_field_from(&edit, field);
            }
        }
        if take.is_empty() {
            return false;
        }
        let game = self.store.patch(local_id, |g| {
            g.user = with_metadata_edit(&g.user, &take);
        });
        if game.is_none() {
            return false;
        }
        self.emit_game(LibraryChangedReason::Update, local_id);
        true
    }

    /// The store key of a host-only game's edit (remote_edits.rs remote_edit_key).
    pub fn remote_edit_key(&self, game: &Game) -> Option<String> {
        remote_edit_key(&host_layer(game))
    }

    /// The hook called after a local metadata edit was saved (MetadataEditedHook); None removes it.
    pub fn set_metadata_edited_hook(&self, hook: Option<MetadataEditedHook>) {
        *self.edited_hook.lock() = hook;
    }

    /// The cloud's fields for a game (by its key); None when the cloud has none.
    pub fn cloud_fields(&self, game: &Game) -> Option<MetadataEdit> {
        let cloud = self.cloud.lock().clone()?;
        cloud.get(game_metadata_key(game).as_deref())
    }

    /// The game as PlayOut shows it: the cloud's fields and the user's own edit laid over the scraped metadata
    /// (shared metadata_edit effective_game). Every game that leaves the core for the UI (or a streaming client) goes
    /// through this; the stored record keeps the scraped values.
    pub fn view(&self, game: &Game) -> Game {
        effective_game(game, self.cloud_fields(game).as_ref()).into_owned()
    }

    /// Every game as shown (view).
    pub fn view_games(&self) -> Vec<Game> {
        self.store.games().iter().map(|g| self.view(g)).collect()
    }

    /// A game as shown (view); None when it does not exist.
    pub fn get_game_view(&self, id: &str) -> Option<Game> {
        self.store.get_game(id).map(|game| self.view(&game))
    }

    /// The game's three metadata layers, for the Edit sheet.
    pub fn metadata_layers(&self, id: &str) -> anyhow::Result<MetadataLayers> {
        let game = self.require_game(id)?;
        Ok(metadata_layers(&game, self.cloud_fields(&game).as_ref()))
    }

    /// Save the user's corrections of a game's metadata: each field of `edit` replaces the same field of the local
    /// edit (the title is `user.titleOverride`); the fields of `clear` lose theirs first. Returns the game as
    /// shown; calls the edited hook once.
    pub fn set_metadata_edit(
        &self,
        id: &str,
        edit: MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        let clear = clear.filter(|fields| !fields.is_empty());
        let game = self
            .store
            .patch(id, |g| {
                if let Some(clear) = clear {
                    g.user = without_metadata_edit(&g.user, Some(clear));
                }
                g.user = with_metadata_edit(&g.user, &edit);
            })
            .ok_or_else(|| unknown_game(id))?;
        Ok(self.after_metadata_edit(
            &game,
            MetadataEditChange {
                set: Some(edit),
                cleared: clear.map(<[_]>::to_vec),
            },
        ))
    }

    /// Remove the user's edit of `fields` (all of them when absent): those fall back to the cloud, else the scrapers.
    pub fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        let game = self
            .store
            .patch(id, |g| {
                g.user = without_metadata_edit(&g.user, fields);
            })
            .ok_or_else(|| unknown_game(id))?;
        Ok(self.after_metadata_edit(
            &game,
            MetadataEditChange {
                set: None,
                cleared: fields.map(<[_]>::to_vec),
            },
        ))
    }

    fn after_metadata_edit(&self, game: &Game, change: MetadataEditChange) -> Game {
        self.emit_game(LibraryChangedReason::Update, &game.id);
        let shown = self.view(game);
        self.call_edited_hook(&shown, game_metadata_key(game).as_deref(), game, &change);
        shown
    }

    /// The edited hook (MetadataEditedHook) with `with_edit`'s whole local edit; its errors are logged.
    fn call_edited_hook(
        &self,
        shown: &Game,
        key: Option<&str>,
        with_edit: &Game,
        change: &MetadataEditChange,
    ) {
        let hook = self.edited_hook.lock().clone();
        let Some(hook) = hook else {
            return;
        };
        let edit = local_metadata_edit(with_edit);
        let Ok(running) = catch_panic(|| hook(shown, key, &edit, change)) else {
            error!("metadata edited hook failed");
            return;
        };
        let run = async move {
            if let Err(err) = caught(running).await {
                error!("metadata edited hook failed: {err:#}");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(run);
            }
            // Saved from a thread outside the runtime: the hook still runs, on a thread of its own.
            Err(_) => {
                std::thread::spawn(move || futures::executor::block_on(run));
            }
        }
    }

    pub fn games(&self) -> Vec<Game> {
        self.store.games()
    }

    pub fn get_game(&self, id: &str) -> Option<Game> {
        self.store.get_game(id)
    }

    pub fn require_game(&self, id: &str) -> anyhow::Result<Game> {
        self.store.get_game(id).ok_or_else(|| unknown_game(id))
    }

    pub fn platforms(&self) -> Vec<Platform> {
        let mut platforms = self.store.platforms();
        platforms.sort_by(|a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| locale_compare(&a.name, &b.name))
        });
        platforms
    }

    pub fn snapshot(&self) -> LibrarySnapshot {
        LibrarySnapshot {
            games: self.view_games(),
            platforms: self.platforms(),
            generated_at: now_iso(),
        }
    }

    pub fn game_counts_by_platform(&self) -> IndexMap<String, i64> {
        self.store.read(|d| {
            let mut counts: IndexMap<String, i64> = IndexMap::new();
            for g in d.games.values().filter(|g| g.installed) {
                *counts.entry(g.platform_id.clone()).or_insert(0) += 1;
            }
            counts
        })
    }

    pub fn register_platforms(&self, platforms: impl AsRef<[Platform]>) {
        let platforms = platforms.as_ref();
        if platforms.is_empty() {
            return;
        }
        self.store.transaction(|d| {
            for p in platforms {
                d.platforms.insert(p.id.clone(), p.clone());
            }
        });
    }

    /// Reconcile a provider's scan with the library. Existing games keep their user data, play time, metadata and
    /// media; games of this source that were not reported are marked `installed: false` (when `mark_missing`). A ROM
    /// that was not reported is removed instead when nothing of it is worth keeping (never played, no sessions, no
    /// user state). `keep` names games the scan did not look for (a ROM still in an old ROM folder): they are left as
    /// they are.
    pub fn merge_scan(
        &self,
        source: SourceId,
        scanned: impl AsRef<[ScannedGame]>,
        options: impl Into<Option<MergeScanOptions>>,
    ) -> MergeResult {
        let options = options.into().unwrap_or_default();
        let mark_missing = options.mark_missing.unwrap_or(true);
        let keep = options.keep.unwrap_or_default();
        let now = now_iso();
        let mut result = MergeResult::default();
        let mut seen: HashSet<String> = HashSet::new();

        self.store.transaction(|d| {
            for s in scanned.as_ref() {
                let id = make_game_id(s.source, &s.external_id, &s.platform_id);
                if !seen.insert(id.clone()) {
                    continue;
                }
                if let Some(existing) = d.games.get_mut(&id) {
                    // Counted (and announced) only when a field moved: the tracker's confirming scans run every 10 s.
                    let before = existing.clone();
                    update_scanned(existing, s);
                    if *existing != before {
                        result.updated += 1;
                    }
                } else {
                    d.games
                        .insert(id.clone(), new_scanned(id.clone(), s, now.clone()));
                    result.added += 1;
                    result.new_game_ids.push(id.clone());
                }
                if let (Some(local_media), Some(game)) = (&s.local_media, d.games.get(&id)) {
                    // Only kinds the game still lacks: the tracker's confirming scans would otherwise queue every
                    // installed game of the source as a seed job every 10 s (as `merge_owned` already filters its
                    // remote seeds).
                    for (kind, path) in local_media {
                        if path.is_empty() || *kind == MediaKind::Video {
                            continue;
                        }
                        if has_media(game, *kind) || has_custom_media(game, *kind) {
                            continue;
                        }
                        result.local_media.push(LocalMediaImport {
                            game_id: id.clone(),
                            kind: *kind,
                            path: path.clone(),
                        });
                    }
                }
            }
            if !mark_missing {
                return;
            }
            d.games.retain(|_, g| {
                if g.source != source
                    || !g.installed
                    || seen.contains(&g.id)
                    || keep.contains(&g.id)
                {
                    return true;
                }
                // A card kept for its recompilation after its disc image went to the Recycle Bin: no file to find.
                if g.rom_removed.is_some() {
                    return true;
                }
                // A ROM game whose file was moved away (into its recompilation's folder, say) while a recompilation
                // of it is installed: the card stays, not installed, and Play starts the recompilation (shared
                // recomp_play).
                let kept_for_recomp = source == SourceId::Rom
                    && g.metadata
                        .recomp
                        .as_ref()
                        .is_some_and(|recomp| !recomp.installed.is_empty());
                result.removed += 1;
                // A ROM whose file is gone has nothing to reinstall: its card goes, unless it carries history the
                // user would miss (played, sessions, favourite, hidden, renamed, custom art), which stays as a greyed
                // card.
                if source == SourceId::Rom
                    && !kept_for_recomp
                    && g.play_count == 0
                    && !has_user_state(g)
                    && self.sessions.for_game(&g.id).is_empty()
                {
                    return false;
                }
                g.installed = false;
                // Its measured size goes with the install: a reinstall, often into the same folder, is measured anew.
                g.install_size = None;
                true
            });
        });

        if result.added > 0 || result.updated > 0 || result.removed > 0 {
            self.emit_changed(LibraryChangedReason::Scan, None);
        }
        result
    }

    /// Reconcile a store account's owned list with the library (ARCHITECTURE.md §4.8). Listed games get `owned`; a
    /// game the manifest scan knows keeps its installed facts and title, an owned-only record is refreshed. A game of
    /// this source that was `owned` and is no longer listed loses the flag, and is removed when it exists only because
    /// of the account: never installed, no play count, no sessions, no user state (favorite, hidden, title override,
    /// custom art) and no tracked install (`keep_ids`). Installed scans never touch `owned`. `updated` counts records
    /// a field of which moved, and `library:changed` fires only when something did.
    pub fn merge_owned(
        &self,
        source: StoreSourceId,
        owned: &[OwnedGame],
        options: impl Into<Option<MergeOwnedOptions>>,
    ) -> MergeOwnedResult {
        let now = now_iso();
        let game_source = SourceId::from(source);
        let platform_id = STORE_PLATFORMS
            .get(&source)
            .map(|platform| platform.id.clone())
            .unwrap_or_else(|| source.as_str().to_string());
        let options = options.into().unwrap_or_default();
        let keep_ids = options.keep_ids.unwrap_or_default();
        let mut result = MergeOwnedResult::default();
        let mut seen: HashSet<String> = HashSet::new();
        let mut cleared = 0usize;

        self.store.transaction(|d| {
            // Built once per merge: a lookup per owned game instead of a walk over the whole library for each of
            // thousands of them (that walk was ~5 s for a 10,000-game import).
            let aliases = alias_index(&d.games, game_source);
            for o in owned {
                let external_id = js_trim(&o.external_id);
                if external_id.is_empty() {
                    continue;
                }
                let mut id = make_game_id(game_source, external_id, &platform_id);
                // An installed record the provider keyed differently (EA: another content id of the same install, or
                // the offer id when installerdata.xml was missing) is the same game; never a second card for it.
                if !d.games.contains_key(&id) {
                    if let Some(alias) = find_alias(&aliases, external_id, o) {
                        id = alias.clone();
                    }
                }
                if !seen.insert(id.clone()) {
                    continue;
                }
                if let Some(existing) = d.games.get_mut(&id) {
                    let before = existing.clone();
                    update_owned(existing, o);
                    collect_media(existing, o, &mut result.remote_media);
                    if *existing != before {
                        result.updated += 1;
                    }
                } else {
                    let title = if o.title.is_empty() {
                        external_id
                    } else {
                        &o.title
                    };
                    let mut game = blank_game(
                        id.clone(),
                        game_source,
                        external_id.to_string(),
                        platform_id.clone(),
                        title.to_string(),
                        install_launch_spec(
                            source,
                            &OwnedIds {
                                external_id,
                                extra: o.extra.as_ref(),
                            },
                        ),
                        TrackingSpec::None,
                        o.acquired_at.clone().unwrap_or_else(|| now.clone()),
                    );
                    game.owned = Some(true);
                    game.store_playtime_minutes = o.store_playtime_minutes;
                    game.last_played = o.last_played_at.clone();
                    game.extra = o.extra.clone();
                    seed_metadata(&mut game, o);
                    collect_media(&game, o, &mut result.remote_media);
                    d.games.insert(id.clone(), game);
                    result.added += 1;
                    result.new_game_ids.push(id);
                }
            }
            d.games.retain(|_, g| {
                if g.source != game_source || g.owned != Some(true) || seen.contains(&g.id) {
                    return true;
                }
                g.owned = Some(false);
                cleared += 1;
                if !g.installed
                    && truthy(&g.install_dir).is_none()
                    && g.play_count == 0
                    && !has_user_state(g)
                    && !keep_ids.contains(&g.id)
                    && self.sessions.for_game(&g.id).is_empty()
                {
                    result.removed += 1;
                    return false;
                }
                true
            });
        });

        if result.added > 0 || result.updated > 0 || cleared > 0 {
            self.emit_changed(LibraryChangedReason::Import, None);
        }
        result
    }

    /// `by_user`: the patch is the user's own (the UI's update_game), so a favourite turned on or off is stamped with
    /// its time (`favoriteAt`, for the favourites sync with paired PCs). The core's own callers never stamp.
    pub fn update_game(
        &self,
        id: &str,
        patch: GameUserPatch,
        options: impl Into<Option<UpdateGameOptions>>,
    ) -> anyhow::Result<Game> {
        let by_user = options.into().unwrap_or_default().by_user.unwrap_or(false);
        let mut favorite_changed = false;
        let game = self
            .store
            .patch(id, |g| {
                if let Some(favorite) = patch.favorite {
                    if favorite != g.favorite && by_user {
                        // Strictly after the change kept (another PC's clock may have dated it a moment ahead).
                        let before = truthy(&g.favorite_at).and_then(date_parse_ms);
                        let at = Utc::now()
                            .timestamp_millis()
                            .max(before.map_or(0, |before| before.saturating_add(1)));
                        g.favorite_at = Some(iso_of(at).unwrap_or_else(now_iso));
                        favorite_changed = true;
                    }
                    g.favorite = favorite;
                }
                if let Some(hidden) = patch.hidden {
                    g.hidden = hidden;
                }
                // Optional flags are stored only while true, like `hidden_by_store`.
                if let Some(completed) = patch.completed {
                    g.completed = completed.then_some(true);
                }
                if let Some(mut user) = patch.user {
                    if user.preferred_copy == Some(Some(false)) {
                        user.preferred_copy = Some(None);
                    }
                    if let Some(Some(media)) = user.custom_media.as_mut() {
                        let mut merged = g.user.custom_media.clone().unwrap_or_default();
                        merged.extend(std::mem::take(media));
                        *media = merged;
                    }
                    user.apply_to(&mut g.user);
                }
            })
            .ok_or_else(|| unknown_game(id))?;
        self.emit_game(LibraryChangedReason::Update, id);
        if favorite_changed {
            for listener in self.favorite_listeners.all() {
                // A listener's failure is its own.
                let _ = catch_panic(|| listener(id));
            }
        }
        Ok(game)
    }

    /// A favourite taken from a paired PC (streaming/favorites_sync.rs): set with that change's time (`at_ms`, on
    /// this PC's clock; 0 = a favourite never changed since the sync came, kept without a time). Not a change of the
    /// user's here: on_user_favorite is not called. False for an unknown game.
    pub fn set_synced_favorite(&self, id: &str, favorite: bool, at_ms: i64) -> bool {
        let mut changed = false;
        let game = self.store.patch(id, |g| {
            changed = g.favorite != favorite;
            g.favorite = favorite;
            g.favorite_at = if at_ms > 0 { iso_of(at_ms) } else { None };
        });
        if game.is_none() {
            return false;
        }
        if changed {
            self.emit_game(LibraryChangedReason::Update, id);
        }
        true
    }

    /// Follow the games a store's client has hidden. Only a change on the store's side moves `hidden`: a game newly
    /// hidden there is hidden here, one shown again there is shown here. In between, the user's own choice here
    /// stands.
    pub fn sync_store_hidden(
        &self,
        source: SourceId,
        hidden_external_ids: &HashSet<String>,
    ) -> usize {
        let mut changed = 0;
        self.store.transaction(|d| {
            for game in d.games.values_mut().filter(|g| g.source == source) {
                let hidden = hidden_external_ids.contains(&game.external_id);
                if hidden == game.hidden_by_store.unwrap_or(false) {
                    continue;
                }
                if game.hidden != hidden {
                    changed += 1;
                }
                game.hidden = hidden;
                game.hidden_by_store = hidden.then_some(true);
            }
        });
        if changed > 0 {
            self.emit_changed(LibraryChangedReason::Update, None);
        }
        changed
    }

    /// Hand one kind back to the art pipeline. `update_game` merges `customMedia`, so it cannot remove a kind.
    pub fn clear_custom_media(&self, id: &str, kind: MediaKind) -> anyhow::Result<Game> {
        let game = self
            .store
            .patch(id, |g| {
                if let Some(custom_media) = g.user.custom_media.as_mut() {
                    custom_media.shift_remove(&kind);
                    if custom_media.is_empty() {
                        g.user.custom_media = None;
                    }
                }
            })
            .ok_or_else(|| unknown_game(id))?;
        self.emit_game(LibraryChangedReason::Update, id);
        Ok(game)
    }

    /// The folder's programs found on request (Find programs in the game folder, providers/manual.rs find_programs):
    /// the game's scan-found launch options. Store entries stay; the user's own (user.launch) are not touched.
    pub fn set_launch_options(
        &self,
        id: &str,
        scan_options: Vec<LaunchOption>,
    ) -> anyhow::Result<Game> {
        let game = self
            .store
            .patch(id, |g| {
                let kept = g.launch_options.take().unwrap_or_default();
                let next: Vec<LaunchOption> = kept
                    .into_iter()
                    .filter(|o| o.source == LaunchOptionSource::Store)
                    .chain(
                        scan_options
                            .into_iter()
                            .filter(|o| o.source == LaunchOptionSource::Scan),
                    )
                    .collect();
                g.launch_options = (!next.is_empty()).then_some(next);
            })
            .ok_or_else(|| unknown_game(id))?;
        self.emit_game(LibraryChangedReason::Update, id);
        Ok(game)
    }

    /// Merge play state imported from another frontend (ES-DE gamelists): flags are only ever turned on, counters
    /// and dates only grow, and the preferred emulator is only set when the user has not chosen one here.
    pub fn apply_imported_state(&self, id: &str, state: ImportedState) -> Option<Game> {
        let mut changed = false;
        let game = self.store.patch(id, |g| {
            if state.favorite == Some(true) && !g.favorite {
                g.favorite = true;
                changed = true;
            }
            if state.hidden == Some(true) && !g.hidden {
                g.hidden = true;
                changed = true;
            }
            if let Some(play_count) = state.play_count.filter(|n| *n > g.play_count) {
                g.play_count = play_count;
                changed = true;
            }
            if let Some(minutes) = state.playtime_minutes.filter(|n| *n > g.playtime_minutes) {
                g.playtime_minutes = minutes;
                changed = true;
            }
            if is_later(&state.last_played, &g.last_played) {
                g.last_played = state.last_played;
                changed = true;
            }
            if truthy(&state.emulator_id).is_some() && truthy(&g.user.emulator_id).is_none() {
                g.user.emulator_id = state.emulator_id;
                changed = true;
            }
        });
        if game.is_some() && changed {
            self.emit_game(LibraryChangedReason::Import, id);
        }
        game
    }

    /// A ROM converted to another file (Settings › Convert): its record moves to the new file's id, with everything
    /// on it (play time, sessions, favourite, title, metadata, art). `media_url` maps each media URL to the moved
    /// folder's (None: they stay as they are). The next scan fills in the launch details. None when there is nothing
    /// to move (not a ROM, the new file already a game of its own, or the same id).
    pub fn rekey_rom(
        &self,
        from_id: &str,
        external_id: &str,
        rom_path: &str,
        media_url: Option<Arc<dyn Fn(&str) -> String + Send + Sync>>,
    ) -> Option<String> {
        let old = self
            .store
            .get_game(from_id)
            .filter(|old| old.source == SourceId::Rom)?;
        let to_id = make_game_id(SourceId::Rom, external_id, &old.platform_id);
        if to_id == from_id || self.store.get_game(&to_id).is_some() {
            return None;
        }
        // PORT-NOTE: the record is read again in the transaction that moves it (TS: one thread), so what another
        // thread writes to it in between (a landed cover, a session's end) moves along.
        let rekeyed = self.store.transaction(|d| {
            let Some(mut moved) = d.games.get(from_id).cloned() else {
                return false;
            };
            if d.games.contains_key(&to_id) {
                return false;
            }
            moved.id = to_id.clone();
            moved.external_id = external_id.to_string();
            moved.rom_path = Some(rom_path.to_string());
            moved.installed = true;
            moved.install_size = None;
            // The new file is not what the old one was (a PS3 disc folder made into an ISO): its folder flags go, or
            // Convert would still offer folder conversions. The rescan that follows a conversion sets them again for a
            // result that is a folder (it merges what it finds into the record).
            if let Some(extra) = moved.extra.as_mut() {
                for key in ["directory", "ps3Kind", PS3_HDD_EXTRA, "gameFolder"] {
                    extra.shift_remove(key);
                }
            }
            if let Some(media_url) = &media_url {
                let media = &mut moved.media;
                let single = [
                    &mut media.cover,
                    &mut media.hero,
                    &mut media.logo,
                    &mut media.icon,
                    &mut media.video,
                ];
                for url in single
                    .into_iter()
                    .flatten()
                    .chain(media.screenshots.iter_mut().flatten())
                {
                    *url = media_url(url);
                }
            }
            d.games.shift_remove(from_id);
            d.games.insert(to_id.clone(), moved);
            d.keep_for_moved_game(from_id, &to_id);
            true
        });
        if !rekeyed {
            return None;
        }
        self.sessions.rekey(from_id, &to_id);
        self.events.emit(library_moved(from_id, &to_id));
        self.emit_game(LibraryChangedReason::Scan, &to_id);
        Some(to_id)
    }

    /// A ROM game's disc image went to the Recycle Bin for its recompilation (recomp/image_offer.rs): the card stays
    /// (play time, art, favourite) and starts the recompilation; its ROM path and measured size go, so nothing that
    /// works on ROM files acts on it. Returns the game, or None when it is not a ROM of this PC. `at`: None = now.
    pub fn mark_rom_removed(&self, id: &str, recomp_id: &str, at: Option<&str>) -> Option<Game> {
        self.store
            .get_game(id)
            .filter(|current| current.source == SourceId::Rom && current.remote.is_none())?;
        let at = at.map_or_else(now_iso, str::to_string);
        let game = self.store.patch(id, |g| {
            let before = g.rom_removed.take();
            let rom_path = g
                .rom_path
                .take()
                .or_else(|| before.as_ref().map(|removed| removed.rom_path.clone()))
                .unwrap_or_default();
            let launch_rom_path = match &g.launch {
                LaunchSpec::Emulator { rom_path, .. } if !rom_path.is_empty() => {
                    Some(rom_path.clone())
                }
                _ => before
                    .as_ref()
                    .and_then(|removed| removed.launch_rom_path.clone())
                    .filter(|path| !path.is_empty()),
            };
            let install_size = g
                .install_size
                .take()
                .or_else(|| before.and_then(|removed| removed.install_size));
            g.rom_removed = Some(GameRomRemoved {
                at,
                recomp_id: recomp_id.to_string(),
                rom_path,
                // Kept so Restore (the recompilation's test run failed) puts the card back exactly as it was.
                launch_rom_path,
                install_size,
            });
            // Its launch names no file either (a rescan that finds the image again restores the launch from the scan).
            if let LaunchSpec::Emulator { rom_path, .. } = &mut g.launch {
                rom_path.clear();
            }
        });
        if game.is_some() {
            self.emit_game(LibraryChangedReason::Update, id);
        }
        game
    }

    /// The disc image mark_rom_removed recorded as gone is back at its path (Restore after the recompilation's test
    /// run, recomp/service.rs): an ordinary ROM card again, with its ROM path, launch and size as before. Returns the
    /// game, or None when it was not kept for a recompilation.
    pub fn restore_rom_removed(&self, id: &str) -> Option<Game> {
        self.store.get_game(id).filter(|current| {
            current.rom_removed.is_some()
                && current.source == SourceId::Rom
                && current.remote.is_none()
        })?;
        let game = self.store.patch(id, |g| {
            let Some(removed) = g.rom_removed.take() else {
                return;
            };
            if !removed.rom_path.is_empty() {
                g.rom_path = Some(removed.rom_path.clone());
            }
            if removed.install_size.is_some() {
                g.install_size = removed.install_size;
            }
            if let LaunchSpec::Emulator { rom_path, .. } = &mut g.launch {
                if rom_path.is_empty() {
                    *rom_path = removed.launch_rom_path.unwrap_or(removed.rom_path);
                }
            }
        });
        if game.is_some() {
            self.emit_game(LibraryChangedReason::Update, id);
        }
        game
    }

    pub fn remove_game(&self, id: &str) {
        if self.store.remove(id) {
            self.emit_game(LibraryChangedReason::Remove, id);
        }
    }

    /// A card for a recompilation whose original game is not in the library (shared recomp_play recomp_only_key): a
    /// ROM card of the original's system with no game file (not installed), so Play starts the recompilation. Its id
    /// comes from the recompilation title, so the same game gets the same card back. None when that card is already
    /// there.
    pub fn add_recomp_game(&self, input: AddRecompGameInput) -> Option<Game> {
        let external_id = format!("Recompilations/{}", input.title_key);
        let id = make_game_id(SourceId::Rom, &external_id, &input.platform_id);
        if self.store.get_game(&id).is_some() {
            return None;
        }
        let mut game = recomp_card(id, external_id, input.platform_id, input.title, now_iso());
        game.metadata.recomp = Some(input.recomp);
        game.extra = Some(IndexMap::from([(
            "recompOnly".to_string(),
            Value::from(input.title_key),
        )]));
        let game = self.store.upsert(game);
        self.emit_game(LibraryChangedReason::Scan, &game.id);
        Some(game)
    }

    /// A recompilation the user added from the recompilations browser (Add to library): its own card, not installed,
    /// kept until the user removes it (whatever else is in the library). Its text comes from the catalog (the
    /// scrapers would look the project's name up as a game). The existing card when it is there already.
    pub fn add_recomp_entry_game(&self, input: AddRecompEntryGameInput) -> Game {
        let external_id = format!("Recompilations/added/{}", input.recomp_id);
        let id = make_game_id(SourceId::Rom, &external_id, &input.platform_id);
        if let Some(existing) = self.store.get_game(&id) {
            return existing;
        }
        let now = now_iso();
        let mut game = recomp_card(id, external_id, input.platform_id, input.title, now.clone());
        game.favorite = input.favorite;
        game.favorite_at = input.favorite.then_some(now);
        game.metadata.recomp = Some(input.recomp);
        game.metadata.description = Some(input.description).filter(|text| !text.is_empty());
        game.metadata.developers = Some(input.developer)
            .filter(|name| !name.is_empty())
            .map(|name| vec![name]);
        game.metadata_status = GameMetadataStatus::Done;
        game.extra = Some(IndexMap::from([(
            "recompAdded".to_string(),
            Value::from(input.recomp_id),
        )]));
        let game = self.store.upsert(game);
        self.emit_game(LibraryChangedReason::Scan, &game.id);
        game
    }

    /// A recompilation's own card whose original game is now in the library: its play history (sessions, play time,
    /// plays, last played, favourite) moves to the original's card and the recompilation's card goes. False when
    /// either card is missing.
    pub fn absorb_game(&self, from_id: &str, into_id: &str) -> bool {
        let both = self
            .store
            .read(|d| d.games.contains_key(from_id) && d.games.contains_key(into_id));
        if from_id == into_id || !both {
            return false;
        }
        // PORT-NOTE: the card is read in the transaction that takes it out (TS: one thread), so no play time another
        // thread adds to it in between is lost.
        let absorbed = self.store.transaction(|d| {
            if !d.games.contains_key(into_id) {
                return false;
            }
            let Some(from) = d.games.shift_remove(from_id) else {
                return false;
            };
            let Some(into) = d.games.get_mut(into_id) else {
                return false;
            };
            into.playtime_minutes += from.playtime_minutes;
            into.play_count += from.play_count;
            if is_later(&from.last_played, &into.last_played) {
                into.last_played = from.last_played;
            }
            if from.favorite && !into.favorite {
                into.favorite = true;
                if truthy(&from.favorite_at).is_some() {
                    into.favorite_at = from.favorite_at;
                }
            }
            if from.completed == Some(true) && into.completed != Some(true) {
                into.completed = Some(true);
            }
            // The player's own settings on the card go along where the original has none (its custom art stays behind:
            // it lives in the card's own image folder).
            let user = from.user;
            let target = &mut into.user;
            if truthy(&user.title_override).is_some() && truthy(&target.title_override).is_none() {
                target.title_override = user.title_override;
            }
            if let Some(notes) = truthy(&user.notes) {
                let joined = match truthy(&target.notes) {
                    Some(own) => format!("{own}\n\n{notes}"),
                    None => notes.to_string(),
                };
                target.notes = Some(joined);
            }
            if user.performance.is_some() && target.performance.is_none() {
                target.performance = user.performance;
            }
            let has_songs =
                |list: &Option<Vec<String>>| list.as_ref().is_some_and(|songs| !songs.is_empty());
            if has_songs(&user.playlist) && !has_songs(&target.playlist) {
                target.playlist = user.playlist;
            }
            if user.metadata_edits.is_some() && target.metadata_edits.is_none() {
                target.metadata_edits = user.metadata_edits;
            }
            true
        });
        if !absorbed {
            return false;
        }
        self.sessions.rekey(from_id, into_id);
        self.events.emit(library_moved(from_id, into_id));
        self.emit_game(LibraryChangedReason::Update, into_id);
        true
    }

    /// Merge scraped metadata/media into a game. Fields already present are only replaced when `overwrite`;
    /// `metadata.sources` is merged unless `replace_sources` (a user-chosen match drops the previous match's ids).
    pub fn apply_metadata(
        &self,
        id: &str,
        update: ApplyMetadataUpdate,
        options: impl Into<Option<ApplyMetadataOptions>>,
    ) -> anyhow::Result<Game> {
        let options = options.into().unwrap_or_default();
        let overwrite = options.overwrite.unwrap_or(false);
        let replace_sources = options.replace_sources.unwrap_or(false);
        let ApplyMetadataUpdate {
            title,
            metadata,
            media,
            status,
        } = update;
        let game = self
            .store
            .patch(id, |g| {
                if let Some(title) = title.filter(|title| !title.is_empty()) {
                    if overwrite || g.title.is_empty() {
                        g.sort_title = sort_title(&title);
                        g.title = title;
                    }
                }
                if let Some(mut metadata) = metadata {
                    let sources = metadata.sources.take();
                    apply_fields(&mut g.metadata, metadata, overwrite);
                    if replace_sources {
                        g.metadata.sources = Some(sources.unwrap_or_default());
                    } else if let Some(sources) = sources {
                        g.metadata
                            .sources
                            .get_or_insert_with(IndexMap::new)
                            .extend(sources);
                    }
                    g.metadata.updated_at = Some(now_iso());
                }
                if let Some(media) = media {
                    apply_media(g, media, overwrite);
                }
                if let Some(status) = status {
                    g.metadata_status = status;
                }
            })
            .ok_or_else(|| unknown_game(id))?;
        if !options.quiet.unwrap_or(false) {
            self.emit_game(options.reason.unwrap_or_default().into(), id);
        }
        Ok(game)
    }

    /// Remove one metadata field (a recompilation that no longer fits the game, a stale flag); quiet: no
    /// `library:changed`. `key`: the field's name in library.json ('recomp', 'scrapeMissed', ...).
    pub fn clear_metadata_field(
        &self,
        id: &str,
        key: &str,
        options: impl Into<Option<ClearMetadataFieldOptions>>,
    ) -> bool {
        let present = self.store.read(|d| {
            d.games
                .get(id)
                .is_some_and(|game| has_field(&game.metadata, key))
        });
        if !present {
            return false;
        }
        self.store.patch(id, |g| clear_field(&mut g.metadata, key));
        let options = options.into().unwrap_or_default();
        if !options.quiet.unwrap_or(false) {
            self.emit_game(LibraryChangedReason::Metadata, id);
        }
        true
    }

    /// Set the measured install size of several games in one write and one `library:changed` (install_size.rs measures
    /// a whole library after a scan). `items`: (game id, size). Unchanged sizes are skipped; returns the ids that
    /// changed.
    pub fn set_install_sizes(&self, items: &[(String, GameInstallSize)]) -> Vec<String> {
        let mut changed: Vec<String> = Vec::new();
        for (id, size) in items {
            let known = self
                .store
                .read(|d| d.games.get(id).map(|game| game.install_size.clone()));
            let Some(current) = known else {
                continue;
            };
            let same = current.filter(|current| {
                current.bytes == size.bytes
                    && current.how == size.how
                    && current.path == size.path
                    && current.unmeasurable.unwrap_or(false) == size.unmeasurable.unwrap_or(false)
            });
            // Nothing new: no write at all. A re-walk with the same result only moves measuredAt (the week starts
            // again), written quietly.
            if same.as_ref().is_some_and(|current| {
                current.how == GameInstallSizeHow::Store || current.measured_at == size.measured_at
            }) {
                continue;
            }
            #[cfg(test)]
            self.size_writes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.store.patch(id, |g| {
                g.install_size = Some(size.clone());
            });
            if same.is_none() {
                changed.push(id.clone());
            }
        }
        if !changed.is_empty() {
            self.emit_changed(LibraryChangedReason::Update, Some(changed.clone()));
        }
        changed
    }

    /// Forget a game's measured size (the recompilation it was played from, and measured by, is gone). Announced when
    /// it had one; returns whether it did.
    pub fn clear_install_size(&self, id: &str) -> bool {
        let measured = self
            .store
            .read(|d| d.games.get(id).is_some_and(|g| g.install_size.is_some()));
        if !measured {
            return false;
        }
        self.store.patch(id, |g| {
            g.install_size = None;
        });
        self.emit_game(LibraryChangedReason::Update, id);
        true
    }

    /// Forget the achievement counts of `ids` (and the RetroAchievements match, which only the counts use): the
    /// account they came from was signed out. Quiet; returns the ids that changed for the caller to announce.
    pub fn clear_achievements(&self, ids: &[String], source_key: Option<&str>) -> Vec<String> {
        let source_key = source_key.filter(|key| !key.is_empty());
        let mut changed: Vec<String> = Vec::new();
        for id in ids {
            self.store.patch(id, |g| {
                let sources = g.metadata.sources.as_ref();
                let matched = source_key.filter(|key| {
                    sources
                        .and_then(|sources| sources.get(*key))
                        .is_some_and(|value| !value.is_empty())
                });
                if g.metadata.achievements.is_none() && matched.is_none() {
                    return;
                }
                g.metadata.achievements = None;
                if let (Some(key), Some(sources)) = (matched, g.metadata.sources.as_mut()) {
                    sources.shift_remove(key);
                }
                changed.push(id.clone());
            });
        }
        changed
    }

    /// Set several media URLs in one transaction and one `library:changed` (the cover lane lands hundreds of
    /// covers; one event per cover would make the UI refetch the snapshot continuously). An item's `source`
    /// is recorded as `metadata.sources['art:<kind>']` for the detail panel's attribution and `quality` as
    /// `metadata.sources['art:<kind>:quality']` ('small' for a 300x450 cover the full lane may still upgrade;
    /// 'full' clears the marker), all in the same transaction (ARCHITECTURE.md §4.6 "Art pipeline"). A kind the
    /// user has custom art for is left alone, as `apply_metadata` does: the download may have been in flight when
    /// the user chose the file. A negative item (`missing`) only records the URL under `art:<kind>:missing`.
    /// Returns the ids of the games that changed; with `quiet` the caller announces them itself.
    pub fn set_media_batch(
        &self,
        items: &[MediaBatchItem],
        options: impl Into<Option<SetMediaBatchOptions>>,
    ) -> Vec<String> {
        let options = options.into().unwrap_or_default();
        let mut touched: IndexSet<String> = IndexSet::new();
        self.store.transaction(|d| {
            for item in items {
                let Some(g) = d.games.get_mut(&item.game_id) else {
                    continue;
                };
                if item.kind == MediaKind::Screenshot || has_custom_media(g, item.kind) {
                    continue;
                }
                if apply_batch_item(g, item) {
                    touched.insert(item.game_id.clone());
                }
            }
        });
        let touched: Vec<String> = touched.into_iter().collect();
        if !touched.is_empty() && !options.quiet.unwrap_or(false) {
            self.emit_changed(LibraryChangedReason::Metadata, Some(touched.clone()));
        }
        touched
    }

    /// Set the metadata status of many games in one transaction and one `library:changed` (an enqueue of thousands).
    pub fn set_metadata_status_batch(&self, ids: &[String], status: GameMetadataStatus) {
        let mut touched: Vec<String> = Vec::new();
        self.store.transaction(|d| {
            for id in ids {
                let Some(g) = d.games.get_mut(id) else {
                    continue;
                };
                if g.metadata_status == status {
                    continue;
                }
                g.metadata_status = status;
                touched.push(id.clone());
            }
        });
        if !touched.is_empty() {
            self.emit_changed(LibraryChangedReason::Metadata, Some(touched));
        }
    }

    /// Set (or clear with None) one media URL regardless of what is there.
    pub fn set_media(&self, id: &str, kind: MediaKind, url: Option<&str>) -> Option<Game> {
        let game = self.store.patch(id, |g| {
            if let Some(slot) = media_slot_mut(&mut g.media, kind) {
                *slot = url.filter(|url| !url.is_empty()).map(str::to_string);
            }
        });
        if game.is_some() {
            self.emit_game(LibraryChangedReason::Metadata, id);
        }
        game
    }

    pub fn begin_session(&self, game_id: &str) -> ActiveSession {
        let started_at = now_iso();
        let session = self.sessions.start(game_id, &started_at);
        self.store.patch(game_id, |g| {
            g.last_played = Some(started_at.clone());
            g.play_count += 1;
        });
        self.events
            .emit(PlayOutEvent::SessionStarted(SessionStartedPayload {
                game_id: game_id.to_string(),
                started_at: started_at.clone(),
            }));
        self.emit_game(LibraryChangedReason::Session, game_id);
        ActiveSession {
            session_id: session.id,
            game_id: game_id.to_string(),
            started_at,
        }
    }

    /// End a session. `minutes` is the tracker's measured play time (sum of poll gaps, sleep gaps discarded); without
    /// it the wall-clock difference is used.
    pub fn end_session(&self, active: &ActiveSession, minutes: Option<i64>) {
        let ended = Utc::now();
        let ended_at = ended.to_rfc3339_opts(SecondsFormat::Millis, true);
        let minutes = minutes.unwrap_or_else(|| {
            let ms = date_parse_ms(&active.started_at)
                .map_or(0, |started| ended.timestamp_millis() - started);
            // `Math.round`: halves go up.
            ((ms as f64 / 60_000.0 + 0.5).floor() as i64).max(0)
        });
        self.sessions.end(&active.session_id, &ended_at, minutes);
        self.store.patch(&active.game_id, |g| {
            g.playtime_minutes += minutes;
        });
        self.events
            .emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
                game_id: active.game_id.clone(),
                started_at: active.started_at.clone(),
                ended_at,
                minutes,
            }));
        self.emit_game(LibraryChangedReason::Session, &active.game_id);
    }

    pub fn get_sessions(&self, game_id: &str) -> Vec<PlaySession> {
        self.sessions.for_game(game_id)
    }

    /// Every play session kept (this PC's and those taken from paired PCs), oldest first.
    pub fn all_sessions(&self) -> Vec<PlaySession> {
        self.sessions.all()
    }

    /// Whether a play session of this id is (or was) kept here: the play time sync's de-duplication.
    pub fn has_session(&self, id: &str) -> bool {
        self.sessions.has(id)
    }

    /// Play sessions played on another PC (streaming/playtime_sync.rs), each ended, for a game of this PC: stored with
    /// `from` (that PC) and `syncedAt` (now), and counted in the game's play time, play count and last played. A
    /// session already here (by id), of an unknown game or not ended is skipped, so the same session sent again counts
    /// once. A session of a store's copy (`store`) taken by this PC's copy of that store adds no minutes: that store's
    /// account total (storePlaytimeMinutes) already counts them. One `library:changed` for the batch; no `session:`
    /// events (nothing was played here). Returns how many were added.
    pub fn add_synced_sessions(&self, sessions: &[SyncedSession], from: &str) -> usize {
        let synced_at = now_iso();
        let known: Vec<PlaySession> = self.store.read(|d| {
            sessions
                .iter()
                .filter(|s| !s.ended_at.is_empty() && d.games.contains_key(&s.game_id))
                .map(|s| PlaySession {
                    id: s.id.clone(),
                    game_id: s.game_id.clone(),
                    started_at: s.started_at.clone(),
                    ended_at: Some(s.ended_at.clone()),
                    minutes: s.minutes.max(0),
                    from: Some(from.to_string()),
                    synced_at: Some(synced_at.clone()),
                    store: s.store.clone().filter(|store| !store.is_empty()),
                    unknown: Default::default(),
                })
                .collect()
        });
        let added = self.sessions.add(&known);
        if added.is_empty() {
            return 0;
        }
        let mut touched: IndexSet<String> = IndexSet::new();
        for s in &added {
            self.store.patch(&s.game_id, |g| {
                if s.store.as_deref() != Some(g.source.as_str()) {
                    g.playtime_minutes += s.minutes;
                }
                g.play_count += 1;
                let later = match truthy(&g.last_played) {
                    None => true,
                    Some(last) => matches!(
                        (date_parse_ms(&s.started_at), date_parse_ms(last)),
                        (Some(started), Some(last)) if started > last
                    ),
                };
                if later {
                    g.last_played = Some(s.started_at.clone());
                }
            });
            touched.insert(s.game_id.clone());
        }
        self.emit_changed(
            LibraryChangedReason::Session,
            Some(touched.into_iter().collect()),
        );
        added.len()
    }

    /// When games of this PC were last played on a paired PC that cannot send their sessions
    /// (streaming/recency_relay.rs: a store game the host does not offer): each game's last played becomes `at_ms`
    /// (this PC's clock) when that is later than the one it has. Its play time and play count are not touched, and no
    /// session is kept. An unknown game or a time that is none is skipped. One `library:changed` for the batch.
    /// Returns how many games changed.
    pub fn set_synced_last_played(&self, entries: &[SyncedLastPlayed]) -> usize {
        let mut touched: Vec<String> = Vec::new();
        for SyncedLastPlayed { id, at_ms } in entries {
            if *at_ms <= 0 {
                continue;
            }
            // PORT-NOTE: a time too large to be a date is skipped like one that is none (the original threw).
            let Some(at) = iso_of(*at_ms) else {
                continue;
            };
            let known = self
                .store
                .read(|d| d.games.get(id).map(|game| game.last_played.clone()));
            let Some(last_played) = known else {
                continue;
            };
            let before = truthy(&last_played).and_then(date_parse_ms);
            if before.is_some_and(|before| before >= *at_ms) {
                continue;
            }
            let patched = self.store.patch(id, |g| {
                g.last_played = Some(at);
            });
            if patched.is_some() {
                touched.push(id.clone());
            }
        }
        let count = touched.len();
        if count > 0 {
            self.emit_changed(LibraryChangedReason::Update, Some(touched));
        }
        count
    }

    pub fn source_state(&self, id: SourceId) -> SourceState {
        self.store.source_state(id.as_str())
    }

    pub fn set_source_state(&self, id: SourceId, state: SourceStatePatch) {
        self.store.set_source_state(id.as_str(), state);
    }
}

/// merge_scan's update of a game the library has.
fn update_scanned(existing: &mut Game, s: &ScannedGame) {
    existing.title = s.title.clone();
    existing.sort_title = sort_title(&s.title);
    existing.platform_id = s.platform_id.clone();
    existing.installed = true;
    if s.install_dir.is_some() {
        existing.install_dir = s.install_dir.clone();
    }
    if s.exe_path.is_some() {
        existing.exe_path = s.exe_path.clone();
    }
    if s.rom_path.is_some() {
        existing.rom_path = s.rom_path.clone();
    }
    // Its file is back (restored from the Recycle Bin): an ordinary ROM card again.
    if truthy(&s.rom_path).is_some() {
        existing.rom_removed = None;
    }
    existing.launch = s.launch.clone();
    existing.tracking = s.tracking.clone();
    // Launch options: replaced when the scan reports them (an empty list removes them), kept when it does not (a
    // manual game's installed check). The user's own (user.launch) are never touched by scans.
    if let Some(launch_options) = &s.launch_options {
        existing.launch_options = (!launch_options.is_empty()).then(|| launch_options.clone());
    }
    if s.launch_options.is_some() || s.launch_name.is_some() {
        existing.launch_name = truthy(&s.launch_name).map(str::to_string);
    }
    if s.store_playtime_minutes.is_some() {
        existing.store_playtime_minutes = s.store_playtime_minutes;
    }
    if is_later(&s.last_played, &existing.last_played) {
        existing.last_played = s.last_played.clone();
    }
    merge_extra(&mut existing.extra, &s.extra);
    if let Some(metadata) = &s.metadata {
        if existing.metadata_status == GameMetadataStatus::None {
            fill_missing_fields(&mut existing.metadata, metadata);
        }
    }
}

/// merge_scan's record of a game the library does not have.
fn new_scanned(id: String, s: &ScannedGame, now: String) -> Game {
    Game {
        installed: true,
        install_dir: s.install_dir.clone(),
        exe_path: s.exe_path.clone(),
        rom_path: s.rom_path.clone(),
        launch_options: s.launch_options.clone().filter(|list| !list.is_empty()),
        launch_name: s.launch_name.clone().filter(|name| !name.is_empty()),
        store_playtime_minutes: s.store_playtime_minutes,
        last_played: s.last_played.clone(),
        metadata: s.metadata.clone().unwrap_or_default(),
        extra: s.extra.clone(),
        ..blank_game(
            id,
            s.source,
            s.external_id.clone(),
            s.platform_id.clone(),
            s.title.clone(),
            s.launch.clone(),
            s.tracking.clone(),
            now,
        )
    }
}

/// merge_owned's update of a game the library has.
fn update_owned(existing: &mut Game, o: &OwnedGame) {
    existing.owned = Some(true);
    if !existing.installed && !o.title.is_empty() {
        existing.title = o.title.clone();
        existing.sort_title = sort_title(&o.title);
    }
    // `None < Some(..)`: a total the record lacks is taken, a lower one never is.
    if existing.store_playtime_minutes < o.store_playtime_minutes {
        existing.store_playtime_minutes = o.store_playtime_minutes;
    }
    if is_later(&o.last_played_at, &existing.last_played) {
        existing.last_played = o.last_played_at.clone();
    }
    // The store's own date (Steam's "Date Added to Library") replaces the day PlayOut first saw the game.
    if let Some(acquired_at) = truthy(&o.acquired_at) {
        existing.added_at = acquired_at.to_string();
    }
    merge_extra(&mut existing.extra, &o.extra);
    if existing.metadata_status == GameMetadataStatus::None {
        seed_metadata(existing, o);
    }
}

/// The store's art URLs of the kinds `game` lacks.
fn collect_media(game: &Game, o: &OwnedGame, remote_media: &mut Vec<RemoteMediaImport>) {
    for (kind, url) in [
        (MediaKind::Cover, &o.cover_url),
        (MediaKind::Hero, &o.hero_url),
        (MediaKind::Logo, &o.logo_url),
        (MediaKind::Icon, &o.icon_url),
    ] {
        let Some(url) = truthy(url) else {
            continue;
        };
        if has_media(game, kind) || has_custom_media(game, kind) {
            continue;
        }
        // A URL that answered 404 in an earlier run is not asked again (every launch re-imports the owned list).
        if missing_art_urls(game, kind)
            .iter()
            .any(|known| known == url)
        {
            continue;
        }
        remote_media.push(RemoteMediaImport {
            game_id: game.id.clone(),
            kind,
            url: url.to_string(),
        });
    }
}

/// apply_metadata's media: a kind the user has custom art for is left alone, one already there is only replaced when
/// `overwrite`.
fn apply_media(g: &mut Game, mut media: GameMedia, overwrite: bool) {
    for kind in [
        MediaKind::Cover,
        MediaKind::Hero,
        MediaKind::Logo,
        MediaKind::Icon,
        MediaKind::Video,
    ] {
        let Some(url) = media_slot_mut(&mut media, kind).and_then(Option::take) else {
            continue;
        };
        if kind != MediaKind::Video && has_custom_media(g, kind) {
            continue;
        }
        if overwrite || !has_media(g, kind) {
            if let Some(slot) = media_slot_mut(&mut g.media, kind) {
                *slot = Some(url);
            }
        }
    }
    if let Some(screenshots) = media.screenshots {
        if overwrite || g.media.screenshots.as_ref().is_none_or(Vec::is_empty) {
            g.media.screenshots = Some(screenshots);
        }
    }
}

/// One item of set_media_batch written to its game; whether the game changed.
fn apply_batch_item(g: &mut Game, item: &MediaBatchItem) -> bool {
    let art = format!("art:{}", item.kind.as_str());
    let missing_key = format!("{art}:missing");
    let mut changed = false;
    if let Some(missing) = truthy(&item.missing) {
        let mut known = missing_art_urls(g, item.kind);
        if !known.iter().any(|url| url == missing) {
            known.push(missing.to_string());
            let from = known.len().saturating_sub(MISSING_URLS_KEPT);
            g.metadata
                .sources
                .get_or_insert_with(IndexMap::new)
                .insert(missing_key.clone(), known[from..].join(" "));
            changed = true;
        }
    }
    let Some(url) = truthy(&item.url) else {
        return changed;
    };
    if let Some(slot) = media_slot_mut(&mut g.media, item.kind) {
        if slot.as_deref() != Some(url) {
            *slot = Some(url.to_string());
            changed = true;
        }
    }
    let source = truthy(&item.source);
    let has_memo = g
        .metadata
        .sources
        .as_ref()
        .and_then(|sources| sources.get(&missing_key))
        .is_some_and(|memo| !memo.is_empty());
    if source.is_none() && item.quality.is_none() && !has_memo {
        return changed;
    }
    let sources = g.metadata.sources.get_or_insert_with(IndexMap::new);
    let quality_key = format!("{art}:quality");
    if let Some(source) = source {
        sources.insert(art, source.to_string());
    }
    match item.quality {
        Some(MediaBatchItemQuality::Small) => {
            sources.insert(quality_key, "small".to_string());
        }
        Some(MediaBatchItemQuality::Full) => {
            sources.shift_remove(&quality_key);
        }
        None => {}
    }
    // Landed art outranks the memo of URLs that failed before it.
    sources.shift_remove(&missing_key);
    true
}

/// A recompilation's card: a ROM of the original's system with no file.
fn recomp_card(
    id: String,
    external_id: String,
    platform_id: String,
    title: String,
    now: String,
) -> Game {
    let launch = LaunchSpec::Emulator {
        system_id: platform_id.clone(),
        rom_path: String::new(),
        emulator_id: None,
    };
    blank_game(
        id,
        SourceId::Rom,
        external_id,
        platform_id,
        title,
        launch,
        TrackingSpec::Spawned,
        now,
    )
}

/// The user has touched the record: a favourite, a completed mark, a hidden flag, a renamed title, custom art or a
/// preferred copy must survive an import.
fn has_user_state(game: &Game) -> bool {
    game.favorite
        || game.completed == Some(true)
        || game.user.preferred_copy == Some(true)
        // Hidden here while the store does not, or shown here while the store hides it: the user's own choice.
        || game.hidden != game.hidden_by_store.unwrap_or(false)
        || truthy(&game.user.title_override).is_some()
        || game
            .user
            .custom_media
            .as_ref()
            .is_some_and(|media| media.values().any(|file| !file.is_empty()))
}

/// The ids install_launch_spec reads of an owned game (its external id trimmed).
struct OwnedIds<'a> {
    external_id: &'a str,
    extra: Option<&'a IndexMap<String, Value>>,
}

impl IdSource for OwnedIds<'_> {
    fn external_id(&self) -> &str {
        self.external_id
    }

    fn extra(&self) -> Option<&IndexMap<String, Value>> {
        self.extra
    }
}

/// `extra[key]` when it is a string.
fn extra_text<'a>(extra: &'a Option<IndexMap<String, Value>>, key: &str) -> Option<&'a str> {
    extra.as_ref()?.get(key)?.as_str()
}

/// An existing record of the source that is the same game under another id: its `extra.contentIds` (the EA
/// provider's `;`-joined list from installerdata.xml) names the owned game's content id, or both carry the same
/// `eaOfferId`. Only installed records qualify, so two owned-only records never fold into each other.
fn find_alias<'a>(
    aliases: &'a HashMap<String, String>,
    external_id: &str,
    o: &OwnedGame,
) -> Option<&'a String> {
    aliases.get(&format!("content:{external_id}")).or_else(|| {
        let offer_id = extra_text(&o.extra, "eaOfferId").filter(|id| !id.is_empty())?;
        aliases.get(&format!("offer:{offer_id}"))
    })
}

/// The ids of a source's installed records keyed by every other id they answer to (`content:<id>`, `offer:<id>`).
fn alias_index(games: &IndexMap<String, Game>, source: SourceId) -> HashMap<String, String> {
    let mut index: HashMap<String, String> = HashMap::new();
    for g in games.values().filter(|g| g.source == source && g.installed) {
        if let Some(content_ids) = extra_text(&g.extra, "contentIds") {
            for id in content_ids.split(';') {
                index
                    .entry(format!("content:{id}"))
                    .or_insert_with(|| g.id.clone());
            }
        }
        if let Some(offer_id) = extra_text(&g.extra, "eaOfferId") {
            index
                .entry(format!("offer:{offer_id}"))
                .or_insert_with(|| g.id.clone());
        }
    }
    index
}

/// Release date, developer and publisher from the store listing, only while no scraper has run.
fn seed_metadata(game: &mut Game, o: &OwnedGame) {
    let metadata = &mut game.metadata;
    if truthy(&o.release_date).is_some() && truthy(&metadata.release_date).is_none() {
        metadata.release_date = o.release_date.clone();
    }
    for (names, name) in [
        (&mut metadata.developers, &o.developer),
        (&mut metadata.publishers, &o.publisher),
    ] {
        if let Some(name) = truthy(name) {
            if names.as_ref().is_none_or(Vec::is_empty) {
                *names = Some(vec![name.to_string()]);
            }
        }
    }
}
