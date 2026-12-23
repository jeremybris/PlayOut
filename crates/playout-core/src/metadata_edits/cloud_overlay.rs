//! Port of `src/main/metadata-edits/cloud-overlay.ts`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use playout_shared::api::Unsubscribe;
use playout_shared::metadata_edit::MetadataEdit;
use serde_json::Value;
use tracing::error;

use super::schema::safe_parse_metadata_edit;

/// Hears the keys that were added, changed or removed.
pub type CloudOverlayListener = Arc<dyn Fn(&[String]) + Send + Sync>;

type Listeners = Mutex<Vec<(u64, CloudOverlayListener)>>;

/// The metadata cloud's corrections in memory: game key (shared metadata_edit game_metadata_key) -> fields. The
/// library lays them over the scraped metadata (LibraryService.view) below the user's own edits. The cloud
/// part fills it (from the cached and downloaded all.json) and reflects the owner's own publishes at once with `set`.
/// Every entry is validated: a malformed one is dropped, never shown.
///
/// PORT-NOTE: shared as an `Arc`, so every method takes `&self` and the entries sit behind a lock. Listeners are
/// called after the lock is released.
pub struct MetadataCloudOverlay {
    entries: RwLock<IndexMap<String, MetadataEdit>>,
    listeners: Arc<Listeners>,
    next_listener: AtomicU64,
}

impl Default for MetadataCloudOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl MetadataCloudOverlay {
    pub fn new() -> Self {
        MetadataCloudOverlay {
            entries: RwLock::new(IndexMap::new()),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_listener: AtomicU64::new(0),
        }
    }

    /// The cloud's fields for a game key; None when it has none.
    pub fn get(&self, key: Option<&str>) -> Option<MetadataEdit> {
        match key {
            Some(key) if !key.is_empty() => self.entries.read().get(key).cloned(),
            _ => None,
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.entries.read().contains_key(key)
    }

    pub fn size(&self) -> usize {
        self.entries.read().len()
    }

    pub fn keys(&self) -> Vec<String> {
        self.entries.read().keys().cloned().collect()
    }

    /// A copy of every entry (key -> fields).
    pub fn all(&self) -> IndexMap<String, MetadataEdit> {
        self.entries.read().clone()
    }

    /// Replace every entry (a new all.json: `{ <key>: fields }`). Listeners hear the keys that were added, changed or
    /// removed; nothing when it is the same. Returns those keys.
    ///
    /// PORT-NOTE: takes any `(key, value)` pairs, so an `IndexMap<String, Value>` and a `serde_json::Map` both go in
    /// by reference.
    pub fn replace_all<'a>(
        &self,
        games: impl IntoIterator<Item = (&'a String, &'a Value)>,
    ) -> Vec<String> {
        let mut next: IndexMap<String, MetadataEdit> = IndexMap::new();
        for (key, raw) in games {
            // `key.length`: UTF-16 code units.
            if key.is_empty() || key.encode_utf16().count() > 300 {
                continue;
            }
            if let Some(edit) = safe_parse_metadata_edit(raw) {
                if !edit.is_empty() {
                    next.insert(key.clone(), edit);
                }
            }
        }
        let mut changed: Vec<String> = Vec::new();
        {
            let mut entries = self.entries.write();
            for (key, edit) in &next {
                if entries.get(key) != Some(edit) {
                    changed.push(key.clone());
                }
            }
            for key in entries.keys() {
                if !next.contains_key(key) {
                    changed.push(key.clone());
                }
            }
            *entries = next;
        }
        if !changed.is_empty() {
            self.notify(&changed);
        }
        changed
    }

    /// Set one game's entry (None, null or an empty edit removes it). Returns whether anything changed.
    pub fn set(&self, key: &str, fields: Option<&Value>) -> bool {
        if key.is_empty() {
            return false;
        }
        let edit = match fields {
            None | Some(Value::Null) => None,
            Some(fields) => safe_parse_metadata_edit(fields),
        };
        {
            let mut entries = self.entries.write();
            match edit {
                Some(edit) if !edit.is_empty() => {
                    if entries.get(key) == Some(&edit) {
                        return false;
                    }
                    entries.insert(key.to_string(), edit);
                }
                _ => {
                    if entries.shift_remove(key).is_none() {
                        return false;
                    }
                }
            }
        }
        self.notify(&[key.to_string()]);
        true
    }

    pub fn on_change(&self, listener: impl Fn(&[String]) + Send + Sync + 'static) -> Unsubscribe {
        let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
        self.listeners.lock().push((id, Arc::new(listener)));
        let listeners = Arc::downgrade(&self.listeners);
        Box::new(move || {
            if let Some(listeners) = listeners.upgrade() {
                listeners.lock().retain(|(other, _)| *other != id);
            }
        })
    }

    fn notify(&self, keys: &[String]) {
        let listeners: Vec<CloudOverlayListener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            // A listener that fails does not keep the others from hearing (the original's try / catch).
            if crate::main_process::catch_panic(|| listener(keys)).is_err() {
                error!("metadata cloud listener failed");
            }
        }
    }
}
