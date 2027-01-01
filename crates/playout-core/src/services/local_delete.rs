//! "Delete from this PC" (docs/ARCHITECTURE.md §4.8): removes an installed game from this PC only. A ROM's whole file
//! set goes to the Recycle Bin (never deleted for good) and the record leaves the library; a store game is handed to
//! its store client's own uninstall (which asks itself) and keeps its record until a rescan shows it not installed; a
//! manual game runs its Add/Remove Programs uninstaller (its record leaves once the game is gone), or its folder goes
//! to the Recycle Bin behind strict guards (never a folder that looks like more than one game). Every path is derived
//! here from the library record: the UI only ever sends a game id.
//!
//! PORT-NOTE: Port of `src/main/services/local-delete.ts`. The first half of the file is its pure guards and parsers,
//! the second half the service. The records shared with the recompilation service (plans, hold options, the restore
//! card) are the ones `recomp::service` declares for its `OriginalImageFiles` seam.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use playout_shared::translate_vars;
use playout_shared::types::{
    ClientInfo, Game, LaunchSpec, LocalDeleteOptions, LocalDeletePlan, LocalDeletePlanKind,
    LocalDeletePlanOpens, LocalDeletePlanUpdatesDlc, LocalDeleteResult, SourceId, StoreSourceId,
};
use playout_shared::upgrades::upgrade_running_message;
use regex::Regex;

use super::held_files::{
    held_path_for, move_aside, put_back, trash_held, HeldEntry, HeldFileIo, HeldIo,
    MoveAsideResult, DEFAULT_HELD_IO, HELD_DIR,
};
use super::install_size::{folder_size, FolderSizeOptions};
use crate::convert::sources::source_files;
use crate::emulation::ps3_hdd::active_ps3_hdd_dir;
use crate::emulation::ps3_installed::{is_installed_ps3_game, is_own_installed_folder};
use crate::emulation::updates_dlc::{has_updates_dlc, updates_dlc_of, UpdatesDlcGame};
use crate::emulator_setup::run::{run_elevated, RunElevatedOptions};
use crate::host::host;
use crate::i18n::t_main;
use crate::installs::install_uri::{
    gog_uninstall_args, is_allowed_uninstall_uri, library_page, uninstall_uri_for,
};
use crate::launcher::launcher::{
    spawn_process, tokenize_args, SpawnError, SpawnOptions, SpawnStdio,
};
use crate::launcher::types::{ChildProcess, RunningGame};
use crate::logger::Logger;
use crate::recomp::service::{
    BeforeMove, HoldFolderOptions, HoldImageOptions, ImageActionResult, ImagePlan,
    ImagePlanOptions, RestoreCard, UnpackedFolderPlan,
};
use crate::scrapers::image_cache::ImageCache;
use crate::services::library_service::LibraryService;
use crate::streaming::rom_transfer::{rom_file_set, rom_game_path};
use crate::system::uninstall::{
    read_uninstall_entries, ReadUninstallEntriesOptions, UninstallEntry,
};
use crate::util::game_title::display_title;
use crate::util::paths::{is_inside, known_folders, normalize_path, resolve};
use crate::util::text::js_trim;

/// A manual game's folder larger than this is never moved to the Recycle Bin (it would not fit, or is not a game).
pub const MAX_FOLDER_BYTES: i64 = 200 * 1024 * 1024 * 1024;
/// Confirming rescans of a store after its uninstall started (the store asks first, then takes a while); a manual
/// game's uninstaller is checked at the same times, and its record leaves only once the game is gone.
pub const STORE_RESCAN_DELAYS_MS: [u64; 3] = [60_000, 3 * 60_000, 10 * 60_000];
/// A manual game's folder with more direct subfolders than this is not walked for the checks below: it stays.
pub const MAX_CHECKED_SUBFOLDERS: usize = 300;

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a valid pattern")
}

/// Folder names of a store's game library or a store client's own folder: such a folder holds many games.
static STORE_LIBRARY_DIR: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(steamapps|steamlibrary|steam|epic games|epicgames|ea games|ea app|ea desktop|origin games|origin|gog games|gog galaxy|ubisoft|ubisoft game launcher|battle\.net|xboxgames|windowsapps|modifiablewindowsapps)$",
    )
});
/// STORE_LIBRARY_DIR without the folders retail and DRM-free installers also use (GOG's offline installers' `GOG
/// Games`, old retail `EA Games`, Ubisoft's publisher folder `Ubisoft`): a game's own uninstaller in one of those is
/// its own.
static STORE_CLIENT_LIBRARY_DIR: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(steamapps|steamlibrary|steam|epic games|epicgames|ea app|ea desktop|origin games|origin|gog galaxy|ubisoft game launcher|battle\.net|xboxgames|windowsapps|modifiablewindowsapps)$",
    )
});
/// Store clients' own programs: a folder holding one is a store's folder, not a game's.
static LAUNCHER_EXE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(steam|epicgameslauncher|galaxyclient|eadesktop|origin|upc|ubisoftconnect|battle\.net|battle\.net launcher)\.exe$",
    )
});
/// A game folder inside one of these is a store's game: the store uninstalls it, not a folder delete.
static STORE_GAME_PARENT: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)^(steamapps|xboxgames|windowsapps|modifiablewindowsapps)$"));
/// Programs a game ships next to its own (uninstallers, set-ups, crash reporters, launchers, redistributables).
static HELPER_EXE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(unins[0-9]*|uninstall.*|setup.*|.*setup|.*install.*|.*crash.*|.*redist.*|.*prereq.*|dx.*setup|.*launcher.*|.*updater?|.*update|.*config.*|.*settings.*|easyanticheat.*|be(service|launcher).*|.*helper.*|.*report.*|.*server.*|.*editor.*|.*tool.*|.*benchmark.*)\.exe$",
    )
});
/// Subfolders a game ships its helpers in.
static HELPER_DIR: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(_?commonredist|redist|redistributables?|directx|dotnet|vcredist|support|tools?|easyanticheat|battleye|installers?|_installer|prereq.*|__installer)$",
    )
});
static EXE_NAME: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)\.exe$"));

// ---------------------------------------------------------------------------
// Path text
// ---------------------------------------------------------------------------

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// What two spellings of one path share.
fn key(path: impl AsRef<Path>) -> String {
    normalize_path(resolve(path))
}

/// Node's `path.isAbsolute`: on Windows a path that starts at a root (`C:\x`, `\x`), never a drive-relative one.
fn is_absolute(path: impl AsRef<Path>) -> bool {
    path.as_ref().has_root()
}

/// Node's `path.basename`: '' for a root.
fn basename(path: impl AsRef<Path>) -> String {
    path.as_ref()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Node's `path.dirname`: a root is its own folder, a bare name's folder is `.`.
fn dirname(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => path.to_path_buf(),
    }
}

/// Node's `parse(path).root` of a resolved path.
fn root_of(full: &Path) -> &Path {
    full.ancestors().last().unwrap_or(full)
}

/// The folder names of a resolved path below its root (`relative(parse(full).root, full)`, split).
fn segments_below_root(full: &Path) -> Vec<String> {
    full.components()
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// A record's path that JavaScript would call truthy (absent and '' are both "none").
fn set(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.is_empty())
}

/// `location.trim().replace(/^"|"$/g, '')`: a registry InstallLocation without its quotes.
fn unquoted(location: &str) -> &str {
    let location = js_trim(location);
    let location = location.strip_prefix('"').unwrap_or(location);
    location.strip_suffix('"').unwrap_or(location)
}

/// `extra[name]` when it is a string.
fn extra_text<'a>(game: &'a Game, name: &str) -> Option<&'a str> {
    game.extra.as_ref()?.get(name)?.as_str()
}

// ---------------------------------------------------------------------------
// Guards and parsers
// ---------------------------------------------------------------------------

/// Lowercase letters and digits of a program's name, without .exe: what two programs of one product share.
fn product_stem(exe: &str) -> String {
    EXE_NAME
        .replace(exe, "")
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

/// Two programs belong to one product when their names start alike or one contains the other.
pub fn same_product(a: &str, b: &str) -> bool {
    let x = product_stem(a);
    let y = product_stem(b);
    if x.is_empty() || y.is_empty() {
        return true;
    }
    // Only ASCII letters and digits are left: bytes are characters.
    x[..x.len().min(4)] == y[..y.len().min(4)] || x.contains(&y) || y.contains(&x)
}

/// The user's and Windows' own folders: never deleted, and never a folder that holds one of them.
pub fn default_protected_folders() -> Vec<PathBuf> {
    let k = known_folders();
    let home = k.user_profile;
    let env = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let mut folders = vec![
        home.clone(),
        dirname(&home),
        home.join("Desktop"),
        home.join("Documents"),
        home.join("Downloads"),
        home.join("Music"),
        home.join("Pictures"),
        home.join("Videos"),
        home.join("Saved Games"),
        home.join("OneDrive"),
        home.join("AppData"),
        home.join("AppData").join("LocalLow"),
        k.app_data,
        k.local_app_data.clone(),
        k.local_app_data.join("Programs"),
        k.program_data,
        k.program_files,
        k.program_files_x86,
        env("ProgramFiles").unwrap_or_default(),
        k.public_dir,
        env("SystemRoot")
            .or_else(|| env("windir"))
            .unwrap_or_else(|| {
                // Not Path::join: `C:` joined with a name is the drive-relative `C:Windows`.
                let drive = k.system_drive.trim_end_matches(['\\', '/']);
                PathBuf::from(format!("{drive}{}Windows", std::path::MAIN_SEPARATOR))
            }),
    ];
    folders.retain(|folder| !folder.as_os_str().is_empty());
    folders
}

/// The folders a deleted folder is checked against (`folder_delete_refusal`, `folder_guard_refusal`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderDeleteRefusalOptions {
    pub protected_folders: Vec<PathBuf>,
    pub app_folders: Vec<PathBuf>,
    /// Default: `%SystemRoot%`.
    pub windows_dir: Option<PathBuf>,
}

