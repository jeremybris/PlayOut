//! What Settings › Library can generate: the ROM folder or an Emulation folder (port of
//! `src/main/emulation/generated-folders.ts`).

use std::fmt;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::str::FromStr;

use playout_shared::pc_saves::PC_SAVES_FOLDER;
use playout_shared::recomp::RECOMP_SAVES_FOLDER;
use serde::{Deserialize, Serialize};

use super::emulation_folders::{EMUDECK_ROM_SUBFOLDERS, EMUDECK_ROM_SYSTEMS, EMULATION_FOLDERS};
use super::find_rules::join;
use super::ps3_hdd::UPDATES_DLC_FOLDERS;

/// What Settings › Library can generate: the ROM folder (one folder per ES-DE system) or an Emulation folder (the
/// bios / hdpacks / roms / saves / storage / texturepacks / tools layout EmuDeck sets up for ES-DE).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GeneratedFolderKind {
    #[serde(rename = "roms")]
    Roms,
    #[serde(rename = "emulation")]
    Emulation,
}

impl GeneratedFolderKind {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            GeneratedFolderKind::Roms => "roms",
            GeneratedFolderKind::Emulation => "emulation",
        }
    }

    /// The folder Generate makes in the picked folder (`GENERATED_FOLDER_NAMES[kind]`).
    pub const fn folder_name(&self) -> &'static str {
        match self {
            GeneratedFolderKind::Roms => "roms",
            GeneratedFolderKind::Emulation => "Emulation",
        }
    }
}

impl fmt::Display for GeneratedFolderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GeneratedFolderKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "roms" => Ok(GeneratedFolderKind::Roms),
            "emulation" => Ok(GeneratedFolderKind::Emulation),
            other => Err(anyhow::anyhow!("unknown generated folder kind '{other}'")),
        }
    }
}

/// The folder Generate makes in the picked folder.
pub const GENERATED_FOLDER_NAMES: &[(GeneratedFolderKind, &str)] = &[
    (
        GeneratedFolderKind::Roms,
        GeneratedFolderKind::Roms.folder_name(),
    ),
    (
        GeneratedFolderKind::Emulation,
        GeneratedFolderKind::Emulation.folder_name(),
    ),
];

/// The ROM folder's system folders: ES-DE's systems, plus EmuDeck's extra ones for the Emulation folder.
fn rom_systems(kind: GeneratedFolderKind, system_ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = system_ids.to_vec();
    if kind == GeneratedFolderKind::Emulation {
        for id in EMUDECK_ROM_SYSTEMS.iter() {
            let id = id.to_string();
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// Node's `join(...path.split('/'))` for a plain relative path: the platform's separator between its parts.
fn platform_path(path: &str) -> String {
    path.split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(&MAIN_SEPARATOR.to_string())
}

/// Every folder to create, relative to the generated folder (forward slashes become the platform's separator).
/// roms: one folder per system, named by its ES-DE id (snes, psx, n64, …). Emulation: EmuDeck's folders, with
/// roms/<system> for every ES-DE and EmuDeck system, "Updates and DLC" (Switch, Xbox360, and PS3 with RPCS3's
/// dev_hdd0), PlayOut's own "Recompilations Saves" (copies of recompilation saves, the recomp cloud) and "PC Saves"
/// (copies of the saves of PC games the user added, pc_saves).
pub fn generated_folder_plan(kind: GeneratedFolderKind, system_ids: &[String]) -> Vec<String> {
    let systems = rom_systems(kind, system_ids);
    if kind == GeneratedFolderKind::Roms {
        return systems;
    }
    let mut out: Vec<String> = EMULATION_FOLDERS.iter().map(|f| f.to_string()).collect();
    out.push("roms".to_string());
    out.extend(systems.iter().map(|id| format!("roms/{id}")));
    out.extend(EMUDECK_ROM_SUBFOLDERS.iter().map(|f| f.to_string()));
    // Games' updates and DLC per console; the PS3's is RPCS3's hard drive (Updates and DLC/PS3/dev_hdd0).
    out.extend(UPDATES_DLC_FOLDERS.iter().map(|f| f.to_string()));
    // PlayOut's copies of recompilation saves (they reach other PCs with the Emulation folder sync).
    out.push(RECOMP_SAVES_FOLDER.to_string());
    // And of the saves of PC games the user added (PC Saves).
    out.push(PC_SAVES_FOLDER.to_string());
    out.iter().map(|path| platform_path(path)).collect()
}

/// The folder generated inside `parent`: `parent` itself when it is already named like it (case-insensitive: a
/// picked "D:\ROMS" is the ROM folder), else a "roms" / "Emulation" folder in it.
pub fn generated_folder_path(kind: GeneratedFolderKind, parent: impl AsRef<Path>) -> PathBuf {
    let parent = parent.as_ref();
    let name = kind.folder_name();
    let base = parent
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if base.to_lowercase() == name.to_lowercase() {
        parent.to_path_buf()
    } else {
        join(parent, name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GeneratedFolders {
    /// The roms or Emulation folder that was generated.
    pub path: PathBuf,
    /// Folders made now.
    pub created: u32,
    /// Folders that were already there (kept as they were, with whatever they hold).
    pub existing: u32,
}

async fn is_directory(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|stats| stats.is_dir())
}

/// Create the empty roms or Emulation folder structure inside `parent`. Only creates folders: nothing that exists
/// is changed, moved or deleted. Fails when a folder cannot be created (no permission, a file in the way).
pub async fn generate_folders(
    kind: GeneratedFolderKind,
    parent: impl AsRef<Path>,
    system_ids: &[String],
) -> anyhow::Result<GeneratedFolders> {
    generate_folders_at(kind, generated_folder_path(kind, parent), system_ids).await
}

/// The same folders made in `root` itself, whatever its name (an Emulation folder the user moved to a folder named
/// otherwise). Only creates folders.
pub async fn generate_folders_at(
    kind: GeneratedFolderKind,
    root: impl AsRef<Path>,
    system_ids: &[String],
) -> anyhow::Result<GeneratedFolders> {
    let root = root.as_ref();
    let mut created = 0;
    let mut existing = 0;
    let mut relatives = vec![String::new()];
    relatives.extend(generated_folder_plan(kind, system_ids));
    for relative in relatives {
        let dir = if relative.is_empty() {
            root.to_path_buf()
        } else {
            join(root, &relative)
        };
        if is_directory(&dir).await {
            existing += 1;
            continue;
        }
        tokio::fs::create_dir_all(&dir).await.map_err(|err| {
            anyhow::Error::new(err).context(format!("cannot create the folder {}", dir.display()))
        })?;
        created += 1;
    }
    Ok(GeneratedFolders {
        path: root.to_path_buf(),
        created,
        existing,
    })
}
