//! What the uninstaller has PlayOut do before it deletes the program (`PlayOut.exe --uninstall-cleanup`, started by
//! build/installer-rust.nsh on a real uninstall, never on an update): put back what PlayOut changed in Windows, Steam
//! and RivaTuner, then delete everything PlayOut made on this PC.
//!
//! Without `--delete-personal-data` (the uninstaller's checkbox) the user's own data in `%APPDATA%\playout` stays:
//! library, favourites, tabs, settings, sign-ins, play time, artwork, save backups.
//!
//! Never deleted, whatever was chosen ([`sweep`]): the Emulation folder in use, wherever it is and whatever it is
//! called, every folder named `Emulation`, and every folder named `roms` that holds something. The emulators PlayOut
//! sets up are full of junctions into the Emulation folder: a link is only ever removed as a link.
//!
//! This is done here and not in the NSIS script because NSIS' `RMDir /r` follows junctions, and because the records of
//! what to put back are PlayOut's own files.
//!
//! PORT-NOTE: new. The original's uninstaller left all of this behind.

pub mod sweep;
mod system;

#[cfg(test)]
mod uninstall_tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use playout_shared::translate_vars;
use regex::Regex;
use serde_json::Value;

use self::sweep::{is_kept_name, sweep_all, Guard, Sweep};
use crate::emulation::emulation_move_service::JOURNAL_FILE;
use crate::favorites::favorites_file::{favorites_dir, pc_file_name};
use crate::host::{Host, PathName};
use crate::i18n::{set_main_language, t_main};
use crate::recomp::state::{parse_recomp_manifest, recomp_manifest_path, recomp_playout_dir};
use crate::services::held_files::{cleanup_hold_dirs, default_held_io, put_back};
use crate::util::fs::is_missing;

pub const CLEANUP_FLAG: &str = "--uninstall-cleanup";
/// Only look whether something runs from the folders that will be deleted.
const CHECK_FLAG: &str = "--check";
const PERSONAL_FLAG: &str = "--delete-personal-data";
/// Another PlayOut is installed on this PC and this is an old copy: only the folders beside this PlayOut.exe go. The
/// data folder, Windows' settings and the registry belong to the other one.
const COPY_FLAG: &str = "--only-this-copy";
/// No message box (a silent uninstall).
const QUIET_FLAG: &str = "--quiet";
const LANGUAGE_SWITCH: &str = "--language=";
/// Set by the uninstaller: the switch alone, typed or left in a shortcut, deletes nothing.
const CONFIRM_ENV: &str = "PLAYOUT_UNINSTALLING";
/// Tests of the real uninstaller: the user's folders are looked for under this one, and Windows, Steam and the registry
/// are left alone.
const SANDBOX_ENV: &str = "PLAYOUT_UNINSTALL_SANDBOX";

/// The exit codes the uninstaller reads (installer-rust.nsh).
pub mod exit {
    pub const OK: i32 = 0;
    /// Done, but something could not be deleted or put back (the user was told, unless `--quiet`).
    pub const LEFTOVERS: i32 = 3;
    /// `--check`: a program runs from a folder that will be deleted.
    pub const RUNNING: i32 = 10;
    /// Started without the uninstaller: nothing was done.
    pub const NOT_ASKED: i32 = 11;
}

/// The folders PlayOut downloads into, beside PlayOut.exe or (where that cannot be written) in its data folder.
pub const PROGRAM_FOLDERS: [&str; 4] = ["Emulators", "Recompilations", "VR Mods", "Upgrades"];