fn folder_message(name: &str, folder: &Path) -> String {
    t_main(
        &format!("mainDelete.folder.{name}"),
        Some(&translate_vars! { "folder" => text(folder) }),
    )
}

/// Why a manual game's folder must not go to the Recycle Bin, or None when it may: a drive root, a known folder (or
/// one holding a known folder), anything inside Windows, a folder holding PlayOut, its data or the ROM folder, a
/// folder less than two levels below its drive's top (D:\Games may be a whole games library), a store's library folder
/// (or a game inside steamapps / XboxGames), or one the game's program is not in.
pub fn folder_delete_refusal(
    dir: impl AsRef<Path>,
    exe: Option<&str>,
    folders: &FolderDeleteRefusalOptions,
) -> Option<String> {
    let dir = dir.as_ref();
    if let Some(why) = folder_guard_refusal(dir, folders) {
        return Some(why);
    }
    let full = resolve(dir);
    let inside = exe.is_some_and(|exe| {
        !exe.is_empty() && is_absolute(exe) && key(exe) != key(&full) && is_inside(&full, exe)
    });
    (!inside).then(|| t_main("mainDelete.folder.programOutside", None))
}

/// folder_delete_refusal without its program check: the guards every folder PlayOut moves to the Recycle Bin passes
/// (no drive root or top-level folder, nothing in Windows, no known folder or one holding it, nothing holding or
/// inside PlayOut's own folders, no store library).
pub fn folder_guard_refusal(
    dir: impl AsRef<Path>,
    folders: &FolderDeleteRefusalOptions,
) -> Option<String> {
    let dir = dir.as_ref();
    if dir.as_os_str().is_empty() || !is_absolute(dir) {
        return Some(t_main("mainDelete.folder.none", None));
    }
    let full = resolve(dir);
    let segments = segments_below_root(&full);
    if key(&full) == key(root_of(&full)) || segments.is_empty() {
        return Some(t_main("mainDelete.folder.driveTop", None));
    }
    let windows = folders
        .windows_dir
        .clone()
        .or_else(|| std::env::var_os("SystemRoot").map(PathBuf::from))
        .or_else(|| std::env::var_os("windir").map(PathBuf::from))
        .filter(|windows| !windows.as_os_str().is_empty());
    if windows.is_some_and(|windows| is_inside(windows, &full)) {
        return Some(t_main("mainDelete.folder.inWindows", None));
    }
    let given = |list: &[PathBuf], hit: &dyn Fn(&Path) -> bool| {
        list.iter()
            .any(|folder| !folder.as_os_str().is_empty() && hit(folder))
    };
    if given(&folders.protected_folders, &|known| is_inside(&full, known)) {
        return Some(folder_message("systemFolder", &full));
    }
    if given(&folders.app_folders, &|app| {
        is_inside(&full, app) || is_inside(app, &full)
    }) {
        return Some(folder_message("playoutFolder", &full));
    }
    if segments.len() < 2 {
        return Some(folder_message("belowDriveTop", &full));
    }
    let (name, parents) = segments.split_last()?;
    if STORE_LIBRARY_DIR.is_match(name) {
        return Some(folder_message("storeLibrary", &full));
    }
    let library = parents.iter().find(|s| STORE_GAME_PARENT.is_match(s))?;
    Some(t_main(
        "mainDelete.folder.inStoreLibrary",
        Some(&translate_vars! { "folder" => text(&full), "library" => library }),
    ))
}

/// Why an Add/Remove Programs entry belongs to a store rather than to a manual game, or None: its program is a store
/// client (Steam's `steam.exe steam://uninstall/<id>` entries, Ubisoft's upc.exe, ...), or its InstallLocation (or its
/// program's folder) is in a store's library or a store client's folder. Such an entry is never run for a manual game:
/// it would uninstall the store's game. `GOG Games`, `EA Games` and `Ubisoft` alone do not count: offline and retail
/// installers put standalone games there, whose own uninstaller is the right one.
pub fn store_uninstall_refusal(entry: &UninstallEntry, program: &str) -> Option<String> {
    let name = basename(program);
    if LAUNCHER_EXE.is_match(&name) {
        return Some(t_main(
            "mainDelete.uninstaller.storeProgram",
            Some(&translate_vars! { "name" => name }),
        ));
    }
    let location = PathBuf::from(unquoted(&entry.install_location));
    for dir in [location, dirname(program)] {
        if dir.as_os_str().is_empty() || !is_absolute(&dir) {
            continue;
        }
        let full = resolve(&dir);
        let store = segments_below_root(&full)
            .into_iter()
            .find(|s| STORE_CLIENT_LIBRARY_DIR.is_match(s) || STORE_GAME_PARENT.is_match(s));
        if let Some(store) = store {
            return Some(t_main(
                "mainDelete.folder.inStoreFolder",
                Some(&translate_vars! { "folder" => text(&full), "store" => store }),
            ));
        }
    }
    None
}

/// Programs an uninstall string must never run (shells, script hosts): those could run anything.
static BLOCKED_PROGRAMS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)^(cmd|powershell|pwsh|wscript|cscript|mshta|rundll32|regsvr32|bash|wsl|conhost|explorer)\.exe$",
    )
});
/// PORT-NOTE: TS `/^(.*?\.exe)(?=\s|$)/i`; only the group is used, so the look-ahead may be consumed.
static UNQUOTED_EXE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^(.*?\.exe)(?:\s|$)"));
static MSIEXEC: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^msiexec(\.exe)?$"));
static MSI_PRODUCT: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)/[IX]\s*(\{[0-9A-F-]{36}\})"));

/// A program and its arguments, run without a shell.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UninstallCommand {
    pub file: String,
    pub args: Vec<String>,
}

/// An Add/Remove Programs UninstallString split into program and arguments, run without a shell:
/// `"C:\x\unins000.exe" /SILENT`, an unquoted `C:\Program Files\x\uninstall.exe --uid=x`, or `MsiExec.exe /I{GUID}`
/// (run as `/X{GUID}`, the uninstall). None for anything else (a shell, a script, a relative program). `system_root`
/// defaults to `%SystemRoot%`.
pub fn parse_uninstall_command(
    command: &str,
    system_root: Option<&str>,
) -> Option<UninstallCommand> {
    let command = js_trim(command);
    if command.is_empty() {
        return None;
    }
    let (file, rest) = if let Some(quoted) = command.strip_prefix('"') {
        let (file, rest) = quoted.split_once('"')?;
        (js_trim(file), rest)
    } else {
        let file = UNQUOTED_EXE.captures(command)?.get(1)?;
        (file.as_str(), &command[file.end()..])
    };
    if MSIEXEC.is_match(file) {
        let product = MSI_PRODUCT.captures(rest)?;
        let root = match system_root {
            Some(root) => PathBuf::from(root),
            None => std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("C:\\Windows")),
        };
        return Some(UninstallCommand {
            file: text(root.join("System32").join("msiexec.exe")),
            args: vec![format!("/X{}", &product[1])],
        });
    }
    if !is_absolute(file)
        || !EXE_NAME.is_match(file)
        || file.contains(['<', '>', '|', '&', '^', '%'])
        || BLOCKED_PROGRAMS.is_match(&basename(file))
    {
        return None;
    }
    Some(UninstallCommand {
        file: text(resolve(file)),
        args: tokenize_args(rest),
    })
}

/// The Add/Remove Programs entry of an installed game: the one whose InstallLocation is the game's folder (or, for
/// Battle.net, whose uninstaller names the game's uid), with an uninstall string that can be run safely.
///
/// PORT-NOTE: TS takes `Pick<Game, 'installDir' | 'exePath' | 'extra'>`; only those three fields are read.
pub fn match_uninstall_entry<'a>(
    entries: &'a [UninstallEntry],
    game: &Game,
) -> Option<&'a UninstallEntry> {
    let dirs: Vec<String> = [
        set(&game.install_dir).map(PathBuf::from),
        set(&game.exe_path).map(dirname),
    ]
    .into_iter()
    .flatten()
    .filter(|dir| is_absolute(dir))
    .map(key)
    .collect();
    let usable: Vec<&UninstallEntry> = entries
        .iter()
        .filter(|e| parse_uninstall_command(&e.uninstall_string, None).is_some())
        .collect();
    let by_dir = usable.iter().find(|e| {
        !js_trim(&e.install_location).is_empty()
            && dirs.contains(&key(unquoted(&e.install_location)))
    });
    if let Some(entry) = by_dir {
        return Some(entry);
    }
    let uid = extra_text(game, "uid").filter(|uid| !uid.is_empty())?;
    let names_uid = Regex::new(&format!(
        "(?i)--uid={}(\\s|\"|$)",
        regex::escape(&uid.to_lowercase())
    ))
    .ok()?;
    usable
        .into_iter()
        .find(|e| names_uid.is_match(&e.uninstall_string))
}

/// Sheets that list a disc image's other files (a scan shows only the sheet, not the files it lists).
const IMAGE_SHEETS: [&str; 5] = ["cue", "gdi", "m3u", "ccd", "mds"];

