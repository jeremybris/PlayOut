use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::defaults::default_settings;
use playout_shared::types::{LibrarySettingsPatch, Settings, SettingsPatch};

use super::emulation_dir::{
    adopt_old_roms_folder, emulation_dir_of, ensure_default_emulation_dir, keep_roms_root_in_sync,
    roms_root_of, EmulationDirSettings, EnsureEmulationDirDeps, RomsRootSyncDeps,
    RomsRootSyncSettings,
};
use crate::logger::Logger;
use crate::util::paths::lexical_normalize;

fn user_data_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-userdata-")
        .tempdir()
        .unwrap()
}

/// Node's `path.join`.
fn join(parts: &[&str]) -> PathBuf {
    let mut path = PathBuf::new();
    for part in parts {
        path.push(part);
    }
    lexical_normalize(path)
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

type Listener = Arc<dyn Fn(&Settings) + Send + Sync>;

/// A settings store like SettingsStore: every update tells the listeners, even an update made inside one.
pub(super) struct TestSettings {
    current: Mutex<Settings>,
    listeners: Arc<Mutex<Vec<(u64, Listener)>>>,
    next_listener: AtomicU64,
    pub(super) updates: AtomicUsize,
}

impl TestSettings {
    pub(super) fn updates(&self) -> usize {
        self.updates.load(Ordering::SeqCst)
    }
}

impl EmulationDirSettings for TestSettings {
    fn get(&self) -> Settings {
        self.current.lock().clone()
    }

    fn update(&self, patch: SettingsPatch) {
        self.updates.fetch_add(1, Ordering::SeqCst);
        let next = {
            let mut current = self.current.lock();
            if let Some(library) = &patch.library {
                library.apply_to(&mut current.library);
            }
            current.clone()
        };
        // Outside the locks: a listener may update again.
        let listeners: Vec<Listener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener(&next);
        }
    }
}

impl RomsRootSyncSettings for TestSettings {
    fn on_change(&self, listener: Listener) -> Unsubscribe {
        let id = self.next_listener.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().push((id, listener));
        let listeners = self.listeners.clone();
        Box::new(move || listeners.lock().retain(|(other, _)| *other != id))
    }
}

/// The default settings with these library fields laid over them.
pub(super) fn settings_with(library: LibrarySettingsPatch) -> Arc<TestSettings> {
    let mut current = default_settings();
    library.apply_to(&mut current.library);
    Arc::new(TestSettings {
        current: Mutex::new(current),
        listeners: Arc::new(Mutex::new(Vec::new())),
        next_listener: AtomicU64::new(0),
        updates: AtomicUsize::new(0),
    })
}

fn none() -> LibrarySettingsPatch {
    LibrarySettingsPatch::default()
}

fn with_emulation_dir(dir: impl AsRef<Path>) -> LibrarySettingsPatch {
    LibrarySettingsPatch {
        emulation_dir: Some(Some(text(dir))),
        ..Default::default()
    }
}

fn with_roms_root(dir: impl AsRef<Path>) -> LibrarySettingsPatch {
    LibrarySettingsPatch {
        roms_root: Some(Some(text(dir))),
        ..Default::default()
    }
}

fn library(patch: LibrarySettingsPatch) -> SettingsPatch {
    SettingsPatch {
        library: Some(patch),
        ..Default::default()
    }
}

fn ensure_deps(
    settings: &Arc<TestSettings>,
    user_data: &Path,
    system_ids: &[&str],
) -> EnsureEmulationDirDeps {
    EnsureEmulationDirDeps {
        settings: settings.clone(),
        user_data: user_data.to_path_buf(),
        system_ids: system_ids.iter().map(|id| id.to_string()).collect(),
        log: Logger::silent(),
        documents_default: None,
    }
}

fn sync_deps(settings: &Arc<TestSettings>, user_data: &Path) -> RomsRootSyncDeps {
    RomsRootSyncDeps {
        settings: settings.clone(),
        user_data: user_data.to_path_buf(),
    }
}

/// `(await fs.readdir(dir)).sort()`.
fn names_sorted(dir: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// --- the Emulation folder ---------------------------------------------------

#[test]
fn is_playouts_own_unless_one_is_chosen() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    assert_eq!(
        emulation_dir_of(&settings_with(none()).get(), user_data),
        user_data.join("Emulation")
    );
    assert_eq!(
        text(emulation_dir_of(
            &settings_with(with_emulation_dir("E:/Emulation")).get(),
            user_data
        )),
        "E:/Emulation"
    );
}

