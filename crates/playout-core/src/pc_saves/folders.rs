//! Which folders may be a PC game's save folder (PC Saves). The copy restores into this folder and, on a restore,
//! deletes the files in it the copy does not have, so anything broader than one game's saves is refused: drive roots
//! and the folders right below them, the profile (and other users' profiles), AppData and its Local / Roaming /
//! LocalLow, Documents, Saved Games, My Games, Desktop, Downloads, Pictures, Videos, Music and OneDrive themselves
//! (and anything above them), network, device and stream paths (`\\server\share`, `\\?\C:\...`,
//! `C:\folder::$INDEX_ALLOCATION`: aliases the path rules cannot see through), a folder holding the game's programs,
//! links and junctions (the folder itself, one above it or one inside it), PlayOut's own folders, and a folder
//! another game already copies. Sizes are checked here too (and again on every copy, by recomp/cloud).

use std::path::{Path, PathBuf};

use playout_shared::translate_vars;

use crate::i18n::t_main;
use crate::recomp::cloud::{is_writable_save_root, MAX_SYNC_BYTES};
use crate::recomp::saves::{
    is_safe_save_root, list_save_files, SaveContext, SaveFile, MAX_SAVE_FILES,
};
use crate::util::paths::{is_inside, normalize_path, resolve, KnownFolders};

/// A save folder another game uses already (`SaveFolderRules.others`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherSaveFolder {
    pub title: String,
    pub folder: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveFolderRules {
    pub folders: KnownFolders,
    /// The user's Documents folder (it may be redirected to OneDrive).
    pub documents: Option<PathBuf>,
    /// The game's install folder (or its program's folder).
    pub install: Option<PathBuf>,
    /// The game's program.
    pub exe_path: Option<PathBuf>,
    /// PlayOut's own folders: the Emulation folder, its data folder, its install folder, Recompilations, Emulators.
    pub own: Vec<PathBuf>,
    /// The save folders other games use already.
    pub others: Vec<OtherSaveFolder>,
}

/// Files that make a folder a program's, not a save folder (extensions, lower case, without the dot).
const PROGRAM_EXT: [&str; 2] = ["exe", "dll"];

fn overlaps(a: &Path, b: &Path) -> bool {
    is_inside(a, b) || is_inside(b, a)
}

/// The profile's personal folders, never one game's saves (each refused itself, and anything above it).
const PERSONAL: [&str; 10] = [
    "Desktop",
    "Downloads",
    "Pictures",
    "Videos",
    "Music",
    "OneDrive",
    "Favorites",
    "Contacts",
    "Links",
    "Searches",
];

/// Node's `path.isAbsolute`: on Windows a path with a root (`C:\x`, and `\x`, which is on the current drive), never
/// the drive-relative `C:x`.
fn is_absolute(path: &Path) -> bool {
    path.has_root()
}

fn personal_folders(rules: &SaveFolderRules) -> Vec<PathBuf> {
    let home = &rules.folders.user_profile;
    let mut out: Vec<PathBuf> = PERSONAL.iter().map(|n| home.join(n)).collect();
    for name in ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
        let Some(od) = std::env::var_os(name).filter(|v| !v.is_empty()) else {
            continue;
        };
        let od = PathBuf::from(od);
        if !is_absolute(&od) {
            continue;
        }
        out.push(od.clone());
        out.extend(
            ["Documents", "Desktop", "Pictures", "Music", "Videos"]
                .iter()
                .map(|n| od.join(n)),
        );
    }
    out
}

/// `/^[\\/]{2}/.test(path) || path.indexOf(':', 2) !== -1`.
fn is_alias_path(path: &str) -> bool {
    let mut units = path.encode_utf16();
    let is_separator = |unit: Option<u16>| matches!(unit, Some(0x5C | 0x2F));
    let first = units.next();
    let second = units.next();
    if is_separator(first) && is_separator(second) {
        return true;
    }
    // The colon is searched from the third UTF-16 unit on (after "C:").
    units.any(|unit| unit == u16::from(b':'))
}