/// The order a disc image's file set goes to the Recycle Bin in: the data files (tracks, discs) first, then the sheets
/// that list them, the card's own file (`main`) last. A move that fails part way then always leaves the sheets that
/// list what is left, so no leftover file shows up as a game of its own at the next scan.
pub fn image_trash_order(paths: &[String], main: &str) -> Vec<String> {
    let main = normalize_path(main);
    let rank = |path: &String| -> u8 {
        if normalize_path(path) == main {
            return 2;
        }
        let sheet = Path::new(path).extension().is_some_and(|ext| {
            IMAGE_SHEETS.contains(&ext.to_string_lossy().to_lowercase().as_str())
        });
        u8::from(sheet)
    };
    let mut out = paths.to_vec();
    out.sort_by_key(rank);
    out
}

// ---------------------------------------------------------------------------
// What the service is given
// ---------------------------------------------------------------------------

/// What [`LocalDeleteIo::stat`] answers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalDeleteStat {
    pub size: i64,
    pub dir: bool,
}

/// One entry of [`LocalDeleteIo::readdir`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalDeleteDirEntry {
    pub name: String,
    pub dir: bool,
}

/// The side effects, injectable for tests. The Recycle Bin (`trash`) and the held files' renames, folder creation,
/// empty-folder removal and presence come from [`HeldIo`] / [`HeldFileIo`].
///
/// PORT-NOTE: TS took a `Partial<LocalDeleteIo>` and filled the rest in from its default object. Here every method has
/// the default behaviour as its body, so a test overrides only what it fakes. `spawn` answers at once with the child
/// or the error (Node reported both later, through the child's events), as the launcher's `LaunchIo::spawn` does.
#[async_trait]
pub trait LocalDeleteIo: HeldIo {
    async fn open_external(&self, uri: &str) -> anyhow::Result<()> {
        host().open_external(uri).await
    }

    fn spawn(
        &self,
        file: &str,
        args: &[String],
        options: &SpawnOptions,
    ) -> Result<ChildProcess, SpawnError> {
        spawn_process(file, args, options)
    }

    /// Start a program through the UAC prompt (an uninstaller that needs administrator rights); not awaited.
    async fn run_elevated(&self, file: &str, args: &[String]) -> anyhow::Result<Option<i32>> {
        Ok(run_elevated(file, args, None, RunElevatedOptions::default()).await)
    }

    /// Add/Remove Programs entries; with `complete` it fails when any hive could not be read. Only used to find an
    /// uninstaller, never to decide that a game is gone (an entry missing from the list proves nothing).
    async fn uninstall_entries(
        &self,
        options: ReadUninstallEntriesOptions,
    ) -> anyhow::Result<Vec<UninstallEntry>> {
        read_uninstall_entries(options).await
    }

    /// Total bytes under a folder; None when it is unreadable or too large to walk.
    async fn folder_size(&self, dir: &Path) -> Option<i64> {
        folder_size(dir, FolderSizeOptions::default()).await
    }

    async fn stat(&self, path: &Path) -> Option<LocalDeleteStat> {
        let st = tokio::fs::metadata(path).await.ok()?;
        Some(LocalDeleteStat {
            size: i64::try_from(st.len()).unwrap_or(i64::MAX),
            dir: st.is_dir(),
        })
    }

    /// The entries directly in a folder; None when it is unreadable.
    async fn readdir(&self, dir: &Path) -> Option<Vec<LocalDeleteDirEntry>> {
        let mut entries = tokio::fs::read_dir(dir).await.ok()?;
        let mut out = Vec::new();
        while let Some(entry) = entries.next_entry().await.ok()? {
            out.push(LocalDeleteDirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                dir: entry.file_type().await.is_ok_and(|t| t.is_dir()),
            });
        }
        Some(out)
    }

    /// Runs `f` (which starts tasks: a tokio runtime must be there) after `ms`.
    fn set_timeout(&self, f: Box<dyn FnOnce() + Send>, ms: u64) {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            f();
        });
    }
}

/// The real side effects.
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultLocalDeleteIo;

#[async_trait]
impl HeldFileIo for DefaultLocalDeleteIo {
    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        DEFAULT_HELD_IO.rename(from, to).await
    }
    async fn mkdir(&self, dir: &Path) -> anyhow::Result<()> {
        DEFAULT_HELD_IO.mkdir(dir).await
    }
    async fn rmdir(&self, dir: &Path) -> anyhow::Result<()> {
        DEFAULT_HELD_IO.rmdir(dir).await
    }
    async fn exists(&self, path: &Path) -> bool {
        DEFAULT_HELD_IO.exists(path).await
    }
}

#[async_trait]
impl HeldIo for DefaultLocalDeleteIo {
    /// The host's trash_item: fails when the item cannot go to the Recycle Bin (never deletes for good).
    async fn trash(&self, path: &Path) -> anyhow::Result<()> {
        host().trash_item(path).await
    }
}

impl LocalDeleteIo for DefaultLocalDeleteIo {}

/// The library as Delete from this PC uses it: [`LibraryService`], or a test's own.
pub trait LocalDeleteLibrary: Send + Sync {
    fn get_game(&self, id: &str) -> Option<Game>;
    fn games(&self) -> Vec<Game>;
    fn remove_game(&self, id: &str);
    /// Keep a ROM card whose disc image went to the Recycle Bin for its recompilation (mark_rom_removed).
    fn mark_rom_removed(&self, _id: &str, _recomp_id: &str) {}
    /// Its disc image is back where it was: an ordinary ROM card again (restore_rom_removed).
    fn restore_rom_removed(&self, _id: &str) {}
}

impl LocalDeleteLibrary for LibraryService {
    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }
    fn remove_game(&self, id: &str) {
        LibraryService::remove_game(self, id);
    }
    fn mark_rom_removed(&self, id: &str, recomp_id: &str) {
        let _ = LibraryService::mark_rom_removed(self, id, recomp_id, None);
    }
    fn restore_rom_removed(&self, id: &str) {
        let _ = LibraryService::restore_rom_removed(self, id);
    }
}

/// The media cache as Delete from this PC uses it: [`ImageCache`], or a test's own.
#[async_trait]
pub trait LocalDeleteImageCache: Send + Sync {
    /// Delete every cached file of a game.
    async fn remove(&self, game_id: &str) -> anyhow::Result<()>;
}

#[async_trait]
impl LocalDeleteImageCache for ImageCache {
    async fn remove(&self, game_id: &str) -> anyhow::Result<()> {
        ImageCache::remove(self, game_id, None, None).await
    }
}

/// `() => string[]`: folders worked out anew at every ask (the settings may have changed).
pub type FoldersFn = Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>;

pub struct LocalDeleteDeps {
    pub library: Arc<dyn LocalDeleteLibrary>,
    pub image_cache: Arc<dyn LocalDeleteImageCache>,
    pub roms_root: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    /// Folders a deleted folder must never hold or sit in: PlayOut's own folder, its user data, the ROM folder and the
    /// Emulation folder (saves, states and memory cards are synced with other PCs and never touched here).
    pub app_folders: FoldersFn,
    /// Folders no ROM path may be in or hold: the Emulation folder's saves, states, memory cards and BIOS.
    pub keep_folders: FoldersFn,
    /// The known folders a manual game's folder must never be or contain (defaults to the user's and Windows' own).
    pub protected_folders: Option<FoldersFn>,
    pub running: Arc<dyn Fn() -> Option<RunningGame> + Send + Sync>,
    /// Game ids in the install queue or watched by the install tracker (ROM downloads have `remote:<host>:<id>` ids).
    pub busy_ids: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// A ROM conversion is running (it may be working on this game's files).
    pub convert_running: Option<Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>>,
    /// An Upgrade menu action runs for the game now (it may be rewriting the game's files).
    pub upgrade_running: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>,
    /// Files a paired client is downloading from this PC right now (absolute paths); none of them is moved.
    pub files_being_sent: Option<FoldersFn>,
    pub store_name: Arc<dyn Fn(StoreSourceId) -> String + Send + Sync>,
    pub client: Arc<dyn Fn(StoreSourceId) -> BoxFuture<'static, ClientInfo> + Send + Sync>,
    pub rescan: Arc<dyn Fn(SourceId) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    /// Drop the hosting side's cached file set of this ROM (served sets are re-read from the library otherwise).
    pub forget_rom_set: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// The Emulation folder in use (its Updates and DLC holds the games' updates and DLC); absent = none offered.
    pub emulation_dir: Option<Arc<dyn Fn() -> PathBuf + Send + Sync>>,
    /// Before a game's files go: a background fetch of its missing updates and DLC from a host stops (and none starts
    /// for it meanwhile), so none of them comes back once it is deleted (streaming_service.rs stop_updates_fetch).
    pub stop_updates_fetch: Option<Arc<dyn Fn(&str) -> BoxFuture<'static, ()> + Send + Sync>>,
    pub log: Logger,
    pub io: Option<Arc<dyn LocalDeleteIo>>,
}

/// What holding a disc image or folder did (held_files.rs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldResult {
    /// `{ ok: true, message, entries }`
    Ok {
        message: String,
        entries: Vec<HeldEntry>,
    },
    /// `{ ok: false, message, stuck }`. `stuck`: entries that could not be put back after a failure.
    Failed {
        message: String,
        stuck: Vec<HeldEntry>,
    },
}

impl HoldResult {
    /// The TypeScript `ok` field.
    pub fn ok(&self) -> bool {
        matches!(self, HoldResult::Ok { .. })
    }

    pub fn message(&self) -> &str {
        match self {
            HoldResult::Ok { message, .. } | HoldResult::Failed { message, .. } => message,
        }
    }
}

/// What releasing or restoring held entries did; `left`: entries still held.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldOutcome {
    pub ok: bool,
    pub message: String,
    pub left: Vec<HeldEntry>,
}

// ---------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------

/// What `manual_uninstaller` found (TS: `{ command } | { refusal } | null`).
enum ManualUninstaller {
    Command(UninstallCommand),
    Refusal(String),
}