/// Entries of the data folder that hold nothing of the user's: downloads, caches, logs, and what the Electron version's
/// Chromium left. `Local State` is not one of them: it holds the key of the saved sign-ins.
const DISPOSABLE: &[&str] = &[
    "logs",
    "cache",
    "tools",
    "gmr-cache",
    "game-database",
    "install-sizes.json",
    "launchbox-players.json",
    "launchbox-players.json.failed",
    "launchbox-metadata.zip.part",
    "review-scores.json",
    "recomp-seen.json",
    "art-bench.json",
    "coop",
    "single-instance.lock",
    "single-instance.port",
    "lockfile",
    ".updaterId",
    "installs",
    "Cache",
    "Code Cache",
    "GPUCache",
    "GPUPersistentCache",
    "GrShaderCache",
    "ShaderCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "blob_storage",
    "Shared Dictionary",
    "Partitions",
    "Network",
    "Local Storage",
    "Session Storage",
    "DIPS",
    "DIPS-journal",
    "DIPS-wal",
    "Preferences",
    "declarative_performance_observer.db",
    "declarative_performance_observer.db-journal",
];

/// The same inside folders that also hold the user's own data.
const DISPOSABLE_INSIDE: &[&str] = &[
    "performance\\downloads",
    "streaming\\media-cache",
    "streaming\\offers",
    "streaming\\updates-catch-up.json",
    "streaming\\stream-launch.token",
    "streaming\\moonlight\\app",
    "streaming\\sunshine\\app",
    "PeerParty\\peerparty-data\\hooks",
    "PeerPartyOffline\\peerparty-data\\hooks",
];

/// PeerParty's program folders: everything in them is the program but the players' data.
const PEER_PARTY: [&str; 2] = ["PeerParty", "PeerPartyOffline"];
const PEER_PARTY_DATA: &str = "peerparty-data";

/// The user's own entries of the data folder, by name. Only read when the data folder is itself (or lies in) the
/// Emulation folder: only names known to be PlayOut's are deleted there.
const PERSONAL: &[&str] = &[
    "library.json",
    "settings.json",
    "sessions.json",
    "accounts.json",
    "igdb-login.json",
    "Local State",
    "library-tabs-sync.json",
    "playtime-sync.json",
    "recency-relay.json",
    "remote-metadata-edits.json",
    "recomp-added.json",
    "vr-mods.json",
    "pc-saves.json",
    "steam-dlc-plans.json",
    "coop-removed.json",
    "install-dir.json",
    "emulation-folder-offer.json",
    "save-copy-machine-id",
    "name-match-auto.json",
    "trim-games.json",
    "upgrades.json",
    "missing-art.json",
    "pc-save-backups",
    "PeerParty",
    "PeerPartyOffline",
    "streaming",
    "WebView",
    "media",
    "recomp-achievements",
    "retroachievements",
    "metadata-cloud",
    "performance",
    "overlay",
];

/// The records of what PlayOut changed outside itself, by the change they belong to: kept while it is not put back, so
/// that a PlayOut installed again still can. Deleted otherwise, whatever the checkbox says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unrestored {
    pub sleep: bool,
    pub controller_wake: bool,
    pub home_button: bool,
    pub power_profile: bool,
}

const RECORD_FOLDERS: [&str; 3] = ["sleep", "controller-wake", "home-button"];

/// Where everything is.
#[derive(Debug, Clone)]
pub struct Places {
    /// The folder of PlayOut.exe.
    pub install: PathBuf,
    /// `%APPDATA%\playout`
    pub user_data: PathBuf,
    pub local_app_data: PathBuf,
    pub temp: PathBuf,
    /// This PC's name (its favourites file).
    pub pc: String,
    /// Windows, Steam and the registry may be touched.
    pub system: bool,
}

impl Places {
    fn of(host: &dyn Host) -> Self {
        let install = host
            .exe_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let pc = crate::host::os::host_name();
        if let Some(root) = std::env::var_os(SANDBOX_ENV).filter(|root| !root.is_empty()) {
            let root = PathBuf::from(root);
            return Places {
                install,
                user_data: root.join("Roaming").join("playout"),
                local_app_data: root.join("Local"),
                temp: root.join("Temp"),
                pc,
                system: false,
            };
        }
        Places {
            install,
            user_data: host.path(PathName::UserData),
            local_app_data: dirs::data_local_dir()
                .unwrap_or_else(|| host.path(PathName::Temp).join("no-local-app-data")),
            temp: host.path(PathName::Temp),
            pc,
            system: cfg!(windows),
        }
    }

