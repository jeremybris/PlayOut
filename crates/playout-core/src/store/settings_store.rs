//! The settings, in settings.json (port of `src/main/store/settings-store.ts`).

use std::path::PathBuf;
use std::sync::LazyLock;

use async_trait::async_trait;
use playout_shared::api::Unsubscribe;
use playout_shared::defaults::{default_settings, SETTINGS_VERSION};
use playout_shared::types::{Settings, SettingsPatch};
use regex::Regex;
use tracing::error;

use super::bounded::FlushableStore;
use super::json_store::{JsonStore, JsonStoreOptions};
use super::settings_schema::normalize_settings;
use crate::util::object::deep_merge_typed;

static MOBYGAMES_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""mobygames"\s*:"#).expect("valid regex"));

pub struct SettingsStore {
    file: PathBuf,
    store: JsonStore<Settings>,
}

impl SettingsStore {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        let file = file.into();
        SettingsStore {
            store: JsonStore::new(
                JsonStoreOptions::new(file.clone(), default_settings)
                    // Every field is validated on load and repaired from defaults when malformed
                    // (settings_schema.rs).
                    .normalize(|raw| normalize_settings(&raw)),
            ),
            file,
        }
    }

    pub async fn load(&self) -> anyhow::Result<Settings> {
        let settings = self.store.load().await?;
        // Loading drops fields the app no longer has (the MobyGames API key) but does not write the file: write
        // it once now, so a removed service's key does not stay on disk.
        let text = match tokio::fs::read(&self.file).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        };
        if MOBYGAMES_KEY.is_match(&text) {
            self.store.replace(settings.clone());
        }
        Ok(settings)
    }

    pub fn get(&self) -> Settings {
        self.store.get()
    }

    /// Deep-merge a patch. Callers validate the patch first (the IPC handlers: parse_settings_patch).
    // PORT-NOTE: takes the patch owned or borrowed (`update(patch)` and `update(&patch)` both work): callers
    // written at the same time used both.
    pub fn update(&self, patch: impl std::borrow::Borrow<SettingsPatch>) -> Settings {
        let patch: &SettingsPatch = patch.borrow();
        let patch_json = serde_json::to_value(patch).map_err(anyhow::Error::from);
        // Read, merged and put back in one step (under the store's lock), as it was on JS's one thread: two updates
        // at the same time must not lose each other's change.
        self.store.set(|current| {
            // Merged as JSON, as TS's deepMerge did: records (`library.sources`, `emulators.overrides` ...) merge
            // key by key, where the typed patch's `apply_to` would replace the whole field.
            match patch_json.and_then(|patch| deep_merge_typed(&*current, &patch)) {
                Ok(next) => *current = next,
                Err(err) => {
                    // Not reachable with a validated patch; whole fields are laid over rather than nothing.
                    error!(target: "store", "settings patch could not be merged as JSON: {err:#}");
                    patch.apply_to(current);
                }
            }
            current.version = SETTINGS_VERSION;
            current.input.deadzone = current.input.deadzone.clamp(0.0, 0.9);
            // `Math.round` of TS: recentCount is a whole number in its type here.
            current.ui.recent_count = current.ui.recent_count.clamp(4, 40);
        })
    }

    /// Direct mutation for replace semantics (deleting keys from records).
    pub fn mutate(&self, mutator: impl FnOnce(&mut Settings)) -> Settings {
        self.store.set(mutator)
    }

    pub fn on_change(&self, listener: impl Fn(&Settings) + Send + Sync + 'static) -> Unsubscribe {
        self.store.on_change(listener)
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
impl FlushableStore for SettingsStore {
    async fn try_flush(&self) -> bool {
        SettingsStore::try_flush(self).await
    }
}