struct Inner {
    deps: LocalDeleteDeps,
    io: Arc<dyn LocalDeleteIo>,
    disposed: AtomicBool,
}

/// "Delete from this PC". A cheap handle: clones share one service.
#[derive(Clone)]
pub struct LocalDeleteService {
    inner: Arc<Inner>,
}

pub fn create_local_delete_service(mut deps: LocalDeleteDeps) -> LocalDeleteService {
    let io = deps
        .io
        .take()
        .unwrap_or_else(|| Arc::new(DefaultLocalDeleteIo));
    LocalDeleteService {
        inner: Arc::new(Inner {
            deps,
            io,
            disposed: AtomicBool::new(false),
        }),
    }
}

fn plan_of(game_id: &str, kind: LocalDeletePlanKind) -> LocalDeletePlan {
    LocalDeletePlan {
        game_id: game_id.to_string(),
        kind,
        reason: None,
        paths: Vec::new(),
        total_bytes: None,
        kept: None,
        store_name: None,
        folder: None,
        opens: None,
        updates_dlc: None,
    }
}

fn refused(game_id: &str, reason: String) -> LocalDeletePlan {
    LocalDeletePlan {
        reason: Some(reason),
        ..plan_of(game_id, LocalDeletePlanKind::Refused)
    }
}

fn remove_only(game_id: &str, reason: String) -> LocalDeletePlan {
    LocalDeletePlan {
        reason: Some(reason),
        ..plan_of(game_id, LocalDeletePlanKind::RemoveOnly)
    }
}

fn titled(message: &str, title: &str) -> String {
    t_main(message, Some(&translate_vars! { "title" => title }))
}

fn with_path(message: &str, path: impl AsRef<Path>) -> String {
    t_main(message, Some(&translate_vars! { "path" => text(path) }))
}

fn nothing_deleted(why: &str) -> String {
    t_main(
        "mainDelete.nothingDeleted",
        Some(&translate_vars! { "why" => why }),
    )
}

/// The programs of a folder listing, without the helpers a game ships.
fn programs(list: &[LocalDeleteDirEntry]) -> impl Iterator<Item = &str> {
    list.iter()
        .filter(|e| !e.dir && EXE_NAME.is_match(&e.name) && !HELPER_EXE.is_match(&e.name))
        .map(|e| e.name.as_str())
}

/// A store's library folder or a store client's program.
fn store_marker(entry: &&LocalDeleteDirEntry) -> bool {
    if entry.dir {
        STORE_LIBRARY_DIR.is_match(&entry.name)
    } else {
        LAUNCHER_EXE.is_match(&entry.name)
    }
}

impl LocalDeleteService {
    pub async fn plan(&self, id: &str) -> LocalDeletePlan {
        self.inner.plan(id).await
    }

    pub async fn run(&self, id: &str, options: Option<LocalDeleteOptions>) -> LocalDeleteResult {
        self.inner.run(id, options.unwrap_or_default()).await
    }

    /// A ROM game's disc image (its whole file set) for the recompilation's "Delete the original disc image?"
    /// question: the files that would go to the Recycle Bin, or why they cannot now. `recomp_running`: the game
    /// running now is its recompilation (which does not read the image), so a running game does not refuse.
    ///
    /// PORT-NOTE: this and the methods below never fail; they answer a `Result` as the recompilation service's
    /// `OriginalImageFiles` (whose real implementation they are) does.
    pub async fn image_plan(
        &self,
        id: &str,
        options: ImagePlanOptions,
    ) -> anyhow::Result<ImagePlan> {
        Ok(match self.inner.image_plan(id, options).await {
            Ok((paths, total)) => ImagePlan::Plan {
                paths,
                total_bytes: total.map(|bytes| bytes.max(0) as u64),
            },
            Err(refusal) => ImagePlan::Refusal { refusal },
        })
    }

    /// Move that file set to the Recycle Bin (never deleted for good) and keep the card for recompilation `recomp_id`
    /// (Game.rom_removed). Planned again here. `ok` false: nothing changed, or (some files went) says what to restore.
    pub async fn trash_image(
        &self,
        id: &str,
        recomp_id: &str,
        options: ImagePlanOptions,
    ) -> anyhow::Result<ImageActionResult> {
        Ok(self.inner.trash_image(id, recomp_id, options).await)
    }

    /// A game folder PlayOut unpacked for a recompilation's setup program (the "Delete the unpacked game folder"
    /// choice; recomp decides it is PlayOut's and unused): its size, or why it must not go to the Recycle Bin (the
    /// guards of a manual game's folder, a folder right in a known folder such as %USERPROFILE%\Games, a link, a
    /// paired PC downloading from it).
    pub async fn unpacked_folder_plan(&self, dir: &Path) -> anyhow::Result<UnpackedFolderPlan> {
        Ok(match self.inner.unpacked_folder_plan(dir).await {
            Ok(total) => UnpackedFolderPlan::Plan {
                total_bytes: total.map(|bytes| bytes.max(0) as u64),
            },
            Err(refusal) => UnpackedFolderPlan::Refusal { refusal },
        })
    }

    /// Move that folder to the Recycle Bin (never deleted for good); planned again here.
    pub async fn trash_unpacked_folder(&self, dir: &Path) -> anyhow::Result<ImageActionResult> {
        Ok(self.inner.trash_unpacked_folder(dir).await)
    }

    /// Instead of trash_image, for the recompilation's test run: planned again (image_plan), then the whole file set
    /// is moved aside into the hidden holding folder beside each file (held_files.rs: a rename in its own folder) and
    /// the card is kept for `recomp_id` (Game.rom_removed). `before_move` records the entries first, so a crash part
    /// way never loses a file. Failed: nothing is held, except `stuck` entries that could not be put back.
    pub async fn hold_image(
        &self,
        id: &str,
        recomp_id: &str,
        hold_id: &str,
        options: HoldImageOptions,
    ) -> anyhow::Result<HoldResult> {
        Ok(self.inner.hold_image(id, recomp_id, hold_id, options).await)
    }

    /// The same for an unpacked game folder (unpacked_folder_plan's guards).
    pub async fn hold_unpacked_folder(
        &self,
        dir: &Path,
        hold_id: &str,
        options: HoldFolderOptions,
    ) -> anyhow::Result<HoldResult> {
        Ok(self.inner.hold_unpacked_folder(dir, hold_id, options).await)
    }

    /// Move held entries to the Recycle Bin (from where they wait); `left`: still held.
    pub async fn release_held(
        &self,
        entries: &[HeldEntry],
        hold_id: &str,
    ) -> anyhow::Result<HeldOutcome> {
        Ok(self.inner.release_held(entries, hold_id).await)
    }

    /// Put held entries back at their exact paths (never over something there now). `card`: the game whose disc image
    /// this is; once its own file (`image`) is back, it is an ordinary ROM card again.
    pub async fn restore_held(
        &self,
        entries: &[HeldEntry],
        hold_id: &str,
        card: Option<RestoreCard>,
    ) -> anyhow::Result<HeldOutcome> {
        Ok(self.inner.restore_held(entries, hold_id, card).await)
    }

    pub fn dispose(&self) {
        self.inner.disposed.store(true, Ordering::SeqCst);
    }
}

impl Inner {
    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    fn is_running(&self, id: &str) -> bool {
        (self.deps.running)().is_some_and(|r| r.game_id == id)
    }

    fn forget_rom_set(&self, id: &str) {
        if let Some(forget) = &self.deps.forget_rom_set {
            forget(id);
        }
    }

    fn protected_folders(&self) -> Vec<PathBuf> {
        match &self.deps.protected_folders {
            Some(folders) => folders(),
            None => default_protected_folders(),
        }
    }

    fn files_being_sent(&self) -> Vec<PathBuf> {
        self.deps
            .files_being_sent
            .as_ref()
            .map(|files| files())
            .unwrap_or_default()
    }

    async fn is_dir(&self, path: &Path) -> bool {
        self.io.stat(path).await.is_some_and(|st| st.dir)
    }

    fn refusal(&self, game: &Game, recomp_running: bool) -> Option<String> {
        let title = display_title(game);
        if game.remote.is_some() || game.id.starts_with("remote:") {
            return Some(titled("mainDelete.refused.otherPc", &title));
        }
        if !game.installed {
            return Some(titled("mainDelete.refused.notInstalled", &title));
        }
        if !recomp_running && self.is_running(&game.id) {
            return Some(titled("mainDelete.refused.running", &title));
        }
        let remote_suffix = format!(":{}", game.id);
        let busy = (self.deps.busy_ids)().iter().any(|id| {
            *id == game.id || (id.starts_with("remote:") && id.ends_with(&remote_suffix))
        });
        if busy {
            return Some(titled("mainDelete.refused.queued", &title));
        }
        if self
            .deps
            .upgrade_running
            .as_ref()
            .is_some_and(|running| running(&game.id))
        {
            let translate: playout_shared::i18n::core::Translate = Arc::new(t_main);
            return Some(upgrade_running_message(&translate));
        }
        None
    }

    async fn size_of(&self, path: &Path) -> Option<i64> {
        let st = self.io.stat(path).await?;
        if st.dir {
            self.io.folder_size(path).await
        } else {
            Some(st.size)
        }
    }

    /// Every file (or game folder) of a ROM on disk, absolute; folders stand for everything under them.
    async fn rom_paths(&self, game: &Game, root: &Path) -> anyhow::Result<Vec<PathBuf>> {
        let mut out: IndexMap<String, PathBuf> = IndexMap::new();
        let mut add = |path: &Path| {
            let full = resolve(path);
            out.entry(key(&full)).or_insert(full);
        };
        let main = rom_game_path(game, root);
        let folder = extra_text(game, "gameFolder").filter(|f| !f.is_empty() && is_absolute(f));
        if let Some(folder) = folder {
            add(Path::new(folder));
        } else if self.is_dir(&main).await {
            add(&main);
        } else {
            let files = rom_file_set(game, root, Default::default()).await?;
            for file in &files.files {
                let mut path = root.to_path_buf();
                path.extend(file.path.split('/'));
                add(&path);
            }
            for file in source_files(&main).await.unwrap_or_default() {
                add(&file);
            }
        }
        Ok(out.into_values().collect())
    }