    /// The folders programs of PlayOut's may run from, which are about to go.
    pub fn deleted_roots(&self) -> Vec<PathBuf> {
        [&self.install, &self.user_data]
            .into_iter()
            .flat_map(|root| PROGRAM_FOLDERS.iter().map(|name| root.join(name)))
            .collect()
    }

    fn roots_of(&self, copy_only: bool) -> Vec<PathBuf> {
        let mut roots = self.deleted_roots();
        if copy_only {
            roots.truncate(PROGRAM_FOLDERS.len());
        }
        roots
    }

    /// PlayOut's own background tools (Sunshine, Moonlight, PeerParty, converters): ended, not asked about.
    pub fn tool_roots(&self) -> Vec<PathBuf> {
        ["streaming", "tools", "PeerParty", "PeerPartyOffline"]
            .iter()
            .map(|name| self.user_data.join(name))
            .collect()
    }
}

/// Whether the command line asks for the cleanup.
pub fn has_cleanup_flag(argv: &[String]) -> bool {
    argv.iter().any(|arg| arg == CLEANUP_FLAG)
}

/// The whole run; its exit code.
pub async fn run_cleanup(host: &Arc<dyn Host>, argv: &[String]) -> i32 {
    let has = |flag: &str| argv.iter().any(|arg| arg == flag);
    if std::env::var(CONFIRM_ENV).as_deref() != Ok("1") {
        return exit::NOT_ASKED;
    }
    if let Some(code) = argv
        .iter()
        .find_map(|arg| arg.strip_prefix(LANGUAGE_SWITCH))
    {
        set_main_language(code);
    }
    let places = Places::of(host.as_ref());
    let copy_only = has(COPY_FLAG);
    if places.system && !copy_only {
        // Before anything is asked: a paused game could not be closed.
        system::resume_paused(&places.user_data).await;
    }
    if has(CHECK_FLAG) {
        let running = system::programs_in(&places.roots_of(copy_only)).await;
        return if running.is_empty() {
            exit::OK
        } else {
            exit::RUNNING
        };
    }
    let notes = if copy_only {
        clean_up_copy(&places).await
    } else {
        clean_up(&places, has(PERSONAL_FLAG)).await
    };
    if notes.is_empty() {
        return exit::OK;
    }
    if !has(QUIET_FLAG) {
        // A long list would not fit on the screen.
        let shown: Vec<String> = notes.iter().take(12).map(|n| format!("• {n}")).collect();
        let text = t_main(
            "mainApp.uninstall.left",
            Some(&translate_vars! { "items" => shown.join("\n") }),
        );
        let _ =
            tokio::task::spawn_blocking(move || crate::host::os::show_error_box("PlayOut", &text))
                .await;
    }
    exit::LEFTOVERS
}

fn note(key: &str, name: &str, value: String) -> String {
    match name {
        "path" => t_main(key, Some(&translate_vars! { "path" => value })),
        _ => t_main(key, Some(&translate_vars! { "error" => value })),
    }
}

/// An old copy beside an installed PlayOut.
async fn clean_up_copy(places: &Places) -> Vec<String> {
    let mut notes = Vec::new();
    let emulation = read_emulation(&places.user_data).await;
    let mut paths = emulation.paths;
    settle_recompilations(
        places.install.join("Recompilations"),
        &mut notes,
        &mut paths,
    )
    .await;
    let mut targets = places.roots_of(true);
    targets.push(places.install.join("locales"));
    let guard = Guard::new(&paths, &[&places.install]);
    delete(targets, guard, Vec::new(), String::new(), &mut notes).await;
    notes
}