/// Why `path` cannot be a save folder (a translated sentence), or `None`. Only checks the path itself (no disk).
pub fn refuse_path(path: impl AsRef<Path>, rules: &SaveFolderRules) -> Option<String> {
    let path = path.as_ref();
    // \\server\share (\\localhost\C$ is C:\ again), \\?\ and \\.\ device paths, and "folder::$INDEX_ALLOCATION"
    // streams name folders the rules below would not recognise.
    if is_alias_path(&path.to_string_lossy()) {
        return Some(t_main("mainPcSaves.folder.notPlain", None));
    }
    if !is_absolute(path) {
        return Some(t_main("mainPcSaves.folder.notAbsolute", None));
    }
    let p = resolve(path);
    let too_broad = || Some(t_main("mainPcSaves.folder.tooBroad", None));
    let ctx = SaveContext {
        install: rules.install.clone().unwrap_or_default(),
        folders: rules.folders.clone(),
        documents: rules.documents.clone(),
    };
    if !is_safe_save_root(&p, &ctx) || !is_writable_save_root(&p) {
        return too_broad();
    }
    if personal_folders(rules).iter().any(|g| is_inside(&p, g)) {
        return too_broad();
    }
    // A folder right below a drive root (D:\Stuff), or another user's profile.
    let Some(parent) = p.parent() else {
        // `dirname` of a root is the root itself.
        return too_broad();
    };
    if parent.parent().is_none() {
        return too_broad();
    }
    let profile = resolve(&rules.folders.user_profile);
    let profiles = profile.parent().unwrap_or(&profile);
    if normalize_path(parent) == normalize_path(profiles) {
        return too_broad();
    }
    if let Some(exe_path) = rules
        .exe_path
        .as_deref()
        .filter(|e| !e.as_os_str().is_empty())
    {
        if is_inside(&p, exe_path) {
            return Some(t_main("mainPcSaves.folder.holdsGame", None));
        }
    }
    if rules
        .own
        .iter()
        .any(|o| !o.as_os_str().is_empty() && overlaps(o, &p))
    {
        return Some(t_main("mainPcSaves.folder.ownFolder", None));
    }
    if let Some(other) = rules.others.iter().find(|o| overlaps(&o.folder, &p)) {
        return Some(t_main(
            "mainPcSaves.folder.usedBy",
            Some(&translate_vars! { "title" => other.title.clone() }),
        ));
    }
    None
}

/// The folder's saves: their size and count, or a translated refusal.
#[derive(Debug, Clone)]
pub struct FolderMeasure {
    pub files: Vec<SaveFile>,
    pub bytes: i64,
}

/// Entries looked at for links before giving up (the file count limit refuses such a folder anyway).
const MAX_LINK_SCAN: u64 = MAX_SAVE_FILES as u64 * 2;

/// `fs.promises.realpath`: the path with every link, junction and substituted drive resolved. `canonicalize`
/// answers with a `\\?\` prefix on Windows, which `realpath` does not have.
async fn realpath(path: &Path) -> std::io::Result<PathBuf> {
    let real = tokio::fs::canonicalize(path).await?;
    let text = real.to_string_lossy();
    if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
        return Ok(PathBuf::from(format!("\\\\{rest}")));
    }
    if let Some(rest) = text.strip_prefix("\\\\?\\") {
        return Ok(PathBuf::from(rest.to_string()));
    }
    Ok(real)
}

/// The first link or junction inside `dir` (its path below `dir`), or `None`. The save listing skips links, so saves
/// behind one would never be copied, and a restore would write through it into another folder.
///
/// PORT-NOTE: Node's listing calls every Windows reparse point a link, OneDrive's cloud files too, so the TS refused a
/// save folder in OneDrive for "links" the save listing (recomp/saves) does copy. Only real links and junctions count
/// here, as in that listing.
pub async fn find_link_inside(dir: impl AsRef<Path>) -> Option<String> {
    let dir = dir.as_ref();
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    let mut seen: u64 = 0;
    while let Some(d) = stack.pop() {
        // A folder that cannot be listed counts as empty.
        let Ok(mut entries) = tokio::fs::read_dir(&d).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            seen += 1;
            if seen > MAX_LINK_SCAN {
                return None;
            }
            let p = entry.path();
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };
            if file_type.is_symlink() {
                let rel = p.strip_prefix(dir).unwrap_or(&p);
                return Some(rel.to_string_lossy().into_owned());
            }
            if file_type.is_dir() {
                stack.push(p);
            }
        }
    }
    None
}