    /// A path that may go to the Recycle Bin: in the ROM folder, never the folder or a system folder itself.
    fn rom_path_refusal(&self, path: &Path, root: &Path, is_dir: bool) -> Option<String> {
        if !is_inside(root, path) || key(path) == key(root) {
            return Some(with_path("mainDelete.rom.outsideFolder", path));
        }
        let depth = segments_below_root(&resolve(path))
            .len()
            .saturating_sub(segments_below_root(&resolve(root)).len());
        if is_dir && depth < 2 {
            return Some(with_path("mainDelete.rom.systemFolder", path));
        }
        let kept = (self.deps.keep_folders)()
            .iter()
            .filter(|kept| !kept.as_os_str().is_empty())
            .any(|kept| is_inside(kept, path) || is_inside(path, kept));
        kept.then(|| with_path("mainDelete.rom.savesOrBios", path))
    }

    async fn is_own_installed_folder(&self, path: &Path) -> bool {
        let dir = self.deps.emulation_dir.as_ref().map(|dir| dir());
        match dir.filter(|dir| !dir.as_os_str().is_empty()) {
            Some(dir) => is_own_installed_folder(&active_ps3_hdd_dir(dir).await, path).await,
            None => false,
        }
    }

    async fn rom_plan(&self, game: &Game) -> LocalDeletePlan {
        let id = &game.id;
        let Some(root) = (self.deps.roms_root)().filter(|root| !root.as_os_str().is_empty()) else {
            return remove_only(id, t_main("mainDelete.rom.noFolder", None));
        };
        if let Some(running) = &self.deps.convert_running {
            if running().await {
                return refused(id, t_main("mainDelete.rom.converting", None));
            }
        }
        let paths = match self.rom_paths(game, &root).await {
            Ok(paths) => paths,
            Err(err) => return remove_only(id, err.to_string()),
        };
        let installed_ps3 = is_installed_ps3_game(game);
        for path in &paths {
            let is_dir = self.is_dir(path).await;
            // A game installed in RPCS3's hard drive is outside the ROM folder: its own folder there may go.
            let refusal = if installed_ps3 && self.is_own_installed_folder(path).await {
                None
            } else {
                self.rom_path_refusal(path, &root, is_dir)
            };
            if let Some(why) = refusal {
                return remove_only(id, why);
            }
            // A recompilation's test run keeps a disc image aside in it (held_files.rs): it waits for the player's
            // answer.
            if is_dir && self.io.exists(&path.join(HELD_DIR)).await {
                return refused(id, with_path("mainDelete.rom.heldImage", path));
            }
        }
        // Files another game of the library also uses (a disc an .m3u lists, a shared track) are kept.
        let own_keys: Vec<String> = paths.iter().map(key).collect();
        let mut shared = vec![false; paths.len()];
        for other in self.deps.library.games() {
            if other.source != SourceId::Rom
                || other.id == *id
                || other.platform_id != game.platform_id
            {
                continue;
            }
            let Ok(other_paths) = self.rom_paths(&other, &root).await else {
                continue;
            };
            for path in &other_paths {
                let k = key(path);
                if let Some(at) = own_keys.iter().position(|own| *own == k) {
                    shared[at] = true;
                    continue;
                }
                // Another game inside a folder this one would bin: the folder stays.
                for mine in &paths {
                    if is_inside(mine, path) && self.is_dir(mine).await {
                        return remove_only(
                            id,
                            t_main(
                                "mainDelete.rom.sharedWith",
                                Some(&translate_vars! {
                                    "path" => text(mine),
                                    "title" => display_title(&other)
                                }),
                            ),
                        );
                    }
                }
            }
        }
        let mut kept: Vec<String> = Vec::new();
        let mut binned: Vec<&PathBuf> = Vec::new();
        for (path, shared) in paths.iter().zip(&shared) {
            if *shared {
                kept.push(text(path));
            } else {
                binned.push(path);
            }
        }
        if binned.is_empty() {
            return remove_only(id, t_main("mainDelete.rom.allShared", None));
        }
        let mut total = Some(0_i64);
        for path in &binned {
            let size = self.size_of(path).await;
            total = total.zip(size).map(|(total, size)| total + size);
        }
        LocalDeletePlan {
            paths: binned.iter().map(text).collect(),
            total_bytes: total,
            kept: (!kept.is_empty()).then_some(kept),
            updates_dlc: self.updates_dlc_plan(game, &root).await,
            ..plan_of(id, LocalDeletePlanKind::Files)
        }
    }

    /// A PS3 / Switch / Xbox 360 game's updates and DLC (updates_dlc.rs), or None when it has none.
    async fn updates_dlc_plan(
        &self,
        game: &Game,
        root: &Path,
    ) -> Option<LocalDeletePlanUpdatesDlc> {
        let emulation_dir = self.deps.emulation_dir.as_ref().map(|dir| dir())?;
        if emulation_dir.as_os_str().is_empty() {
            return None;
        }
        let as_ref = |g: &Game| -> Option<UpdatesDlcGame> {
            let LaunchSpec::Emulator { system_id, .. } = &g.launch else {
                return None;
            };
            if g.source != SourceId::Rom || g.remote.is_some() {
                return None;
            }
            Some(UpdatesDlcGame {
                id: g.id.clone(),
                system_id: system_id.clone(),
                rom_path: rom_game_path(g, root),
                // Its names too, as a host's download matches them (an update named after the card's title).
                titles: Some(
                    [Some(g.title.as_str()), g.user.title_override.as_deref()]
                        .into_iter()
                        .flatten()
                        .filter(|t| !t.is_empty())
                        .map(str::to_string)
                        .collect(),
                ),
                ids: None,
            })
        };
        let this = as_ref(game)?;
        if !has_updates_dlc(&this.system_id) {
            return None;
        }
        let others: Vec<UpdatesDlcGame> = self
            .deps
            .library
            .games()
            .iter()
            .filter_map(as_ref)
            .filter(|g| g.id != this.id && g.system_id == this.system_id)
            .collect();
        let items = updates_dlc_of(&this, &emulation_dir, &others).await;
        if items.is_empty() {
            return None;
        }
        Some(LocalDeletePlanUpdatesDlc {
            paths: items.iter().map(|i| text(&i.path)).collect(),
            total_bytes: items
                .iter()
                .map(|i| i.bytes.map(|bytes| bytes as i64))
                .sum::<Option<i64>>(),
        })
    }

    /// `<dir> also holds <title>` when another (non-remote) library game has a path inside one of these folders.
    fn other_game_refusal(&self, game: &Game, dirs: &[PathBuf]) -> Option<String> {
        for other in self.deps.library.games() {
            if other.id == game.id || other.remote.is_some() || other.id.starts_with("remote:") {
                continue;
            }
            let theirs: Vec<&str> = [&other.install_dir, &other.exe_path, &other.rom_path]
                .into_iter()
                .filter_map(set)
                .filter(|p| is_absolute(p))
                .collect();
            let clash = dirs
                .iter()
                .find(|dir| theirs.iter().any(|p| is_inside(dir, p)));
            if let Some(clash) = clash {
                return Some(t_main(
                    "mainDelete.rom.clash",
                    Some(&translate_vars! {
                        "path" => text(resolve(clash)),
                        "title" => display_title(&other)
                    }),
                ));
            }
        }
        None
    }

    /// The Add/Remove Programs uninstaller a manual game may run: None when there is none (or its program is missing),
    /// a refusal when the entry is a store's (its folder is in a store library, or its program is a store client) or
    /// its folder holds another library game. Plan and run both decide through here.
    async fn manual_uninstaller(&self, game: &Game) -> Option<ManualUninstaller> {
        let entries = self
            .io
            .uninstall_entries(ReadUninstallEntriesOptions::default())
            .await
            .unwrap_or_default();
        let entry = match_uninstall_entry(&entries, game)?;
        let command = parse_uninstall_command(&entry.uninstall_string, None)?;
        if let Some(store) = store_uninstall_refusal(entry, &command.file) {
            return Some(ManualUninstaller::Refusal(store));
        }
        // The uninstaller removes everything under its InstallLocation: when another library game lives there (SKSE
        // added by hand into Steam's Skyrim folder, a store game also added by hand), it would uninstall that game
        // too.
        if let Some(shared) = self.shared_uninstall_refusal(game, entry) {
            return Some(ManualUninstaller::Refusal(shared));
        }
        self.io.stat(Path::new(&command.file)).await?;
        Some(ManualUninstaller::Command(command))
    }

