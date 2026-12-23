//! A ROM game's texture packs go with its download from a host: the folders in the host's Emulation\texturepacks
//! named after the game's serial or id (texturepacks\pcsx2\SLUS-20777, texturepacks\dolphin\GALE01) travel as
//! 'Texture Packs/<emulator>/<folder>/...' (TEXTURE_AREA), and land in the client's own Emulation\texturepacks.

use std::path::{Path, PathBuf};

use futures::future::{BoxFuture, FutureExt};
use serde::{Deserialize, Serialize};

use crate::emulation::disc_id::{normalize_game_id, GameIdKind};
use crate::util::fs::{list_dir, Dirent};
use crate::util::zip::safe_entry_path;

/// The first path segment of a set's texture pack files on the wire.
pub const TEXTURE_AREA: &str = "Texture Packs";

/// The texture packs folder of an Emulation folder (where the emulators' texture folders point).
pub fn texture_packs_dir(emulation_dir: impl AsRef<Path>) -> PathBuf {
    emulation_dir.as_ref().join("texturepacks")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TexturePackEmulator {
    /// Its folder in texturepacks (emulator_setup/configure.rs links the emulator's own texture folder there).
    pub folder: &'static str,
    /// The ROM systems (systems.json ids) whose games it plays.
    pub systems: &'static [&'static str],
    /// The kind of id its per-game folders are named after.
    pub kind: GameIdKind,
    /// Where the per-game folders are inside its folder (Azahar: textures\<title id>); default: right in it.
    pub parent: Option<&'static str>,
    /// Folders at the top of a game's texture folder that the emulator writes itself (its texture dumps), not part of
    /// a pack: never sent (case-insensitive).
    pub skip: &'static [&'static str],
}

/// Every emulator folder in texturepacks that holds per-game texture packs, by the systems it plays.
pub const TEXTURE_PACK_EMULATORS: &[TexturePackEmulator] = &[
    // PCSX2: textures\SLUS-20777\replacements
    TexturePackEmulator {
        folder: "pcsx2",
        systems: &["ps2"],
        kind: GameIdKind::Serial,
        parent: None,
        skip: &["dumps"],
    },
    // DuckStation: textures\SLUS-00594
    TexturePackEmulator {
        folder: "duckstation",
        systems: &["psx"],
        kind: GameIdKind::Serial,
        parent: None,
        skip: &["dumps"],
    },
    // PPSSPP: TEXTURES\ULUS10336 (its own dumps in ULUS10336\new)
    TexturePackEmulator {
        folder: "ppsspp",
        systems: &["psp"],
        kind: GameIdKind::Serial,
        parent: None,
        skip: &["new"],
    },
    // Dolphin: Load\Textures\GALE01 (or the three-letter GAL for every region)
    TexturePackEmulator {
        folder: "dolphin",
        systems: &["gc", "wii"],
        kind: GameIdKind::Gamecube,
        parent: None,
        skip: &[],
    },
    // Flycast: textures\<product number>
    TexturePackEmulator {
        folder: "flycast",
        systems: &["dreamcast"],
        kind: GameIdKind::Dreamcast,
        parent: None,
        skip: &[],
    },
    // Azahar: load\textures\<title id>
    TexturePackEmulator {
        folder: "azahar",
        systems: &["n3ds"],
        kind: GameIdKind::N3ds,
        parent: Some("textures"),
        skip: &[],
    },
    // Ryujinx: mods\contents\<title id>
    TexturePackEmulator {
        folder: "ryujinx",
        systems: &["switch"],
        kind: GameIdKind::Switch,
        parent: Some("contents"),
        skip: &[],
    },
];

/// The texture pack emulators of a ROM system (none for most).
pub fn texture_pack_emulators_for(system_id: &str) -> Vec<TexturePackEmulator> {
    TEXTURE_PACK_EMULATORS
        .iter()
        .filter(|e| e.systems.contains(&system_id))
        .copied()
        .collect()
}

/// The kind of id a system's games are matched by, or None when no emulator folder takes its texture packs.
pub fn game_id_kind_of(system_id: &str) -> Option<GameIdKind> {
    texture_pack_emulators_for(system_id)
        .first()
        .map(|e| e.kind)
}

/// Ids shorter than this (normalized) never match a folder: too likely to be the start of something else.
const MIN_ID_LENGTH: usize = 6;

/// Whether a per-game texture folder belongs to a game with these ids: its normalized name (normalize_game_id) is an
/// id, or starts with one not followed by another character of the id (SLUS-20777, SLUS_20777 HD, SLUS-20777 - God of
/// War; not SLUS-207771). A Dolphin folder may also be the three-letter id prefix all regions share (GAL for GALE01).
/// No title matching: a folder without the id in its name is not taken.
pub fn is_texture_folder_of<S: AsRef<str>>(name: &str, ids: &[S], kind: GameIdKind) -> bool {
    let folder = normalize_game_id(name);
    if folder.is_empty() {
        return false;
    }
    let continues_id = |c: char| match kind {
        GameIdKind::N3ds | GameIdKind::Switch => c.is_ascii_digit() || ('A'..='F').contains(&c),
        _ => c.is_ascii_digit(),
    };
    for raw in ids {
        let id = normalize_game_id(raw.as_ref());
        let length = id.chars().count();
        if kind == GameIdKind::Gamecube && length == 6 && id.chars().take(3).eq(folder.chars()) {
            return true;
        }
        if length < MIN_ID_LENGTH {
            continue;
        }
        if let Some(rest) = folder.strip_prefix(id.as_str()) {
            if !rest.starts_with(continues_id) {
                return true;
            }
        }
    }
    false
}