#[tokio::test]
async fn is_made_at_launch_the_rom_folder_is_left_to_keep_roms_root_in_sync() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    let settings = settings_with(none());
    let made = ensure_default_emulation_dir(ensure_deps(&settings, user_data, &["ps2"])).await;
    assert_eq!(
        made.map(|made| made.path),
        Some(user_data.join("Emulation"))
    );
    let emulation = user_data.join("Emulation");
    assert!(emulation.join("bios").join("ps3").exists());
    assert!(emulation.join("roms").join("ps2").exists());
    assert!(emulation
        .join("Updates and DLC")
        .join("PS3")
        .join("dev_hdd0")
        .join("game")
        .exists());
    assert!(emulation.join("Updates and DLC").join("Switch").exists());
    assert!(emulation.join("Updates and DLC").join("Xbox360").exists());
    assert!(!emulation.join("roms").join("PS3 HDD").exists());
    assert_eq!(settings.get().library.roms_root, None);
}

#[tokio::test]
async fn leaves_a_set_rom_folder_and_a_chosen_emulation_folder_alone() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    let mine = user_data.join("Mine");
    let chosen = settings_with(with_emulation_dir(&mine));
    assert_eq!(
        ensure_default_emulation_dir(ensure_deps(&chosen, user_data, &[])).await,
        None
    );
    assert!(!user_data.join("Emulation").exists());
    // A chosen folder that exists only gets Updates and DLC, Recompilations Saves and PC Saves (one that is missing
    // is not made).
    assert!(!mine.exists());
    std::fs::create_dir(&mine).unwrap();
    ensure_default_emulation_dir(ensure_deps(&chosen, user_data, &["ps2"])).await;
    assert_eq!(
        names_sorted(&mine),
        ["PC Saves", "Recompilations Saves", "Updates and DLC"]
    );
    assert_eq!(
        names_sorted(mine.join("Updates and DLC")),
        ["PS3", "Switch", "Xbox360"]
    );
    assert!(mine
        .join("Updates and DLC")
        .join("PS3")
        .join("dev_hdd0")
        .join("home")
        .join("00000001")
        .exists());
    // A chosen folder with a roms folder gets the roms folders of systems added later.
    std::fs::create_dir_all(mine.join("roms").join("snes")).unwrap();
    ensure_default_emulation_dir(ensure_deps(&chosen, user_data, &["ps2"])).await;
    assert_eq!(names_sorted(mine.join("roms")), ["ps5", "snes", "switch2"]);
    let kept = settings_with(with_roms_root("D:/roms"));
    ensure_default_emulation_dir(ensure_deps(&kept, user_data, &[])).await;
    assert_eq!(kept.get().library.roms_root.as_deref(), Some("D:/roms"));
}

#[tokio::test]
async fn leaves_an_old_roms_ps3_hdd_where_it_is_at_start_up_and_still_makes_updates_and_dlc() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    let mine = user_data.join("Mine");
    let own = user_data.join("Emulation");
    let file = Path::new("dev_hdd0")
        .join("game")
        .join("BLUS30443")
        .join("PARAM.SFO");
    for emulation in [&mine, &own] {
        let hdd = emulation.join("roms").join("PS3 HDD");
        std::fs::create_dir_all(hdd.join("dev_hdd0").join("game").join("BLUS30443")).unwrap();
        std::fs::write(hdd.join(&file), "update").unwrap();
    }
    ensure_default_emulation_dir(ensure_deps(
        &settings_with(with_emulation_dir(&mine)),
        user_data,
        &[],
    ))
    .await;
    ensure_default_emulation_dir(ensure_deps(&settings_with(none()), user_data, &[])).await;
    for dir in [&mine, &own] {
        assert_eq!(
            std::fs::read_to_string(dir.join("roms").join("PS3 HDD").join(&file)).unwrap(),
            "update"
        );
        assert!(!dir.join("roms").join("PS3 HDD.playout-old").exists());
        assert_eq!(
            names_sorted(dir.join("Updates and DLC")),
            ["PS3", "Switch", "Xbox360"]
        );
        let ps3 = dir.join("Updates and DLC").join("PS3").join("dev_hdd0");
        assert_eq!(names_sorted(ps3.join("game")), Vec::<String>::new());
        assert!(ps3.join("home").join("00000001").exists());
    }
}

// --- the ROM folder ---------------------------------------------------------

#[test]
fn is_the_emulation_folders_roms_folder() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    assert_eq!(
        roms_root_of(&settings_with(none()).get(), user_data),
        user_data.join("Emulation").join("roms")
    );
    assert_eq!(
        text(roms_root_of(
            &settings_with(with_emulation_dir("E:/Emulation")).get(),
            user_data
        )),
        text(join(&["E:/Emulation", "roms"]))
    );
}