    async fn manual_plan(&self, game: &Game) -> LocalDeletePlan {
        let id = &game.id;
        let exe = set(&game.exe_path);
        // `??`: an install folder that is there but empty does not fall back to the program's.
        let dir = match &game.install_dir {
            Some(dir) => Some(PathBuf::from(dir)),
            None => exe.map(dirname),
        }
        .filter(|dir| !dir.as_os_str().is_empty());
        // Another library game in this game's folder: neither an uninstaller nor a folder delete may run.
        if let Some(dir) = dir.as_ref().filter(|dir| is_absolute(dir)) {
            if let Some(other) = self.other_game_refusal(game, std::slice::from_ref(dir)) {
                return remove_only(id, other);
            }
        }
        match self.manual_uninstaller(game).await {
            Some(ManualUninstaller::Refusal(refusal)) => return remove_only(id, refusal),
            Some(ManualUninstaller::Command(command)) => {
                return LocalDeletePlan {
                    paths: vec![command.file],
                    ..plan_of(id, LocalDeletePlanKind::Uninstaller)
                }
            }
            None => {}
        }
        let Some(dir) = dir else {
            return remove_only(id, t_main("mainDelete.folder.none", None));
        };
        let guards = FolderDeleteRefusalOptions {
            protected_folders: self.protected_folders(),
            app_folders: (self.deps.app_folders)(),
            windows_dir: None,
        };
        if let Some(why) = folder_delete_refusal(&dir, exe, &guards) {
            return remove_only(id, why);
        }
        if !self.is_dir(&dir).await {
            return remove_only(id, folder_message("notOnPc", &dir));
        }
        let full = resolve(&dir);
        // folder_delete_refusal passed only with a program inside the folder.
        let exe = exe.unwrap_or_default();
        if let Some(several) = self.collection_refusal(game, &full, exe).await {
            return remove_only(id, several);
        }
        let Some(bytes) = self.io.folder_size(&dir).await else {
            return remove_only(id, folder_message("tooManyFiles", &dir));
        };
        if bytes > MAX_FOLDER_BYTES {
            return remove_only(id, folder_message("tooLarge", &dir));
        }
        LocalDeletePlan {
            paths: vec![text(&full)],
            total_bytes: Some(bytes),
            folder: Some(true),
            ..plan_of(id, LocalDeletePlanKind::Files)
        }
    }

    /// Why a manual game's Add/Remove Programs uninstaller must not run, or None: another game of the library (any
    /// source) is in the folder it uninstalls (its InstallLocation, or the game's own folder it was matched by).
    fn shared_uninstall_refusal(&self, game: &Game, entry: &UninstallEntry) -> Option<String> {
        let dirs: Vec<PathBuf> = [
            Some(PathBuf::from(unquoted(&entry.install_location))),
            game.install_dir.as_ref().map(PathBuf::from),
            set(&game.exe_path).map(dirname),
        ]
        .into_iter()
        .flatten()
        .filter(|dir| is_absolute(dir))
        .collect();
        let clash = self.other_game_refusal(game, &dirs)?;
        Some(t_main(
            "mainDelete.uninstaller.removesOther",
            Some(&translate_vars! { "reason" => clash }),
        ))
    }

    /// Why a manual game's folder looks like more than one game (so only Remove from library is offered), or None:
    /// another game of the library (any source) is in it, it holds a store's library folder or a store client's
    /// program, or it holds programs of different products (next to each other, or in its subfolders).
    async fn collection_refusal(&self, game: &Game, dir: &Path, exe: &str) -> Option<String> {
        if let Some(other) = self.other_game_refusal(game, &[dir.to_path_buf()]) {
            return Some(other);
        }
        let Some(top) = self.io.readdir(dir).await else {
            return Some(folder_message("unreadable", dir));
        };
        let exe_name = basename(exe);
        let holds = |message: &str, name: String| {
            t_main(
                message,
                Some(&translate_vars! { "folder" => text(dir), "name" => name }),
            )
        };
        if let Some(found) = top.iter().find(store_marker) {
            return Some(holds("mainDelete.folder.holdsStore", found.name.clone()));
        }
        if let Some(other) = programs(&top).find(|p| !same_product(p, &exe_name)) {
            return Some(t_main(
                "mainDelete.folder.mixedGames",
                Some(&translate_vars! {
                    "folder" => text(dir),
                    "first" => &exe_name,
                    "second" => other
                }),
            ));
        }
        let subs: Vec<&LocalDeleteDirEntry> = top
            .iter()
            .filter(|e| e.dir && !HELPER_DIR.is_match(&e.name))
            .collect();
        if subs.len() > MAX_CHECKED_SUBFOLDERS {
            return Some(folder_message("tooManyFolders", dir));
        }
        // The folder that holds the game's program (when it is in a subfolder) is the game's own.
        let exe_sub = segments_below_root(&resolve(exe))
            .into_iter()
            .nth(segments_below_root(dir).len())
            .unwrap_or_default()
            .to_lowercase();
        for sub in subs {
            let Some(list) = self.io.readdir(&dir.join(&sub.name)).await else {
                continue;
            };
            let named = |name: &str| text(Path::new(&sub.name).join(name));
            if let Some(inner) = list.iter().find(store_marker) {
                return Some(holds(
                    "mainDelete.folder.holdsStoreInner",
                    named(&inner.name),
                ));
            }
            if sub.name.to_lowercase() == exe_sub {
                continue;
            }
            let foreign = programs(&list).find(|p| !same_product(p, &exe_name));
            if let Some(foreign) = foreign {
                return Some(holds("mainDelete.folder.holdsOtherGame", named(foreign)));
            }
        }
        None
    }

    async fn plan(&self, id: &str) -> LocalDeletePlan {
        let Some(game) = self.deps.library.get_game(id) else {
            return refused(id, t_main("mainDelete.refused.notInLibrary", None));
        };
        if let Some(why) = self.refusal(&game, false) {
            return refused(id, why);
        }
        // Kept for its recompilation: its disc image is already in the Recycle Bin, only the card is left.
        if game.rom_removed.is_some() {
            return remove_only(
                id,
                titled("mainDelete.image.inRecycleBin", &display_title(&game)),
            );
        }
        match game.source {
            SourceId::Rom => self.rom_plan(&game).await,
            SourceId::Manual => self.manual_plan(&game).await,
            source => match source.as_store() {
                Some(store) => LocalDeletePlan {
                    store_name: Some((self.deps.store_name)(store)),
                    // Windows has no per-app uninstall link: only Settings › Apps opens, and the user uninstalls it
                    // there.
                    opens: (store == StoreSourceId::Xbox).then_some(LocalDeletePlanOpens::Settings),
                    ..plan_of(id, LocalDeletePlanKind::Store)
                },
                None => refused(id, t_main("mainDelete.refused.notHere", None)),
            },
        }
    }

    /// Start a program without a shell; an uninstaller that needs administrator rights goes through UAC.
    fn start_program(&self, command: &UninstallCommand) -> anyhow::Result<()> {
        let UninstallCommand { file, args } = command;
        let options = SpawnOptions {
            cwd: Some(text(dirname(file))),
            detached: true,
            stdio: SpawnStdio::Ignore,
            windows_hide: false,
            windows_verbatim_arguments: false,
        };
        let Err(err) = self.io.spawn(file, args, &options) else {
            return Ok(());
        };
        if err.code != "EACCES" {
            return Err(err.into());
        }
        let log = self.deps.log.clone();
        log.info(format!(
            "{file} needs administrator rights; asking through UAC"
        ));
        let (io, file, args) = (self.io.clone(), file.clone(), args.clone());
        tokio::spawn(async move {
            if let Err(err) = crate::main_process::caught(io.run_elevated(&file, &args)).await {
                log.warn(format!("elevated {file} failed: {err}"));
            }
        });
        Ok(())
    }

    fn schedule_rescans(self: &Arc<Self>, source: SourceId) {
        for ms in STORE_RESCAN_DELAYS_MS {
            let this = self.clone();
            self.io.set_timeout(
                Box::new(move || {
                    if this.disposed() {
                        return;
                    }
                    let rescan = (this.deps.rescan)(source);
                    tokio::spawn(async move {
                        if let Err(err) = crate::main_process::caught(rescan).await {
                            this.deps
                                .log
                                .warn(format!("rescan of {source} after uninstall failed: {err}"));
                        }
                    });
                }),
                ms,
            );
        }
    }

    /// Uninstalled: the game's program is gone while its drive is there. Uninstallers often leave the folder behind
    /// (saves, settings, logs), so the folder decides only for a game without a program path; a cancelled uninstall
    /// leaves the program in place. The registry is not asked (a partial read must not count as uninstalled).
    async fn uninstalled(&self, game: &Game) -> bool {
        let target = [&game.exe_path, &game.install_dir]
            .into_iter()
            .filter_map(set)
            .find(|p| is_absolute(p));
        let Some(target) = target else {
            return false;
        };
        let full = resolve(target);
        self.io.stat(root_of(&full)).await.is_some() && self.io.stat(&full).await.is_none()
    }

    fn schedule_uninstall_checks(self: &Arc<Self>, game_id: &str) {
        for ms in STORE_RESCAN_DELAYS_MS {
            let this = self.clone();
            let game_id = game_id.to_string();
            self.io.set_timeout(
                Box::new(move || {
                    if this.disposed() {
                        return;
                    }
                    let Some(game) = this.deps.library.get_game(&game_id) else {
                        return;
                    };
                    if game.source != SourceId::Manual || this.is_running(&game_id) {
                        return;
                    }
                    let log = this.deps.log.clone();
                    tokio::spawn(crate::main_process::log_panic(log, async move {
                        if !this.uninstalled(&game).await
                            || this.disposed()
                            || this.deps.library.get_game(&game_id).is_none()
                        {
                            return;
                        }
                        this.deps.log.info(format!(
                            "{}: uninstalled; removing it from the library",
                            display_title(&game)
                        ));
                        this.forget(&game).await;
                    }));
                }),
                ms,
            );
        }
    }