/// Delete `targets`; what could not be deleted goes into `notes`. `own_favorites`: this PC's file in one of `favorites`,
/// the one thing in an Emulation folder that may go.
async fn delete(
    targets: Vec<PathBuf>,
    guard: Guard,
    favorites: Vec<PathBuf>,
    own_favorites: String,
    notes: &mut Vec<String>,
) {
    let result: Sweep = tokio::task::spawn_blocking(move || {
        sweep_all(&targets, &guard, |path| {
            path.parent()
                .is_some_and(|dir| favorites.iter().any(|f| f == dir))
                && name_of(path) == own_favorites
        })
    })
    .await
    .unwrap_or_default();
    for path in &result.failed {
        notes.push(note(
            "mainApp.uninstall.notDeleted",
            "path",
            path.display().to_string(),
        ));
    }
}

/// Everything, in the order that matters: files set aside go back while their record is there, changes are undone while
/// their records are there, then the folders go. What could not be done, one line each.
pub async fn clean_up(places: &Places, personal: bool) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    // Read before settings.json goes.
    let emulation = read_emulation(&places.user_data).await;

    let mut kept_roots: Vec<PathBuf> = Vec::new();
    for root in [&places.install, &places.user_data] {
        let root = root.join("Recompilations");
        settle_recompilations(root, &mut notes, &mut kept_roots).await;
    }

    let unrestored = if places.system {
        system::end_programs(&places.tool_roots()).await;
        system::restore(places, &mut notes).await
    } else {
        Unrestored::default()
    };

    let mut guard_paths = emulation.paths.clone();
    guard_paths.extend(kept_roots);
    let guard = Guard::new(&guard_paths, &[&places.install, &places.user_data]);
    let inside_emulation = |root: &Path| guard.is_dropped(root);

    let mut targets: Vec<PathBuf> = places.deleted_roots();
    targets.extend(
        data_folder_targets(
            &places.user_data,
            personal,
            &unrestored,
            emulation.moving,
            emulation.unknown || inside_emulation(&places.user_data),
        )
        .await,
    );
    // The Electron version's. Any other folder beside PlayOut.exe is not PlayOut's: it stays.
    targets.push(places.install.join("locales"));
    targets.push(places.local_app_data.join("playout-updater"));
    targets.push(places.local_app_data.join("PlayOut").join("icon-extract"));
    targets.push(places.temp.join("playout-mock"));
    targets.extend(
        children(&places.temp)
            .await
            .into_iter()
            // Copies of GOG Galaxy's database (providers/gog_galaxy_hidden.rs), left by a run that was cut short.
            .filter(|path| name_of(path).starts_with("playout-galaxy-hidden-copy-")),
    );
    if personal {
        // The user's favourites are PlayOut's own file, named after this PC. Nothing else in the folder is touched.
        for dir in &emulation.folders {
            targets.push(favorites_dir(dir).join(pc_file_name(&places.pc)));
        }
    }

    let favorites: Vec<PathBuf> = emulation.folders.iter().map(favorites_dir).collect();
    let own_favorites = pc_file_name(&places.pc);
    delete(targets, guard, favorites, own_favorites, &mut notes).await;

    // Only when they are empty.
    let _ = tokio::fs::remove_dir(places.local_app_data.join("PlayOut")).await;
    let _ = tokio::fs::remove_dir(&places.user_data).await;

    if places.system {
        // The next installation goes to the folder that kept something (installer.nsh playoutChooseDir).
        let kept_beside = children(&places.install).await.iter().any(|path| {
            let name = name_of(path);
            is_kept_name(&name)
                || PROGRAM_FOLDERS
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(&name))
        });
        let mut roots = vec![places.install.clone()];
        roots.extend(places.deleted_roots());
        system::clean_registry(&roots, !kept_beside).await;
    }
    notes
}

/// The Emulation folder as the settings name it.
#[derive(Debug, Default)]
struct Emulation {
    /// The Emulation folders themselves.
    folders: Vec<PathBuf>,
    /// Every path never to touch.
    paths: Vec<PathBuf>,
    /// A move of it did not finish: its journal stays, with every folder it names.
    moving: bool,
    /// The settings cannot be read and nothing names the folder: only what is known to be PlayOut's goes.
    unknown: bool,
}

