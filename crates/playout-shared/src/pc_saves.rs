//! PC Saves: the saves of PC games the user added (Add game), copied to <Emulation folder>/PC Saves so they follow the
//! user to the other PCs PlayOut's Emulation folder sync (or a cloud app) shares that folder with. The user picks each
//! game's save folder; the copying is the recompilations' (src/main/recomp/cloud.ts). Main: src/main/pc-saves/.

use serde::{Deserialize, Serialize};

/// PlayOut's folder for these copies in the Emulation folder.
pub const PC_SAVES_FOLDER: &str = "PC Saves";

/// Above this the folder picked asks to be confirmed (bytes).
pub const PC_SAVES_CONFIRM_BYTES: i64 = 100 * 1024 * 1024;

/// Both sides changed since the last copy (`PcSaveView.conflict`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PcSaveViewConflict {
    pub local_at: String,
    pub cloud_at: String,
    pub cloud_device: String,
    /// The saves are gone from this PC, which copied them before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gone: Option<bool>,
}

/// A copy made by another PC under another name, to be confirmed before it is used (`PcSaveView.confirm`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PcSaveViewConfirm {
    pub machine: String,
    pub title: String,
}

/// Where one game's save copy stands, for its Edit sheet and the launch prompt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PcSaveView {
    pub game_id: String,
    /// Settings › Library › "Copy saves of games you added".
    pub feature_on: bool,
    /// The game's save folder on this PC; null = not set (nothing is copied).
    #[serde(default)]
    pub folder: Option<String>,
    /// The game's copy in the Emulation folder, once known.
    #[serde(default)]
    pub copy_dir: Option<String>,
    /// When the two sides were last made the same (ISO).
    #[serde(default)]
    pub synced_at: Option<String>,
    /// The PC whose saves the copy in the Emulation folder holds.
    #[serde(default)]
    pub copy_machine: Option<String>,
    /// A copy waiting to be tried again (the Emulation folder could not be reached, a file was locked, too large).
    pub pending: bool,
    #[serde(default)]
    pub error: Option<String>,
    /// Both sides changed since the last copy: the user keeps one (the other is backed up first). `gone`: the saves
    /// are gone from this PC, which copied them before: Restore from the Emulation folder ('cloud') or Start fresh
    /// ('local').
    #[serde(default)]
    pub conflict: Option<PcSaveViewConflict>,
    /// A copy of what looks like this game, made by another PC under another name ("Use the copy from <PC>?"): asked
    /// once, before it is used.
    #[serde(default)]
    pub confirm: Option<PcSaveViewConfirm>,
    /// The game runs now: copies wait until it closes.
    pub running: bool,
}

/// A folder checked before it is chosen: its size, shown to the user.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PcSaveFolderCheck {
    pub path: String,
    pub bytes: i64,
    pub files: i64,
    /// Over PC_SAVES_CONFIRM_BYTES: the user confirms first.
    pub large: bool,
}