    /// Runs the store's uninstall command, when it has one that can run; whether it did.
    async fn start_store_uninstaller(
        &self,
        game: &Game,
        source: StoreSourceId,
        title: &str,
    ) -> anyhow::Result<bool> {
        let command = if source == StoreSourceId::Gog {
            let client = (self.deps.client)(source).await;
            let program = set(&client.path)
                .filter(|path| {
                    client.installed && basename(path).eq_ignore_ascii_case("galaxyclient.exe")
                })
                .map(str::to_string);
            program
                .zip(gog_uninstall_args(game))
                .map(|(file, args)| UninstallCommand { file, args })
        } else {
            let entries = self
                .io
                .uninstall_entries(ReadUninstallEntriesOptions::default())
                .await
                .unwrap_or_default();
            match_uninstall_entry(&entries, game)
                .and_then(|entry| parse_uninstall_command(&entry.uninstall_string, None))
        };
        let Some(command) = command else {
            return Ok(false);
        };
        if self.io.stat(Path::new(&command.file)).await.is_none() {
            return Ok(false);
        }
        self.log_command(title, &command);
        self.start_program(&command)?;
        Ok(true)
    }

    fn log_command(&self, title: &str, command: &UninstallCommand) {
        self.deps.log.info(format!(
            "{title}: running {} {}",
            command.file,
            command.args.join(" ")
        ));
    }

    async fn run_store(
        self: &Arc<Self>,
        game: &Game,
        source: StoreSourceId,
    ) -> anyhow::Result<LocalDeleteResult> {
        let store = (self.deps.store_name)(source);
        let title = display_title(game);
        let refused_link = || LocalDeleteResult {
            ok: false,
            message: t_main("mainDialogs.refusedLink", None),
            ..Default::default()
        };
        let mut message = "mainDelete.uninstall.storeUninstalling";
        if let Some(uri) = uninstall_uri_for(source, game) {
            if !is_allowed_uninstall_uri(&uri) {
                return Ok(refused_link());
            }
            self.deps.log.info(format!("{title}: opening {uri}"));
            self.io.open_external(&uri).await?;
        } else if !self.start_store_uninstaller(game, source, &title).await? {
            let page = library_page(source);
            if !is_allowed_uninstall_uri(page) {
                return Ok(refused_link());
            }
            self.deps
                .log
                .info(format!("{title}: no uninstall command; opening {page}"));
            self.io.open_external(page).await?;
            message = "mainDelete.uninstall.storeOpen";
        }
        self.schedule_rescans(source.into());
        Ok(LocalDeleteResult {
            ok: true,
            kind: Some(LocalDeletePlanKind::Store),
            removed: Some(false),
            message: if source == StoreSourceId::Xbox {
                titled("mainDelete.uninstall.settingsOpen", &title)
            } else {
                t_main(
                    message,
                    Some(&translate_vars! { "store" => store, "title" => title }),
                )
            },
        })
    }

    async fn forget(&self, game: &Game) {
        self.forget_rom_set(&game.id);
        if let Err(err) = self.deps.image_cache.remove(&game.id).await {
            self.deps
                .log
                .warn(format!("{}: cached art not removed: {err}", game.id));
        }
        self.deps.library.remove_game(&game.id);
    }

    async fn run(self: &Arc<Self>, id: &str, options: LocalDeleteOptions) -> LocalDeleteResult {
        if let Some(stop) = &self.deps.stop_updates_fetch {
            stop(id).await;
        }
        // Planned again here: the UI's preview is never trusted, and the game may have started meanwhile.
        let plan = self.plan(id).await;
        let kind = plan.kind;
        let game = match self.deps.library.get_game(id) {
            Some(game)
                if !matches!(
                    kind,
                    LocalDeletePlanKind::Refused | LocalDeletePlanKind::RemoveOnly
                ) =>
            {
                game
            }
            _ => {
                return LocalDeleteResult {
                    ok: false,
                    kind: Some(kind),
                    message: plan
                        .reason
                        .unwrap_or_else(|| t_main("mainDelete.refused.cannotDelete", None)),
                    removed: None,
                }
            }
        };
        let title = display_title(&game);
        let result = match (kind, game.source.as_store()) {
            (LocalDeletePlanKind::Store, Some(source)) => self.run_store(&game, source).await,
            (LocalDeletePlanKind::Uninstaller, _) => self.run_uninstaller(&game, &title).await,
            _ => Ok(self.run_files(&game, &title, &plan, &options).await),
        };
        result.unwrap_or_else(|err| {
            self.deps.log.warn(format!("{title}: delete failed: {err}"));
            LocalDeleteResult {
                ok: false,
                kind: Some(kind),
                message: t_main(
                    "mainDelete.files.couldNotDelete",
                    Some(&translate_vars! { "title" => title, "error" => err.to_string() }),
                ),
                removed: None,
            }
        })
    }

    async fn run_uninstaller(
        self: &Arc<Self>,
        game: &Game,
        title: &str,
    ) -> anyhow::Result<LocalDeleteResult> {
        let command = match self.manual_uninstaller(game).await {
            Some(ManualUninstaller::Command(command)) => command,
            Some(ManualUninstaller::Refusal(refusal)) => {
                return Ok(LocalDeleteResult {
                    ok: false,
                    kind: Some(LocalDeletePlanKind::RemoveOnly),
                    message: refusal,
                    removed: None,
                })
            }
            None => {
                return Ok(LocalDeleteResult {
                    ok: false,
                    message: titled("mainDelete.uninstall.notFound", title),
                    ..Default::default()
                })
            }
        };
        self.log_command(title, &command);
        self.start_program(&command)?;
        // The uninstaller may still be cancelled: the record stays until the game is gone from this PC.
        self.schedule_uninstall_checks(&game.id);
        Ok(LocalDeleteResult {
            ok: true,
            kind: Some(LocalDeletePlanKind::Uninstaller),
            removed: Some(false),
            message: titled("mainDelete.uninstall.open", title),
        })
    }

    /// Whether `path` went to the Recycle Bin (a failure is logged).
    async fn trash(&self, title: &str, path: &str) -> bool {
        match self.io.trash(Path::new(path)).await {
            Ok(()) => true,
            Err(err) => {
                self.deps.log.warn(format!(
                    "{title}: {path} not moved to the Recycle Bin: {err}"
                ));
                false
            }
        }
    }

    /// Files: one by one; the first failure stops, and the record stays (what went is in the Recycle Bin).
    async fn run_files(
        &self,
        game: &Game,
        title: &str,
        plan: &LocalDeletePlan,
        options: &LocalDeleteOptions,
    ) -> LocalDeleteResult {
        let result = |ok: bool, message: String| LocalDeleteResult {
            ok,
            kind: Some(LocalDeletePlanKind::Files),
            removed: Some(ok),
            message,
        };
        for (moved, path) in plan.paths.iter().enumerate() {
            if self.trash(title, path).await {
                continue;
            }
            let message = if moved == 0 {
                titled("mainDelete.files.noRecycleBin", title)
            } else {
                t_main(
                    "mainDelete.files.partial",
                    Some(&translate_vars! {
                        "moved" => moved,
                        "total" => plan.paths.len(),
                        "title" => title,
                        "file" => basename(path)
                    }),
                )
            };
            return result(false, message);
        }
        // Its updates and DLC (asked for): after the game, so a failure there never leaves half a game behind.
        let extras: &[String] = match &plan.updates_dlc {
            Some(extras) if options.updates_dlc == Some(true) => &extras.paths,
            _ => &[],
        };
        let mut failed: Vec<String> = Vec::new();
        for path in extras {
            if !self.trash(title, path).await {
                failed.push(basename(path));
            }
        }
        let extras_moved = extras.len() - failed.len();
        self.forget(game).await;
        let with_extras = if extras.is_empty() {
            String::new()
        } else {
            format!(", and {extras_moved} of its updates and DLC")
        };
        self.deps.log.info(format!(
            "{title}: {} item(s) moved to the Recycle Bin{with_extras}",
            plan.paths.len()
        ));
        let message = if !failed.is_empty() {
            t_main(
                "mainDelete.files.movedExtrasFailed",
                Some(&translate_vars! {
                    "title" => title,
                    "failed" => failed.len(),
                    "files" => failed[..failed.len().min(3)].join(", ")
                }),
            )
        } else if extras_moved > 0 {
            titled("mainDelete.files.movedWithExtras", title)
        } else {
            titled("mainDelete.files.moved", title)
        };
        result(true, message)
    }

    /// The files and their size, or why they cannot go now.
    async fn image_plan(
        &self,
        id: &str,
        options: ImagePlanOptions,
    ) -> Result<(Vec<String>, Option<i64>), String> {
        let Some(game) = self.deps.library.get_game(id) else {
            return Err(t_main("mainDelete.refused.notInLibrary", None));
        };
        if let Some(why) = self.refusal(&game, options.recomp_running) {
            return Err(why);
        }
        if game.source != SourceId::Rom
            || game.rom_removed.is_some()
            || set(&game.rom_path).is_none()
            // No disc image, and RPCS3 needs it where it is.
            || is_installed_ps3_game(&game)
        {
            return Err(titled("mainDelete.image.none", &display_title(&game)));
        }
        let plan = self.rom_plan(&game).await;
        if plan.kind != LocalDeletePlanKind::Files {
            return Err(plan
                .reason
                .unwrap_or_else(|| t_main("mainDelete.image.cannotMove", None)));
        }
        let sending: Vec<String> = self.files_being_sent().iter().map(key).collect();
        let in_use = plan.paths.iter().any(|path| {
            let own = key(path);
            sending.iter().any(|s| *s == own || is_inside(path, s))
        });
        if in_use {
            return Err(t_main("mainDelete.image.downloading", None));
        }
        Ok((plan.paths, plan.total_bytes))
    }

    /// The planned paths and the game they are of, or the "Nothing was deleted: ..." message.
    async fn planned_image(
        &self,
        id: &str,
        options: ImagePlanOptions,
    ) -> Result<(Vec<String>, Game), String> {
        let (paths, _) = self
            .image_plan(id, options)
            .await
            .map_err(|refusal| nothing_deleted(&refusal))?;
        let game = self
            .deps
            .library
            .get_game(id)
            .ok_or_else(|| nothing_deleted(&t_main("mainDelete.image.gameGone", None)))?;
        Ok((paths, game))
    }

