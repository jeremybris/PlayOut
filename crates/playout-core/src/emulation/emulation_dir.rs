use std::path::{Path, PathBuf};
use std::sync::Arc;

use playout_shared::api::Unsubscribe;
use playout_shared::pc_saves::PC_SAVES_FOLDER;
use playout_shared::recomp::RECOMP_SAVES_FOLDER;
use playout_shared::types::{LibrarySettingsPatch, Settings, SettingsPatch};

use crate::emulation::emulation_folders::ADDED_ROM_SYSTEMS;
use crate::emulation::emulation_location::comparable;
use crate::emulation::generated_folders::{
    generate_folders, generate_folders_at, GeneratedFolderKind, GeneratedFolders,
};
use crate::emulation::ps3_hdd::ensure_ps3_hdd;
use crate::logger::Logger;
use crate::store::settings_store::SettingsStore;
use crate::util::paths::lexical_normalize;

async fn is_directory(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|stats| stats.is_dir())
}

/// Node's `path.join(a, b)`: joined and normalized (the platform's separator throughout).
fn join(a: &Path, b: &str) -> PathBuf {
    lexical_normalize(a.join(b))
}

/// A path as the settings file holds it.
fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A settings value the TS code treats as set (not null, not '').
fn set(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| !value.is_empty())
}

fn library_patch(library: LibrarySettingsPatch) -> SettingsPatch {
    SettingsPatch {
        library: Some(library),
        ..Default::default()
    }
}

/// The Emulation folder of a settings file that names none: in PlayOut's data folder, where older PlayOut versions
/// made it. Kept for those installs (never moved silently); a new install names Documents\Emulation instead
/// (main_process.rs), and the Emulation folder may not be put in the data folder any more (emulation_location.rs).
pub fn default_emulation_dir(user_data: impl AsRef<Path>) -> PathBuf {
    join(user_data.as_ref(), "Emulation")
}

/// The Emulation folder in use: the one the user chose, else PlayOut's own.
pub fn emulation_dir_of(settings: &Settings, user_data: impl AsRef<Path>) -> PathBuf {
    // `??`: only null falls back (an empty text is kept as it is).
    match &settings.library.emulation_dir {
        Some(dir) => PathBuf::from(dir),
        None => default_emulation_dir(user_data),
    }
}

/// The ROM folder: always the roms folder of the Emulation folder in use (there is no separate ROM folder setting).
pub fn roms_root_of(settings: &Settings, user_data: impl AsRef<Path>) -> PathBuf {
    join(&emulation_dir_of(settings, user_data), "roms")
}

/// The settings as this module reads and writes them (`{ get(): Settings; update(patch): unknown }`): the settings
/// store, or a test's own.
pub trait EmulationDirSettings: Send + Sync {
    fn get(&self) -> Settings;
    fn update(&self, patch: SettingsPatch);
}

/// The same, with the store's change listeners (`onChange(listener): () => void`).
pub trait RomsRootSyncSettings: EmulationDirSettings {
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe;
}

impl EmulationDirSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn update(&self, patch: SettingsPatch) {
        SettingsStore::update(self, patch);
    }
}

impl RomsRootSyncSettings for SettingsStore {
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        SettingsStore::on_change(self, move |settings: &Settings| listener(settings))
    }
}

#[derive(Clone)]
pub struct RomsRootSyncDeps {
    pub settings: Arc<dyn RomsRootSyncSettings>,
    pub user_data: PathBuf,
}

/// A settings file from before the ROM folder followed the Emulation folder can name its own ROM folder. When no
/// Emulation folder is chosen and that folder is named roms (in any case, as an ES-DE or EmuDeck setup's is), the
/// folder holding it becomes the Emulation folder, so the ROMs stay where they are and keep their cards. Any other
/// old ROM folder is left to the scan: its ROMs that are still there keep their cards (romsKeptOutsideRoot in
/// scan-service). Run once, at startup, before the sync: later on a different ROM folder only means the Emulation
/// folder just changed. Returns the Emulation folder it chose, or None.
pub fn adopt_old_roms_folder(deps: &RomsRootSyncDeps) -> Option<PathBuf> {
    let settings = deps.settings.get();
    let old = set(&settings.library.roms_root)?;
    if set(&settings.library.emulation_dir).is_some()
        || old == text(&roms_root_of(&settings, &deps.user_data))
    {
        return None;
    }
    let old_path = Path::new(old);
    let name = old_path.file_name()?.to_string_lossy().to_lowercase();
    if name != "roms" {
        return None;
    }
    // Node's dirname of a bare name is '.'.
    let emulation_dir = match old_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    deps.settings.update(library_patch(LibrarySettingsPatch {
        emulation_dir: Some(Some(text(&emulation_dir))),
        ..Default::default()
    }));
    Some(emulation_dir)
}

/// Keeps settings.library.romsRoot (which the scans, launches, streaming and the renderer read) equal to the
/// Emulation folder's roms folder: once now, and again whenever the settings change (a moved or chosen Emulation
/// folder, or an old settings file's own ROM folder). It only writes when the two differ, so its own update does not
/// loop. Returns the function that stops it.
pub fn keep_roms_root_in_sync(deps: RomsRootSyncDeps) -> Unsubscribe {
    adopt_old_roms_folder(&deps);
    let sync: Arc<dyn Fn(&Settings) + Send + Sync> = {
        let store = deps.settings.clone();
        let user_data = deps.user_data.clone();
        Arc::new(move |settings: &Settings| {
            let want = text(&roms_root_of(settings, &user_data));
            if settings.library.roms_root.as_deref() != Some(want.as_str()) {
                store.update(library_patch(LibrarySettingsPatch {
                    roms_root: Some(Some(want)),
                    ..Default::default()
                }));
            }
        })
    };
    sync(&deps.settings.get());
    deps.settings.on_change(sync)
}

