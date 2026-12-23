//! The program PeerParty starts for a game: PeerParty takes the game's exe on its command line (an Xbox app game: any
//! exe in its package folder; PeerParty finds the package from it).
//!
//! Port of `src/main/peerparty/exe.ts`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use playout_shared::launch_options::file_name;
use playout_shared::types::{Game, LaunchSpec, SourceId};
use regex::Regex;

use crate::providers::manual::{collect_executables, rank_candidates};
use crate::upgrades::optiscaler::{
    is_inside_dir, is_not_game_exe, pick_shipping_exe, OptiScalerDirEntry, OptiScalerIo,
};
use crate::util::paths::resolve;

/// One entry of a folder (`OptiScalerIo['readdir']`'s): links (symbolic links, junctions) are reported so they can be
/// skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExeDirEntry {
    pub name: String,
    pub is_directory: bool,
    pub is_link: bool,
}

/// The file operations resolve_peer_party_exe uses (tests pass a fake).
#[async_trait]
pub trait ExeIo: Send + Sync {
    /// Entries of a folder (`OptiScalerIo['readdir']`); an error when the folder cannot be read.
    async fn readdir(&self, dir: &str) -> std::io::Result<Vec<ExeDirEntry>>;
    /// Whether a path is a file.
    async fn is_file(&self, path: &str) -> bool;
    /// A small text file, or None when it cannot be read.
    async fn read_text(&self, path: &str) -> Option<String>;
    /// The ranked exes near the top of a folder (default: providers/manual's scan).
    async fn ranked_exes(&self, dir: &str) -> Vec<String> {
        default_ranked_exes(dir).await
    }
}

/// Node's `path.basename` of a folder: its last name, also when the path ends in a separator.
fn folder_name(dir: &str) -> String {
    Path::new(dir)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// providers/manual's scan: the exes of the folder's first three levels, the most likely game first.
async fn default_ranked_exes(dir: &str) -> Vec<String> {
    let candidates = collect_executables(dir, Some(3)).await;
    rank_candidates(&folder_name(dir), &candidates)
        .into_iter()
        .map(|c| c.path)
        .collect()
}

/// The real files (TS `nodeExeIo`).
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeExeIo;

/// The real files (TS `nodeExeIo`).
pub static NODE_EXE_IO: NodeExeIo = NodeExeIo;

/// The real files, as an `Arc` to keep (TS `nodeExeIo`).
pub fn node_exe_io() -> Arc<dyn ExeIo> {
    Arc::new(NodeExeIo)
}

#[async_trait]
impl ExeIo for NodeExeIo {
    // PORT-NOTE: the TS took `nodeOptiScalerIo.readdir` (`fs.readdir(dir, { withFileTypes: true })`); the same listing
    // is read here, so this module needs nothing but the walk itself from upgrades/optiscaler.
    async fn readdir(&self, dir: &str) -> std::io::Result<Vec<ExeDirEntry>> {
        let mut entries = tokio::fs::read_dir(dir).await?;
        let mut out = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            // The entry's own kind, as a Dirent's: a link is a link, never the folder it points to.
            let kind = entry.file_type().await.ok();
            out.push(ExeDirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_directory: kind.is_some_and(|k| k.is_dir()),
                is_link: kind.is_some_and(|k| k.is_symlink()),
            });
        }
        Ok(out)
    }

    async fn is_file(&self, path: &str) -> bool {
        tokio::fs::metadata(path)
            .await
            .map(|s| s.is_file())
            .unwrap_or(false)
    }

    async fn read_text(&self, path: &str) -> Option<String> {
        // `readFile(path, 'utf8')`: bytes that are not UTF-8 become U+FFFD, never an error.
        tokio::fs::read(path)
            .await
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn ranked_exes(&self, dir: &str) -> Vec<String> {
        default_ranked_exes(dir).await
    }
}

/// `{ readdir: io.readdir }`: an ExeIo's folder listing as the walk of upgrades/optiscaler reads it.
///
/// PORT-NOTE: `pickShippingExe` takes a `Pick<OptiScalerIo, 'readdir'>`; this is that pick. Only `readdir` is ever
/// called through it.
struct ReaddirOnly<'a>(&'a dyn ExeIo);