/// `"emulationDir": "..."` in a settings file that is cut short or damaged.
static NAMED_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""(emulationDir|romsRoot)"\s*:\s*("(?:[^"\\]|\\.)*")"#).expect("valid regex")
});

/// The folders a settings file names, by key. `None`: it is not there. The flag: it could be read whole.
async fn named_dirs(path: &Path) -> Option<(Vec<(String, PathBuf)>, bool)> {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(err) if is_missing(&err) => return None,
        Err(_) => return Some((Vec::new(), false)),
    };
    let whole =
        serde_json::from_slice::<Value>(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes));
    let dirs = match &whole {
        Ok(settings) => ["emulationDir", "romsRoot"]
            .iter()
            .filter_map(|key| {
                let dir = settings.get("library")?.get(key)?.as_str()?;
                Some((key.to_string(), PathBuf::from(dir)))
            })
            .collect(),
        Err(_) => NAMED_DIR
            .captures_iter(&String::from_utf8_lossy(&bytes))
            .filter_map(|c| {
                let dir: String = serde_json::from_str(&c[2]).ok()?;
                Some((c[1].to_string(), PathBuf::from(dir)))
            })
            .collect(),
    };
    Some((dirs, whole.is_ok()))
}

async fn read_emulation(user_data: &Path) -> Emulation {
    let mut out = Emulation::default();
    let mut damaged = false;
    // The last good copies are read too: a damaged settings.json must not lose the one name that protects the folder.
    for name in [
        "settings.json",
        "settings.json.bak",
        "settings.json.bak.1",
        "settings.json.bak.2",
        "settings.json.bak.3",
        "settings.json.bak.4",
    ] {
        let Some((dirs, whole)) = named_dirs(&user_data.join(name)).await else {
            continue;
        };
        damaged |= !whole;
        for (key, dir) in dirs {
            if !dir.is_absolute() || out.paths.contains(&dir) {
                continue;
            }
            if key == "emulationDir" {
                out.folders.push(dir.clone());
            }
            out.paths.push(dir);
        }
    }
    out.unknown = damaged && out.folders.is_empty();
    if out.folders.is_empty() {
        // The oldest installs (emulation_dir.rs default_emulation_dir).
        out.folders.push(user_data.join("Emulation"));
    }
    let journal = user_data.join(JOURNAL_FILE);
    if exists(&journal).await {
        out.moving = true;
        if let Some(value) = read_json(&journal).await {
            absolute_paths(&value, &mut out.paths);
        }
    }
    out
}

/// Every absolute path written in `value`.
fn absolute_paths(value: &Value, into: &mut Vec<PathBuf>) {
    match value {
        Value::String(text) if Path::new(text).is_absolute() => into.push(PathBuf::from(text)),
        Value::Array(items) => items.iter().for_each(|v| absolute_paths(v, into)),
        Value::Object(map) => map.values().for_each(|v| absolute_paths(v, into)),
        _ => {}
    }
}

/// What goes of the data folder.
async fn data_folder_targets(
    user_data: &Path,
    personal: bool,
    unrestored: &Unrestored,
    moving: bool,
    known_names_only: bool,
) -> Vec<PathBuf> {
    let kept_record = |name: &str| {
        (unrestored.sleep && name.eq_ignore_ascii_case("sleep"))
            || (unrestored.controller_wake && name.eq_ignore_ascii_case("controller-wake"))
            || (unrestored.home_button && name.eq_ignore_ascii_case("home-button"))
            || (unrestored.power_profile && name.eq_ignore_ascii_case("performance"))
            || (moving && name.eq_ignore_ascii_case(JOURNAL_FILE))
    };
    let listed = |list: &[&str], name: &str| list.iter().any(|n| n.eq_ignore_ascii_case(name));
    let mut out = Vec::new();
    for path in children(user_data).await {
        let name = name_of(&path);
        if kept_record(&name) || is_kept_name(&name) || listed(&PROGRAM_FOLDERS, &name) {
            continue;
        }
        // library.json.bak.2, library.json.1234.tmp: what the stores write beside their files.
        let stem = ["json", "JSON"]
            .iter()
            .find_map(|ext| {
                let at = name.find(&format!(".{ext}."))?;
                Some(&name[..at + 1 + ext.len()])
            })
            .unwrap_or(&name);
        let disposable = listed(DISPOSABLE, &name) || listed(&RECORD_FOLDERS, &name);
        let goes = if known_names_only {
            disposable || (personal && listed(PERSONAL, stem))
        } else {
            disposable || personal
        };
        if goes {
            out.push(path);
        }
    }
    if !personal {
        for inside in DISPOSABLE_INSIDE {
            out.push(
                inside
                    .split('\\')
                    .fold(user_data.to_path_buf(), |p, s| p.join(s)),
            );
        }
        for program in PEER_PARTY {
            out.extend(
                children(&user_data.join(program))
                    .await
                    .into_iter()
                    .filter(|path| !name_of(path).eq_ignore_ascii_case(PEER_PARTY_DATA)),
            );
        }
    }
    out
}