pub struct EnsureEmulationDirDeps {
    pub settings: Arc<dyn EmulationDirSettings>,
    pub user_data: PathBuf,
    pub system_ids: Vec<String>,
    pub log: Logger,
    /// The default Emulation folder (Documents\Emulation), made with every folder when it is the chosen one and
    /// missing (a new install sets it: main_process.rs). Any other chosen folder that is missing is left alone (a
    /// drive not plugged in).
    pub documents_default: Option<PathBuf>,
}

/// Updates and DLC with its console folders (and the PS3 HDD's folders in it), made where missing. The PS3 HDD of an
/// older PlayOut (roms\PS3 HDD) is not moved here: RPCS3's configure moves it and repoints vfs.yml in one step, when
/// RPCS3 is not running (configure.ts); until then PlayOut keeps using the old one (activePs3HddDir).
async fn updates_and_dlc(dir: &Path, log: &Logger) {
    if let Err(err) = ensure_ps3_hdd(dir).await {
        log.warn(format!(
            "Updates and DLC could not be made in {}: {err:#}",
            dir.display()
        ));
    }
}

/// The roms folders of systems PlayOut added later (roms\switch2, roms\ps5), made in an Emulation folder's roms
/// folder.
async fn added_rom_folders(dir: &Path, log: &Logger) {
    let roms = dir.join("roms");
    if !is_directory(&roms).await {
        return;
    }
    for id in ADDED_ROM_SYSTEMS {
        if let Err(err) = tokio::fs::create_dir_all(roms.join(id)).await {
            log.warn(format!(
                "roms\\{id} could not be made in {}: {err}",
                dir.display()
            ));
        }
    }
}

/// At launch: PlayOut's own Emulation folder is made (or completed: only missing folders are created) while no other
/// is chosen (its roms folder is the ROM folder: keep_roms_root_in_sync). A chosen folder is left as it is, but for
/// Updates and DLC, the Recompilations Saves folder and the roms folders of systems added later (switch2, ps5).
pub async fn ensure_default_emulation_dir(
    deps: EnsureEmulationDirDeps,
) -> Option<GeneratedFolders> {
    let settings = deps.settings.get();
    let chosen: Option<PathBuf> = set(&settings.library.emulation_dir).map(PathBuf::from);
    if let (Some(chosen), Some(documents_default)) = (
        &chosen,
        deps.documents_default
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty()),
    ) {
        if comparable(chosen) == comparable(documents_default) && !is_directory(chosen).await {
            match generate_folders_at(GeneratedFolderKind::Emulation, chosen, &deps.system_ids)
                .await
            {
                Ok(made) => deps.log.info(format!(
                    "Emulation folder: {} folder(s) created in {}",
                    made.created,
                    made.path.display()
                )),
                Err(err) => deps.log.warn(format!(
                    "Emulation folder {} could not be made: {err:#}",
                    chosen.display()
                )),
            }
        }
    }
    if let Some(chosen) = &chosen {
        // A chosen folder keeps what it has; only Updates and DLC (with the PS3 HDD) and the Recompilations Saves
        // and PC Saves folders are added when they are missing.
        if is_directory(chosen).await {
            updates_and_dlc(chosen, &deps.log).await;
            for folder in [RECOMP_SAVES_FOLDER, PC_SAVES_FOLDER] {
                if let Err(err) = tokio::fs::create_dir_all(chosen.join(folder)).await {
                    deps.log.warn(format!(
                        "{folder} could not be made in {}: {err}",
                        chosen.display()
                    ));
                }
            }
            added_rom_folders(chosen, &deps.log).await;
        }
        return None;
    }
    match generate_folders(
        GeneratedFolderKind::Emulation,
        &deps.user_data,
        &deps.system_ids,
    )
    .await
    {
        Ok(made) => {
            if made.created != 0 {
                deps.log.info(format!(
                    "Emulation folder: {} folder(s) created in {}",
                    made.created,
                    made.path.display()
                ));
            }
            Some(made)
        }
        Err(err) => {
            deps.log
                .warn(format!("Emulation folder could not be made: {err:#}"));
            None
        }
    }
}

/// What [`set_documents_on_first_start`] takes.
pub struct SetDocumentsOnFirstStartOptions {
    pub first_start: bool,
    pub settings: Arc<dyn EmulationDirSettings>,
    pub documents_default: PathBuf,
}

/// A new install (no settings file yet) names Documents\Emulation as its Emulation folder;
/// ensure_default_emulation_dir makes it (or adopts the one a reinstall finds there, with its favourites file). An
/// existing install keeps its folder: it is never moved without the user. Returns whether the setting was made.
pub fn set_documents_on_first_start(deps: SetDocumentsOnFirstStartOptions) -> bool {
    if !deps.first_start || set(&deps.settings.get().library.emulation_dir).is_some() {
        return false;
    }
    deps.settings.update(library_patch(LibrarySettingsPatch {
        emulation_dir: Some(Some(text(&deps.documents_default))),
        ..Default::default()
    }));
    true
}
