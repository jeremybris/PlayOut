//! Where the Emulation folder may be. It holds the user's saves, BIOS files and ROMs, so it must outlive PlayOut: it
//! is never inside PlayOut's install folder (the uninstaller and every update empty that folder) nor inside PlayOut's
//! data folder (%APPDATA%\playout, which a reinstall on a clean profile does not have). Its default is
//! Documents\Emulation.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use playout_shared::types::ParseEnumError;
use serde::{Deserialize, Serialize};

use crate::emulation::generated_folders::{generated_folder_path, GeneratedFolderKind};
use crate::streaming::emulation_sync::rules::FOLDER_ID_FILE;
use crate::util::install_move::old_default_install_dir;
use crate::util::paths::{lexical_normalize, resolve};

/// The default Emulation folder: Documents\Emulation.
pub fn documents_emulation_dir(documents: impl AsRef<Path>) -> PathBuf {
    // Node's join normalizes: the result is written to settings.json as text.
    lexical_normalize(documents.as_ref().join("Emulation"))
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ForbiddenKind {
    #[serde(rename = "install")]
    Install,
    #[serde(rename = "data")]
    Data,
}

/// The kind of a [`ForbiddenRoot`] (the same type under the name of its field's owner).
pub type ForbiddenRootKind = ForbiddenKind;

impl ForbiddenKind {
    /// Every value, in the order of the original union.
    pub const ALL: &'static [ForbiddenKind] = &[ForbiddenKind::Install, ForbiddenKind::Data];

    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            ForbiddenKind::Install => "install",
            ForbiddenKind::Data => "data",
        }
    }
}

impl std::str::FromStr for ForbiddenKind {
    type Err = ParseEnumError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "install" => Ok(ForbiddenKind::Install),
            "data" => Ok(ForbiddenKind::Data),
            _ => Err(ParseEnumError {
                type_name: "ForbiddenKind",
                value: s.to_string(),
            }),
        }
    }
}

impl std::fmt::Display for ForbiddenKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ForbiddenRoot {
    pub path: PathBuf,
    pub kind: ForbiddenKind,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ForbiddenRootsInput {
    /// The folder PlayOut.exe runs from (only an installed, packaged PlayOut: a dev run's is not one).
    pub exe_dir: Option<PathBuf>,
    /// The install folder the installer recorded (HKCU\Software\PlayOut InstallDir), when known.
    pub install_dir: Option<PathBuf>,
    /// %LOCALAPPDATA%: PlayOut's per-user install folder before 0.9.21 (Programs\PlayOut).
    pub local_app_data: Option<PathBuf>,
    /// PlayOut's data folder (userData).
    pub user_data: PathBuf,
}

/// A path the TS code treats as absent (`null`, `undefined` or '').
fn present(path: Option<&Path>) -> Option<&Path> {
    path.filter(|path| !path.as_os_str().is_empty())
}

/// The folders the Emulation folder must stay out of, without duplicates.
pub fn forbidden_roots(input: ForbiddenRootsInput) -> Vec<ForbiddenRoot> {
    let mut out: Vec<ForbiddenRoot> = Vec::new();
    let mut add = |path: Option<&Path>, kind: ForbiddenKind| {
        let Some(path) = present(path) else {
            return;
        };
        let key = comparable(path);
        if !out.iter().any(|r| comparable(&r.path) == key) {
            out.push(ForbiddenRoot {
                path: resolve(path),
                kind,
            });
        }
    };
    add(input.exe_dir.as_deref(), ForbiddenKind::Install);
    add(input.install_dir.as_deref(), ForbiddenKind::Install);
    if let Some(local_app_data) = present(input.local_app_data.as_deref()) {
        add(
            Some(old_default_install_dir(local_app_data).as_path()),
            ForbiddenKind::Install,
        );
    }
    add(Some(input.user_data.as_path()), ForbiddenKind::Data);
    out
}

/// The root of a resolved path (`path.parse(resolved).root`): its drive or share and the separator after it.
pub(crate) fn root_of(resolved: &Path) -> PathBuf {
    let mut root = PathBuf::new();
    for component in resolved.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => root.push(component.as_os_str()),
            _ => break,
        }
    }
    root
}

/// A path for comparisons: no \\?\ prefix, resolved, no trailing separator, lower case.
pub fn comparable(path: impl AsRef<Path>) -> String {
    let text = path.as_ref().to_string_lossy();
    let raw = text
        .strip_prefix("\\\\?\\")
        .or_else(|| text.strip_prefix("\\??\\"))
        .unwrap_or(&text);
    let resolved_path = resolve(raw);
    let resolved = resolved_path.to_string_lossy();
    let root = root_of(&resolved_path);
    let trimmed = if resolved.len() > root.to_string_lossy().len() {
        resolved.trim_end_matches(['\\', '/'])
    } else {
        &*resolved
    };
    trimmed.replace('/', "\\").to_lowercase()
}

