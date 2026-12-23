//! What the Emulation folder sync covers. Paths travel between PCs relative to the Emulation folder, with forward
//! slashes and their own letter case; they are compared by `sync_key` (lower case), since Windows does not tell
//! "Saves" from "saves".
//!
//! Left out:
//! - `roms` and `texturepacks` (the user's choice), with everything in them, at the top of the folder;
//! - `Updates and DLC` (the user's choice): games' updates and DLC, per console; a game's go with its download
//!   instead (PS3: ps3_hdd_files; Switch / Xbox 360: updates_dlc_files), and a game already downloaded gets the ones
//!   it lacks after a refresh (streaming_service.rs fetch_missing_updates). It is named in the manifest's exclusions
//!   too (UPDATES_DLC_KEY), so an older PlayOut on the other PC leaves it alone as well;
//! - the ROM folder, when it is another folder inside the Emulation folder;
//! - the leftovers of PlayOut's own work: a sync's files in progress (`.playout-sync`) and the emulator setup's
//!   junction probes and moved folders (`.playout-new`, `.playout-old`, `.playout-old-2`...).
//!
//! Kept in: "Recompilations Saves" and "PC Saves", the copies of recompilation saves (recomp/cloud.rs) and of the
//! saves of PC games the user added (pc_saves): this sync is how they reach the other PC. Their work in progress uses
//! the `.playout-new` / `.playout-old` names above, and their backups stay outside the Emulation folder.
//! Junctions and other links are never followed or copied (the walker skips them): each PC's emulator setup makes
//! its own, pointing at that PC's folders.

use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::sync::LazyLock;

use regex::Regex;

use crate::util::zip::safe_entry_path;

pub const EXCLUDED_TOP: [&str; 2] = ["roms", "texturepacks"];

/// PlayOut's own in-progress names, anywhere in the tree.
static OWN_LEFTOVER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.playout-(sync|new|old(-[0-9]+)?)$").expect("static regex"));

/// The file that names an Emulation folder for the sync (a random id, made the first time the folder is synced). A
/// folder without it, or with another one, is not the folder last synced (new, moved, emptied, another drive): the
/// comparison starts over and merges, so it never reads as "every file was deleted".
pub const FOLDER_ID_FILE: &str = ".playout-sync-id";

/// The comparison key of a relative path: forward slashes, lower case.
pub fn sync_key(relative: &str) -> String {
    relative.replace('\\', "/").to_lowercase()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncScope {
    /// Extra excluded folders, relative keys (the ROM folder when it is inside the Emulation folder).
    pub extra_excluded: Vec<String>,
}

/// Whether `key` is `folder` or something under it (both sync keys).
pub(crate) fn at_or_under(key: &str, folder: &str) -> bool {
    key.strip_prefix(folder)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether a relative path (file or folder) is left out of the sync.
pub fn is_excluded(relative: &str, scope: &SyncScope) -> bool {
    let key = sync_key(relative);
    let top = key.split('/').next().unwrap_or_default();
    if EXCLUDED_TOP.contains(&top) {
        return true;
    }
    if scope.extra_excluded.iter().any(|x| at_or_under(&key, x)) {
        return true;
    }
    if key == FOLDER_ID_FILE {
        return true;
    }
    key.split('/').any(|part| OWN_LEFTOVER.is_match(part))
}

/// A relative path received from the other PC, checked: inside the folder (no drive letters, '..', or characters
/// Windows refuses) and not excluded. Returns it with forward slashes, or None. (What is no text at all never gets
/// here: EmulationManifest and the host service drop it.)
pub fn clean_sync_path(relative: &str, scope: &SyncScope) -> Option<String> {
    if relative.encode_utf16().count() > 1024 {
        return None;
    }
    let clean = safe_entry_path(relative)?.replace(MAIN_SEPARATOR, "/");
    (!is_excluded(&clean, scope)).then_some(clean)
}

/// The absolute path of a checked relative path under `root`.
pub fn absolute_path(root: impl AsRef<Path>, relative: &str) -> PathBuf {
    let mut path = root.as_ref().to_path_buf();
    path.extend(relative.split('/').filter(|part| !part.is_empty()));
    path
}

/// RPCS3's dev_hdd0 where PlayOut kept it before 0.1.109. It now lives in Updates and DLC/PS3 (never synced; a game's
/// updates and DLC go with its download), and each PC moves its own copy there. Left out so that move never reads as
/// a deletion on another PC that has not moved its copy yet (this PC's manifest names it as excluded, so an older
/// client keeps it).
pub const OLD_PS3_HDD: &str = "storage/rpcs3/dev_hdd0";

/// Emulation\Updates and DLC, as a sync key: never synced (see the top of this file).
pub const UPDATES_DLC_KEY: &str = "updates and dlc";

/// Extra exclusions: the old PS3 HDD place (OLD_PS3_HDD), Updates and DLC (UPDATES_DLC_KEY), and the ROM folder when
/// it lies inside the Emulation folder (but is not its `roms`).
pub fn scope_for(root: impl AsRef<Path>, roms_root: Option<&Path>) -> SyncScope {
    let comparable = |path: &Path| {
        path.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
            .replace('/', "\\")
    };
    let mut extra_excluded = vec![OLD_PS3_HDD.to_string(), UPDATES_DLC_KEY.to_string()];
    if let Some(roms_root) = roms_root.filter(|roms| !roms.as_os_str().is_empty()) {
        let a = comparable(root.as_ref()) + "\\";
        let b = comparable(roms_root);
        // The same folder leaves nothing to name: only one below it does.
        if let Some(inside) = b.strip_prefix(&a).filter(|inside| !inside.is_empty()) {
            extra_excluded.push(sync_key(inside));
        }
    }
    SyncScope { extra_excluded }
}