#[async_trait]
impl OptiScalerIo for ReaddirOnly<'_> {
    async fn readdir(&self, dir: &str) -> std::io::Result<Vec<OptiScalerDirEntry>> {
        Ok(self
            .0
            .readdir(dir)
            .await?
            .into_iter()
            .map(|e| OptiScalerDirEntry {
                name: e.name,
                is_directory: e.is_directory,
                is_link: e.is_link,
            })
            .collect())
    }
}

static GAME_CONFIG_EXECUTABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<Executable\b[^>]*\bName\s*=\s*"([^"]+)""#)
        .expect("valid MicrosoftGame.config pattern")
});

/// JS `String.prototype.trim`: Unicode white space, the line terminators and the byte order mark.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// The `Executable Name="…"` of a MicrosoftGame.config (the first one), as PeerParty's packaged.rs reads it.
pub fn game_config_executable(text: &str) -> Option<String> {
    GAME_CONFIG_EXECUTABLE
        .captures(text)
        .and_then(|m| m.get(1))
        .map(|m| js_trim(m.as_str()).to_string())
}

fn path_text(path: PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

/// `/\.exe$/i`.
fn is_exe(path: &str) -> bool {
    path.len() >= 4
        && path.is_char_boundary(path.len() - 4)
        && path[path.len() - 4..].eq_ignore_ascii_case(".exe")
}

/// `path` as an absolute path (against the game's folder when it is relative) when it is an exe file inside the
/// game's folder, else None.
async fn inside(dir: &str, path: Option<&str>, io: &dyn ExeIo) -> Option<String> {
    // An empty path counts as none (JS truthiness).
    let path = path.filter(|p| !p.is_empty())?;
    let full = path_text(if Path::new(path).is_absolute() {
        resolve(path)
    } else {
        resolve(Path::new(dir).join(path))
    });
    (is_exe(&full) && is_inside_dir(dir, &full) && io.is_file(&full).await).then_some(full)
}

/// The absolute path of the program PeerParty should start, always inside the game's folder, or None:
/// 1. an Xbox app game: MicrosoftGame.config's Executable, else its known exe;
/// 2. the game's known exe (Epic's LaunchExecutable, GOG, a manual game) when it is not a launcher;
/// 3. the file of an exec launch;
/// 4. Unreal's `*-Win64-Shipping.exe` under Binaries (not under Engine);
/// 5. the most likely exe near the top of the folder.
///
/// `io`: default the real files ([`NodeExeIo`]). Of `game`, its `source`, `install_dir`, `exe_path` and `launch` are
/// read.
pub async fn resolve_peer_party_exe(game: &Game, io: Option<&dyn ExeIo>) -> Option<String> {
    let io: &dyn ExeIo = io.unwrap_or(&NODE_EXE_IO);
    // An empty folder counts as none (JS truthiness).
    let dir = game.install_dir.as_deref().filter(|d| !d.is_empty())?;
    let exe_path = game.exe_path.as_deref().filter(|p| !p.is_empty());

    if game.source == SourceId::Xbox {
        let config = io
            .read_text(&path_text(Path::new(dir).join("MicrosoftGame.config")))
            .await
            .filter(|text| !text.is_empty());
        let named = config.as_deref().and_then(game_config_executable);
        if let Some(from_config) = inside(dir, named.as_deref(), io).await {
            return Some(from_config);
        }
        if let Some(known) = inside(dir, exe_path, io).await {
            return Some(known);
        }
    }
    if let Some(exe_path) = exe_path.filter(|p| !is_not_game_exe(&file_name(p))) {
        if let Some(known) = inside(dir, Some(exe_path), io).await {
            return Some(known);
        }
    }
    if let LaunchSpec::Exec { file, .. } = &game.launch {
        if let Some(file) = inside(dir, Some(file), io).await {
            if !is_not_game_exe(&file_name(&file)) {
                return Some(file);
            }
        }
    }
    let shipping = pick_shipping_exe(dir, Some(&ReaddirOnly(io))).await;
    if let Some(shipping) = shipping.filter(|s| !s.is_empty() && is_inside_dir(dir, s)) {
        return Some(shipping);
    }
    io.ranked_exes(dir)
        .await
        .into_iter()
        .find(|p| is_inside_dir(dir, p))
}