/// True when `child` is `parent` or inside it (case-insensitive, slashes and trailing separators ignored).
pub fn is_same_or_inside(parent: impl AsRef<Path>, child: impl AsRef<Path>) -> bool {
    let a = comparable(parent);
    let b = comparable(child);
    if a == b {
        return true;
    }
    if a.ends_with('\\') {
        b.starts_with(&a)
    } else {
        b.starts_with(&format!("{a}\\"))
    }
}

/// `fs.realpath`'s answer has no \\?\ prefix; `canonicalize`'s has one on Windows.
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
        return PathBuf::from(format!("\\\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix("\\\\?\\") {
        return PathBuf::from(rest.to_string());
    }
    path
}

/// The real path of `path`: its deepest existing folder resolved through junctions and links, with the missing rest
/// added back. A folder reached through a junction into the install folder counts as inside it.
pub async fn real_path_of(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    let mut existing = resolve(path);
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match tokio::fs::canonicalize(&existing).await {
            Ok(real) => {
                let mut real = without_verbatim_prefix(real);
                for name in rest.iter().rev() {
                    real.push(name);
                }
                return real;
            }
            Err(_) => {
                let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
                    // The root itself cannot be resolved: the path as it is.
                    return resolve(path);
                };
                rest.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
        }
    }
}

/// Which forbidden folder `dir` is in (itself or below it, also through links), or None when it may be used.
pub async fn forbidden_kind_of(
    dir: impl AsRef<Path>,
    roots: &[ForbiddenRoot],
) -> Option<ForbiddenKind> {
    let dir = dir.as_ref();
    let real = real_path_of(dir).await;
    let candidates = [resolve(dir), real];
    for root in roots {
        let root_real = real_path_of(&root.path).await;
        for candidate in &candidates {
            for base in [&root.path, &root_real] {
                if is_same_or_inside(base, candidate) {
                    return Some(root.kind);
                }
            }
        }
    }
    None
}

/// Same check, synchronous and without resolving links (settings patches).
pub fn forbidden_kind_of_sync(
    dir: impl AsRef<Path>,
    roots: &[ForbiddenRoot],
) -> Option<ForbiddenKind> {
    let dir = dir.as_ref();
    roots
        .iter()
        .find(|root| is_same_or_inside(&root.path, dir))
        .map(|root| root.kind)
}

/// The folders an Emulation folder has at its top (EmuDeck's layout), any of which marks a folder as one.
const EMULATION_MARKERS: [&str; 5] = ["roms", "bios", "saves", "Updates and DLC", FOLDER_ID_FILE];

/// `fs.readdir(dir).catch(() => [])`: the names in `dir`, none when it cannot be listed.
async fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return names;
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => names.push(entry.file_name().to_string_lossy().into_owned()),
            Ok(None) => return names,
            Err(_) => return Vec::new(),
        }
    }
}

/// Whether `dir` is laid out like an Emulation folder.
pub async fn looks_like_emulation_folder(dir: impl AsRef<Path>) -> bool {
    let names = names_in(dir.as_ref()).await;
    let lower: HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    EMULATION_MARKERS
        .iter()
        .any(|m| lower.contains(&m.to_lowercase()))
}

/// Whether `dir` exists and holds anything.
pub async fn has_content(dir: impl AsRef<Path>) -> bool {
    !names_in(dir.as_ref()).await.is_empty()
}

/// What a pick is for (`targetForPick`'s `kind`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TargetForPickKind {
    #[serde(rename = "choose")]
    Choose,
    #[serde(rename = "generate")]
    Generate,
}

impl TargetForPickKind {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            TargetForPickKind::Choose => "choose",
            TargetForPickKind::Generate => "generate",
        }
    }
}

impl std::str::FromStr for TargetForPickKind {
    type Err = ParseEnumError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "choose" => Ok(TargetForPickKind::Choose),
            "generate" => Ok(TargetForPickKind::Generate),
            _ => Err(ParseEnumError {
                type_name: "TargetForPickKind",
                value: s.to_string(),
            }),
        }
    }
}

/// The Emulation folder a pick names. 'generate': an Emulation folder inside it (the picked folder itself when it is
/// named Emulation). 'choose': the picked folder when it is named Emulation, looks like one, or is empty; else an
/// Emulation folder inside it, so a move never pours the Emulation folder's contents into a folder of other things.
pub async fn target_for_pick(kind: TargetForPickKind, picked: impl AsRef<Path>) -> PathBuf {
    let picked = picked.as_ref();
    let generated = generated_folder_path(GeneratedFolderKind::Emulation, picked);
    if kind == TargetForPickKind::Generate || generated.as_os_str() == picked.as_os_str() {
        return generated;
    }
    // A drive's root is never the Emulation folder itself.
    let resolved = resolve(picked);
    if root_of(&resolved) == resolved {
        return generated;
    }
    if looks_like_emulation_folder(picked).await || !has_content(picked).await {
        return picked.to_path_buf();
    }
    generated
}
