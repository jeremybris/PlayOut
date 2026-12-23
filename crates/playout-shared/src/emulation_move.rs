// Moving the Emulation folder (Settings › Library › Emulation Folder): what main measured before the move, the move's
// progress, and its result. The move itself runs in main (src/main/emulation/emulation-move.ts).

use serde::{Deserialize, Serialize};

use crate::types::string_enum;

string_enum! {
    /// `EmulationMoveRequest.kind`.
    ///
    /// 'choose': the folder the user picked (it becomes the Emulation folder when it looks like one or is named
    /// Emulation, else an Emulation folder is made inside it); 'generate': an Emulation folder inside the picked
    /// folder; 'default': PlayOut's default, Documents\Emulation (`picked` is ignored).
    EmulationMoveRequestKind {
        Choose => "choose",
        Generate => "generate",
        Default => "default",
    }
}

/// Where the user wants the Emulation folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationMoveRequest {
    /// See [`EmulationMoveRequestKind`].
    pub kind: EmulationMoveRequestKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<String>,
}

/// What a move would do, shown on the confirmation sheet.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationMovePlan {
    /// The Emulation folder in use now.
    pub from: String,
    /// Where it would be from now on.
    pub to: String,
    /// Why the move cannot happen (translated), or null.
    // Always written (`null` when absent), as in TS: no skip_serializing_if.
    #[serde(default)]
    pub blocked: Option<String>,
    /// `to` is the folder in use already: nothing to do.
    pub same: bool,
    /// The folder in use exists and holds something: there is something to move.
    pub has_content: bool,
    /// Bytes and files to move (links are not followed and not counted).
    pub bytes: i64,
    pub files: i64,
    /// Both folders are on one drive: the move is a rename (instant).
    pub same_drive: bool,
    /// Free bytes on the new place's drive, null when unknown.
    #[serde(default)]
    pub free_bytes: Option<i64>,
    /// Bytes the move needs free on the new place's drive (0 for a rename).
    pub needed_bytes: i64,
    /// The new place exists and is not empty: the user picks merge or use it as it is.
    pub target_has_content: bool,
    /// The new place is already laid out like an Emulation folder (roms, bios, saves… or a synced folder's id).
    pub target_is_emulation: bool,
}

string_enum! {
    /// 'move': the new place is missing or empty; 'merge': move into a non-empty folder (a file there that is newer,
    /// or as new, is kept; an older one is replaced and kept aside as *.playout-old); 'switch': use the new place as
    /// it is, nothing moved.
    EmulationMoveMode {
        Move => "move",
        Merge => "merge",
        Switch => "switch",
    }
}

string_enum! {
    /// `EmulationMoveProgress.phase`.
    EmulationMoveProgressPhase {
        Measuring => "measuring",
        Moving => "moving",
        Copying => "copying",
        Verifying => "verifying",
        Switching => "switching",
        Cleaning => "cleaning",
        Done => "done",
    }
}

/// Shorter name of [`EmulationMoveProgressPhase`].
pub type EmulationMovePhase = EmulationMoveProgressPhase;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationMoveProgress {
    pub phase: EmulationMoveProgressPhase,
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub files_done: i64,
    pub files_total: i64,
    /// The file being copied (relative to the Emulation folder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationMoveResult {
    /// The Emulation folder in use now.
    pub dir: String,
    /// Files were moved (false: switched to the new place without moving, or nothing to move).
    pub moved: bool,
    /// Files that stayed in the old place (a newer copy was in the new place, or they could not be removed).
    pub left_in_old: i64,
    /// Older files of the new place replaced during a merge, kept beside them as *.playout-old.
    pub kept_older: i64,
}

/// The Emulation folder is inside PlayOut's install folder (an older setup): offered once to move it to Documents.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulationFolderOffer {
    pub current: String,
    pub suggested: String,
}