/// The paths the texture pack area takes, as segments after TEXTURE_AREA:
/// `<emulator>/[<parent>/]<game folder>/<file...>` for a known emulator folder, at least one file deep. Others are
/// refused on both PCs.
pub fn is_texture_pack_transfer_path<S: AsRef<str>>(segments: &[S]) -> bool {
    let segment = |at: usize| segments.get(at).map(|s| s.as_ref().to_lowercase());
    let Some(first) = segment(0) else {
        return false;
    };
    let Some(emulator) = TEXTURE_PACK_EMULATORS.iter().find(|e| e.folder == first) else {
        return false;
    };
    let mut at = 1;
    if let Some(parent) = emulator.parent {
        if segment(1).as_deref() != Some(parent) {
            return false;
        }
        at = 2;
    }
    // The game folder, then at least one more segment (the file).
    segments.len() >= at + 2 && segments.iter().all(|s| !s.as_ref().is_empty())
}

/// One texture pack file: its path relative to texturepacks ('/'-separated) and its size.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TexturePackFile {
    pub path: String,
    pub size: i64,
}

/// More files than any texture pack holds; past it the rest is left out.
const MAX_TEXTURE_FILES: usize = 200_000;
/// Folder depth inside a game's texture folder.
const MAX_DEPTH: usize = 24;

/// A folder that is really there, not a link to one (a symbolic link, a junction).
fn is_own_folder(entry: &Dirent) -> bool {
    entry.is_directory() && !entry.is_symbolic_link()
}

/// Every file under the folder `abs`, added to `files` under the path `rel`.
fn add_tree<'a>(
    files: &'a mut Vec<TexturePackFile>,
    abs: PathBuf,
    rel: String,
    depth: usize,
    skip: &'a [&'a str],
) -> BoxFuture<'a, ()> {
    async move {
        for entry in list_dir(&abs).await {
            if files.len() >= MAX_TEXTURE_FILES {
                return;
            }
            if entry.is_symbolic_link() {
                continue;
            }
            let child_rel = format!("{rel}/{}", entry.name);
            if entry.is_directory() {
                // The emulator's own texture dumps at the top of the game's folder stay on the host.
                if depth == 0 && skip.contains(&entry.name.to_lowercase().as_str()) {
                    continue;
                }
                if depth < MAX_DEPTH {
                    add_tree(&mut *files, entry.path, child_rel, depth + 1, skip).await;
                }
            } else if entry.is_file() && safe_entry_path(&child_rel).is_some() {
                let Ok(stat) = tokio::fs::symlink_metadata(&entry.path).await else {
                    continue;
                };
                if stat.is_file() {
                    files.push(TexturePackFile {
                        path: child_rel,
                        size: i64::try_from(stat.len()).unwrap_or(i64::MAX),
                    });
                }
            }
        }
    }
    .boxed()
}

/// The texture pack files of a game in `tex_dir` (Emulation\texturepacks): every file under each per-game folder that
/// is_texture_folder_of matches, in the folders of the emulators that play `system_id`. Links (symbolic links,
/// junctions) are never followed, and names a client would refuse are left out.
pub async fn texture_pack_files<S: AsRef<str>>(
    tex_dir: impl AsRef<Path>,
    system_id: &str,
    ids: &[S],
) -> Vec<TexturePackFile> {
    let mut files: Vec<TexturePackFile> = Vec::new();
    if ids.is_empty() {
        return files;
    }
    let tex_dir = tex_dir.as_ref();
    for emulator in texture_pack_emulators_for(system_id) {
        // The emulator's folder is found whatever its case (PPSSPP's TEXTURES, say, if a user made it).
        let top = list_dir(tex_dir)
            .await
            .into_iter()
            .find(|e| is_own_folder(e) && e.name.to_lowercase() == emulator.folder);
        let Some(top) = top else {
            continue;
        };
        let mut base = top.path;
        let mut rel = emulator.folder.to_string();
        if let Some(parent_name) = emulator.parent {
            let parent = list_dir(&base)
                .await
                .into_iter()
                .find(|e| is_own_folder(e) && e.name.to_lowercase() == parent_name);
            let Some(parent) = parent else {
                continue;
            };
            base = parent.path;
            rel = format!("{rel}/{parent_name}");
        }
        for entry in list_dir(&base).await {
            if !is_own_folder(&entry) || !is_texture_folder_of(&entry.name, ids, emulator.kind) {
                continue;
            }
            let entry_rel = format!("{rel}/{}", entry.name);
            add_tree(&mut files, entry.path, entry_rel, 0, emulator.skip).await;
        }
    }
    files
}