/// `Math.round` of a number that is not negative.
fn round(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

/// Check `path` on disk: a real folder (not a link or junction, nor reached through one, nor holding one, which a
/// restore would write through), not holding programs, at most MAX_SAVE_FILES files and MAX_SYNC_BYTES. Fails with a
/// translated error when refused. Run when the folder is chosen and again before every copy.
pub async fn check_save_folder(
    path: impl AsRef<Path>,
    rules: &SaveFolderRules,
) -> anyhow::Result<FolderMeasure> {
    let path = path.as_ref();
    if let Some(refused) = refuse_path(path, rules) {
        return Err(anyhow::Error::msg(refused));
    }
    let p = resolve(path);
    let not_folder = || {
        anyhow::Error::msg(t_main(
            "mainPcSaves.folder.notFolder",
            Some(&translate_vars! { "path" => p.to_string_lossy() }),
        ))
    };
    let link = || anyhow::Error::msg(t_main("mainPcSaves.folder.link", None));
    let st = match tokio::fs::symlink_metadata(&p).await {
        Ok(st) => st,
        Err(_) => return Err(not_folder()),
    };
    if st.file_type().is_symlink() {
        return Err(link());
    }
    if !st.is_dir() {
        return Err(not_folder());
    }
    // A folder reached through a junction, a mapped or substituted drive above it is another folder than it says
    // (realpath sees through all of them).
    let real = realpath(&p).await.unwrap_or_else(|_| p.clone());
    if normalize_path(&real) != normalize_path(&p) {
        return Err(link());
    }
    if let Some(name) = find_link_inside(&p).await {
        return Err(anyhow::Error::msg(t_main(
            "mainPcSaves.folder.holdsLink",
            Some(&translate_vars! { "name" => name }),
        )));
    }
    let files: Vec<SaveFile> = match list_save_files(std::slice::from_ref(&p)).await {
        Ok(files) => files,
        Err(err) => {
            let too_many = t_main(
                "mainRecomp.saves.tooManyFiles",
                Some(&translate_vars! {
                    "folder" => p.to_string_lossy(),
                    "max" => MAX_SAVE_FILES as i64,
                }),
            );
            if err.to_string() == too_many {
                // The original error stays as the cause.
                return Err(err.context(t_main(
                    "mainPcSaves.folder.tooManyFiles",
                    Some(&translate_vars! { "max" => MAX_SAVE_FILES as i64 }),
                )));
            }
            return Err(err);
        }
    };
    let holds_programs = files.iter().any(|f| {
        Path::new(&f.rel)
            .extension()
            .map(|ext| ext.to_string_lossy().to_lowercase())
            .is_some_and(|ext| PROGRAM_EXT.contains(&ext.as_str()))
    });
    if holds_programs {
        return Err(anyhow::Error::msg(t_main(
            "mainPcSaves.folder.holdsPrograms",
            None,
        )));
    }
    let bytes: i64 = files.iter().map(|f| f.size as i64).sum();
    if bytes > MAX_SYNC_BYTES as i64 {
        return Err(anyhow::Error::msg(t_main(
            "mainPcSaves.folder.tooLarge",
            Some(&translate_vars! {
                "size" => round(bytes as f64 / 1_048_576.0),
                "max" => MAX_SYNC_BYTES as f64 / 1_048_576.0,
            }),
        )));
    }
    Ok(FolderMeasure { files, bytes })
}

/// Whether the folder that holds a save folder that is gone is still there, as itself (not through a link): then the
/// game has only not made its save folder (again), and it may be made. Otherwise the folder moved (the game with it).
pub async fn parent_still_there(folder: impl AsRef<Path>) -> bool {
    let resolved = resolve(folder.as_ref());
    // `dirname` of a root is the root itself.
    let parent = resolved.parent().unwrap_or(&resolved).to_path_buf();
    let Ok(st) = tokio::fs::symlink_metadata(&parent).await else {
        return false;
    };
    if !st.is_dir() || st.file_type().is_symlink() {
        return false;
    }
    match realpath(&parent).await {
        Ok(real) => normalize_path(&real) == normalize_path(&parent),
        Err(_) => false,
    }
}