/// A Recompilations folder before it goes. What has to stay goes into `kept`.
async fn settle_recompilations(root: PathBuf, notes: &mut Vec<String>, kept: &mut Vec<PathBuf>) {
    put_held_files_back(&root, notes, kept).await;
    // An import of another launcher's folder that did not finish: the folder may be there in halves.
    if exists(&recomp_playout_dir(&root).join("import-journal.json")).await {
        notes.push(note(
            "mainApp.uninstall.importUnfinished",
            "path",
            root.display().to_string(),
        ));
        kept.push(root);
    }
}

/// Disc images PlayOut set aside for a test run (services/held_files.rs) go back where they were: the only record of
/// where that is goes with the Recompilations folder.
///
/// The record (`<root>\.playout`) goes into `kept` while a file is not back.
async fn put_held_files_back(root: &Path, notes: &mut Vec<String>, kept: &mut Vec<PathBuf>) {
    let file = recomp_manifest_path(root);
    // A damaged one is set aside as .bad (recomp/state.rs).
    let mut bad = file.clone().into_os_string();
    bad.push(".bad");
    let mut settled = true;
    for file in [file, PathBuf::from(bad)] {
        let text = match tokio::fs::read(&file).await {
            Ok(text) => String::from_utf8_lossy(&text).into_owned(),
            Err(err) if is_missing(&err) => continue,
            Err(_) => String::new(),
        };
        let Ok(manifest) = parse_recomp_manifest(&text) else {
            // One that never named a held file has nothing to lose.
            if text.is_empty() || text.contains(".playout-held") || text.contains("\"held\"") {
                settled = false;
                notes.push(note(
                    "mainApp.uninstall.heldUnknown",
                    "path",
                    file.display().to_string(),
                ));
            }
            continue;
        };
        let io = default_held_io();
        for (hold_id, record) in &manifest.held_images {
            let result = put_back(&record.entries, hold_id, &io).await;
            cleanup_hold_dirs(&record.entries, hold_id, &io).await;
            for entry in &record.entries {
                // Not there and not here either: on a drive that is not connected, or deleted by the user since.
                let away = !result.restored.contains(entry)
                    && !Path::new(&entry.original)
                        .parent()
                        .is_some_and(|dir| dir.is_dir());
                if away || result.left.contains(entry) {
                    settled = false;
                    notes.push(t_main(
                        "mainApp.uninstall.held",
                        Some(&translate_vars! { "path" => &entry.held, "original" => &entry.original }),
                    ));
                }
            }
        }
    }
    if !settled {
        kept.push(recomp_playout_dir(root));
    }
}

async fn read_json(path: &Path) -> Option<Value> {
    let bytes = tokio::fs::read(path).await.ok()?;
    serde_json::from_slice(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).ok()
}

/// Whether something is there. One that cannot be looked at counts as there.
async fn exists(path: &Path) -> bool {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => true,
        Err(err) => !is_missing(&err),
    }
}

async fn children(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            out.push(entry.path());
        }
    }
    out
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}