    async fn trash_image(
        &self,
        id: &str,
        recomp_id: &str,
        options: ImagePlanOptions,
    ) -> ImageActionResult {
        let (paths, game) = match self.planned_image(id, options).await {
            Ok(planned) => planned,
            Err(message) => return ImageActionResult { ok: false, message },
        };
        let title = display_title(&game);
        let main = game.rom_path.clone().unwrap_or_default();
        let order = image_trash_order(&paths, &main);
        for (moved, path) in order.iter().enumerate() {
            if self.trash(&title, path).await {
                continue;
            }
            let file = basename(path);
            if moved == 0 {
                return ImageActionResult {
                    ok: false,
                    message: t_main(
                        "mainDelete.image.noRecycleBin",
                        Some(&translate_vars! { "file" => file }),
                    ),
                };
            }
            // Part of the set went. The card's own file (the sheet that lists the rest) goes last, so it is still
            // there and the files left stay listed by it: the card stays an ordinary ROM card (no leftover file shows
            // up as a game of its own at the next scan) until the player restores the moved files or answers again.
            self.forget_rom_set(&game.id);
            return ImageActionResult {
                ok: false,
                message: t_main(
                    "mainDelete.image.partial",
                    Some(&translate_vars! {
                        "moved" => moved,
                        "total" => order.len(),
                        "file" => file
                    }),
                ),
            };
        }
        self.forget_rom_set(&game.id);
        self.deps.library.mark_rom_removed(&game.id, recomp_id);
        self.deps.log.info(format!(
            "{title}: disc image ({} item(s)) moved to the Recycle Bin; the card starts {recomp_id}",
            order.len()
        ));
        ImageActionResult {
            ok: true,
            message: t_main(
                "mainDelete.image.moved",
                Some(&translate_vars! { "file" => basename(&main) }),
            ),
        }
    }

    /// The folder's size, or why it must not go.
    async fn unpacked_folder_plan(&self, dir: &Path) -> Result<Option<i64>, String> {
        let guards = FolderDeleteRefusalOptions {
            protected_folders: self.protected_folders(),
            app_folders: (self.deps.app_folders)(),
            windows_dir: None,
        };
        if let Some(why) = folder_guard_refusal(dir, &guards) {
            return Err(why);
        }
        let full = resolve(dir);
        let refusal = |name: &str| {
            t_main(
                &format!("mainDelete.unpacked.{name}"),
                Some(&translate_vars! { "folder" => text(&full) }),
            )
        };
        let given = |folder: &&PathBuf| !folder.as_os_str().is_empty();
        // Never a folder right in a known folder (%USERPROFILE%\Games, Documents\My Games...): it may hold every game.
        let parent = key(dirname(&full));
        if guards
            .protected_folders
            .iter()
            .filter(given)
            .any(|known| parent == key(known))
        {
            return Err(refusal("systemFolder"));
        }
        if (self.deps.keep_folders)()
            .iter()
            .filter(given)
            .any(|kept| is_inside(&full, kept) || is_inside(kept, &full))
        {
            return Err(refusal("saves"));
        }
        if tokio::fs::symlink_metadata(&full)
            .await
            .is_ok_and(|st| st.file_type().is_symlink())
        {
            return Err(refusal("link"));
        }
        match self.io.stat(&full).await {
            None => return Err(refusal("gone")),
            Some(st) if !st.dir => return Err(refusal("notFolder")),
            Some(_) => {}
        }
        if self.files_being_sent().iter().any(|s| is_inside(&full, s)) {
            return Err(t_main("mainDelete.unpacked.downloading", None));
        }
        Ok(self.io.folder_size(&full).await)
    }

    async fn trash_unpacked_folder(&self, dir: &Path) -> ImageActionResult {
        if let Err(refusal) = self.unpacked_folder_plan(dir).await {
            return ImageActionResult {
                ok: false,
                message: nothing_deleted(&refusal),
            };
        }
        let full = text(resolve(dir));
        let message = |name: &str| {
            t_main(
                &format!("mainDelete.unpacked.{name}"),
                Some(&translate_vars! { "folder" => &full }),
            )
        };
        if let Err(err) = self.io.trash(Path::new(&full)).await {
            self.deps
                .log
                .warn(format!("{full}: not moved to the Recycle Bin: {err}"));
            return ImageActionResult {
                ok: false,
                message: message("noRecycleBin"),
            };
        }
        self.deps.log.info(format!(
            "unpacked game folder {full} moved to the Recycle Bin"
        ));
        ImageActionResult {
            ok: true,
            message: message("moved"),
        }
    }

    /// Record, then move aside (held_files.rs); a failure puts back what moved.
    async fn hold(&self, paths: &[String], hold_id: &str, before_move: &BeforeMove) -> HoldResult {
        let entries: Vec<HeldEntry> = paths
            .iter()
            .map(|p| HeldEntry {
                original: text(resolve(p)),
                held: held_path_for(p, hold_id),
            })
            .collect();
        if let Err(err) = before_move(entries.clone()).await {
            return HoldResult::Failed {
                message: t_main(
                    "mainDelete.held.noteFailed",
                    Some(&translate_vars! { "error" => err.to_string() }),
                ),
                stuck: Vec::new(),
            };
        }
        match move_aside(&entries, hold_id, &*self.io).await {
            MoveAsideResult::Ok => HoldResult::Ok {
                message: t_main("mainDelete.held.movedAside", None),
                entries,
            },
            MoveAsideResult::Failed { message, stuck } => {
                self.deps.log.warn(format!(
                    "could not move {} aside: {message}",
                    paths.join(", ")
                ));
                HoldResult::Failed {
                    message: if stuck.is_empty() {
                        t_main(
                            "mainDelete.nothingDeletedError",
                            Some(&translate_vars! { "error" => message }),
                        )
                    } else {
                        t_main(
                            "mainDelete.held.stuck",
                            Some(&translate_vars! { "error" => message, "files" => stuck.len() }),
                        )
                    },
                    stuck,
                }
            }
        }
    }

    async fn hold_image(
        &self,
        id: &str,
        recomp_id: &str,
        hold_id: &str,
        options: HoldImageOptions,
    ) -> HoldResult {
        let plan_options = ImagePlanOptions {
            recomp_running: options.recomp_running,
        };
        let (paths, game) = match self.planned_image(id, plan_options).await {
            Ok(planned) => planned,
            Err(message) => {
                return HoldResult::Failed {
                    message,
                    stuck: Vec::new(),
                }
            }
        };
        let main = game.rom_path.clone().unwrap_or_default();
        // The order trash_image uses: the data files first, the card's own file last (restored in reverse).
        let order = image_trash_order(&paths, &main);
        let entries = match self.hold(&order, hold_id, &options.before_move).await {
            HoldResult::Ok { entries, .. } => entries,
            failed => return failed,
        };
        self.forget_rom_set(&game.id);
        self.deps.library.mark_rom_removed(&game.id, recomp_id);
        self.deps.log.info(format!(
            "{}: disc image ({} item(s)) moved aside while {recomp_id} is tested without it",
            display_title(&game),
            entries.len()
        ));
        HoldResult::Ok {
            message: t_main(
                "mainDelete.held.movedFileAside",
                Some(&translate_vars! { "file" => basename(&main) }),
            ),
            entries,
        }
    }

    async fn hold_unpacked_folder(
        &self,
        dir: &Path,
        hold_id: &str,
        options: HoldFolderOptions,
    ) -> HoldResult {
        if let Err(refusal) = self.unpacked_folder_plan(dir).await {
            return HoldResult::Failed {
                message: nothing_deleted(&refusal),
                stuck: Vec::new(),
            };
        }
        let full = text(resolve(dir));
        let held = self
            .hold(std::slice::from_ref(&full), hold_id, &options.before_move)
            .await;
        if held.ok() {
            self.deps.log.info(format!(
                "unpacked game folder {full} moved aside for a test run"
            ));
        }
        held
    }

    async fn release_held(&self, entries: &[HeldEntry], hold_id: &str) -> HeldOutcome {
        let r = trash_held(entries, hold_id, &*self.io).await;
        if r.ok {
            self.deps.log.info(format!(
                "held {}: moved to the Recycle Bin",
                originals(entries)
            ));
        } else {
            self.deps.log.warn(format!(
                "held files not moved to the Recycle Bin: {}",
                r.message
            ));
        }
        HeldOutcome {
            ok: r.ok,
            message: r.message,
            left: r.left,
        }
    }

    async fn restore_held(
        &self,
        entries: &[HeldEntry],
        hold_id: &str,
        card: Option<RestoreCard>,
    ) -> HeldOutcome {
        let r = put_back(entries, hold_id, &*self.io).await;
        if r.restored.is_empty() && !r.ok {
            self.deps
                .log
                .warn(format!("held files not restored: {}", r.message));
        } else {
            self.deps
                .log
                .info(format!("restored {}", originals(&r.restored)));
            if let Some(card) = card {
                let image = key(&card.image);
                if r.restored.iter().any(|e| key(&e.original) == image) {
                    self.forget_rom_set(&card.game_id);
                    self.deps.library.restore_rom_removed(&card.game_id);
                }
            }
        }
        HeldOutcome {
            ok: r.ok,
            message: r.message,
            left: r.left,
        }
    }
}

fn originals(entries: &[HeldEntry]) -> String {
    let originals: Vec<&str> = entries.iter().map(|e| e.original.as_str()).collect();
    originals.join(", ")
}