#[test]
fn is_set_at_startup_over_an_old_settings_files_own_rom_folder() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    let own = text(join(&[&text(user_data), "Emulation", "roms"]));
    let store = settings_with(with_roms_root("D:/My ROMs"));
    let _ = keep_roms_root_in_sync(sync_deps(&store, user_data));
    assert_eq!(store.get().library.roms_root.as_deref(), Some(own.as_str()));
    let fresh = settings_with(none());
    let _ = keep_roms_root_in_sync(sync_deps(&fresh, user_data));
    assert_eq!(fresh.get().library.roms_root.as_deref(), Some(own.as_str()));
}

#[test]
fn follows_the_emulation_folder_when_it_is_chosen_or_set_back_to_default_without_looping() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    let own = text(join(&[&text(user_data), "Emulation", "roms"]));
    let store = settings_with(none());
    let stop = keep_roms_root_in_sync(sync_deps(&store, user_data));
    assert_eq!(store.updates(), 1);
    store.update(library(with_emulation_dir("E:/Emulation")));
    assert_eq!(
        store.get().library.roms_root,
        Some(text(join(&["E:/Emulation", "roms"])))
    );
    // The user's update and the sync's own one; the sync's own update finds nothing to change.
    assert_eq!(store.updates(), 3);
    store.update(library(LibrarySettingsPatch {
        emulation_dir: Some(None),
        ..Default::default()
    }));
    assert_eq!(store.get().library.roms_root.as_deref(), Some(own.as_str()));
    // Another setting changing writes nothing more.
    store.update(library(LibrarySettingsPatch {
        show_hidden: Some(true),
        ..Default::default()
    }));
    assert_eq!(store.updates(), 6);
    // A ROM folder written by anything else is put back.
    store.update(library(with_roms_root("D:/elsewhere")));
    assert_eq!(store.get().library.roms_root.as_deref(), Some(own.as_str()));
    stop();
    store.update(library(with_emulation_dir("F:/Emu")));
    assert_eq!(store.get().library.roms_root.as_deref(), Some(own.as_str()));
}

// --- an old settings file's own ROM folder ----------------------------------

#[test]
fn named_roms_any_case_makes_the_folder_holding_it_the_emulation_folder_so_the_roms_stay_put() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    let old = text(join(&["C:/Users/Me/Desktop", "Roms"]));
    let store = settings_with(with_roms_root(&old));
    let _ = keep_roms_root_in_sync(sync_deps(&store, user_data));
    assert_eq!(
        store.get().library.emulation_dir,
        Some(text(join(&["C:/Users/Me/Desktop"])))
    );
    // The same folder (Windows paths compare without case).
    assert_eq!(
        store.get().library.roms_root.unwrap().to_lowercase(),
        old.to_lowercase()
    );
}

#[test]
fn is_left_to_the_scan_when_it_is_named_otherwise_or_an_emulation_folder_is_chosen() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    let other = settings_with(with_roms_root("D:/My ROMs"));
    assert_eq!(adopt_old_roms_folder(&sync_deps(&other, user_data)), None);
    assert_eq!(other.get().library.emulation_dir, None);
    let chosen = settings_with(LibrarySettingsPatch {
        roms_root: Some(Some("D:/roms".to_string())),
        emulation_dir: Some(Some("E:/Emu".to_string())),
        ..Default::default()
    });
    assert_eq!(adopt_old_roms_folder(&sync_deps(&chosen, user_data)), None);
    assert_eq!(
        chosen.get().library.emulation_dir.as_deref(),
        Some("E:/Emu")
    );
    // Already the Default Emulation folder's roms folder: nothing to adopt.
    let current = settings_with(with_roms_root(join(&[
        &text(user_data),
        "Emulation",
        "roms",
    ])));
    assert_eq!(adopt_old_roms_folder(&sync_deps(&current, user_data)), None);
}

#[test]
fn is_adopted_only_at_startup_setting_the_emulation_folder_back_to_default_later_goes_to_default() {
    let tmp = user_data_dir();
    let user_data = tmp.path();
    let store = settings_with(none());
    let _ = keep_roms_root_in_sync(sync_deps(&store, user_data));
    store.update(library(with_emulation_dir("E:/Emulation")));
    store.update(library(LibrarySettingsPatch {
        emulation_dir: Some(None),
        ..Default::default()
    }));
    assert_eq!(store.get().library.emulation_dir, None);
    assert_eq!(
        store.get().library.roms_root,
        Some(text(join(&[&text(user_data), "Emulation", "roms"])))
    );
}
