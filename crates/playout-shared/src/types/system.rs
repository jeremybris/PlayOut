// System status / controls, the parked window's state, "Delete from this PC" and PS3 updates: those sections of
// src/shared/types.ts (part of `crate::types`, see types.rs).

use serde::{Deserialize, Serialize};

use super::{js_num, string_enum};

// ---------------------------------------------------------------------------
// System status / controls
// ---------------------------------------------------------------------------

string_enum! {
    PowerMode {
        Efficiency => "efficiency",
        Balanced => "balanced",
        Performance => "performance",
    }
}

string_enum! {
    PowerAction {
        Exit => "exit",
        Minimize => "minimize",
        Sleep => "sleep",
        Hibernate => "hibernate",
        Restart => "restart",
        Shutdown => "shutdown",
    }
}

string_enum! {
    WindowsSettingsPage {
        Bluetooth => "bluetooth",
        Wifi => "wifi",
        Sound => "sound",
        Display => "display",
        Power => "power",
        Gamepad => "gamepad",
    }
}

/// `SystemStatus.battery`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatusBattery {
    pub present: bool,
    #[serde(serialize_with = "js_num::serialize")]
    pub percent: f64,
    pub charging: bool,
}

string_enum! {
    /// `SystemStatus.network.kind`.
    SystemStatusNetworkKind {
        Wifi => "wifi",
        Ethernet => "ethernet",
        None => "none",
    }
}

/// `SystemStatus.network`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatusNetwork {
    pub connected: bool,
    pub kind: SystemStatusNetworkKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub signal: Option<f64>,
}

/// `SystemStatus.bluetooth`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatusBluetooth {
    pub available: bool,
    pub on: bool,
}

/// `SystemStatus.volume`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatusVolume {
    #[serde(serialize_with = "js_num::serialize")]
    pub level: f64,
    pub muted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatus {
    pub battery: Option<SystemStatusBattery>,
    pub network: SystemStatusNetwork,
    pub bluetooth: SystemStatusBluetooth,
    pub volume: Option<SystemStatusVolume>,
    #[serde(serialize_with = "js_num::serialize")]
    pub brightness: Option<f64>,
    pub power_mode: Option<PowerMode>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PerfSample {
    #[serde(serialize_with = "js_num::serialize")]
    pub cpu_percent: Option<f64>,
    #[serde(serialize_with = "js_num::serialize")]
    pub memory_used_mb: Option<f64>,
    #[serde(serialize_with = "js_num::serialize")]
    pub memory_total_mb: Option<f64>,
    #[serde(serialize_with = "js_num::serialize")]
    pub gpu_percent: Option<f64>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub user_data_path: String,
    /// The user's Documents folder (the default Emulation folder is Documents\Emulation).
    pub documents_path: String,
    pub is_packaged: bool,
    pub platform: String,
}

string_enum! {
    UpdateState {
        Idle => "idle",
        Checking => "checking",
        UpToDate => "up-to-date",
        Available => "available",
        Downloading => "downloading",
        Downloaded => "downloaded",
        Installing => "installing",
        Error => "error",
        /// A development run: there is no installed copy to replace.
        Unsupported => "unsupported",
    }
}

/// Where the update of PlayOut itself stands (ARCHITECTURE.md §4.9).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub state: UpdateState,
    pub current_version: String,
    /// The version found or being installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The portable build cannot replace itself: `releaseUrl` is its way to the new version.
    pub manual: bool,
    pub release_url: String,
    /// 0-100 while downloading.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_done: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_total: Option<i64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "js_num::serialize"
    )]
    pub bytes_per_second: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// ---------------------------------------------------------------------------
// The parked main window
// ---------------------------------------------------------------------------

/// Where the user was in the main window, kept in the core's memory (never on disk) while its page is unloaded to
/// save memory (the core's window park) and opened again when it loads back. The Library's tab, card and scroll are
/// in settings.ui already.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ParkResumeState {
    /// The open pages, bottom first (only those that can be opened again from their ids).
    pub modals: Vec<ParkResumeModal>,
    /// The Library's search text.
    pub search: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum ParkResumeModal {
    #[serde(rename = "detail")]
    Detail { game_id: String },
    #[serde(rename = "settings")]
    Settings {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<String>,
    },
    #[serde(rename = "recomp")]
    Recomp {
        game_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recomp_id: Option<String>,
    },
    #[serde(rename = "recomp-browser")]
    RecompBrowser,
    #[serde(rename = "vr-browser")]
    VrBrowser,
    #[serde(rename = "quickpanel")]
    Quickpanel,
}

// ---------------------------------------------------------------------------
// Delete from this PC
// ---------------------------------------------------------------------------

string_enum! {
    /// `LocalDeletePlan.kind`.
    LocalDeletePlanKind {
        Files => "files",
        Store => "store",
        Uninstaller => "uninstaller",
        RemoveOnly => "remove-only",
        Refused => "refused",
    }
}

string_enum! {
    /// `LocalDeletePlan.opens`: 'settings' when only Windows Settings › Apps opens (Xbox), where the user uninstalls
    /// the game.
    LocalDeletePlanOpens {
        Settings => "settings",
    }
}

/// `LocalDeletePlan.updatesDlc`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LocalDeletePlanUpdatesDlc {
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<i64>,
}

/// "Delete from this PC" (deleteGameLocally): what happens to an installed game of this PC. `files`: a ROM's file
/// set, or a manual game's folder, goes to the Recycle Bin and the record leaves the library; `store`: the store
/// client's own uninstall starts (it asks itself) and the record stays; `uninstaller`: the game's own Add/Remove
/// Programs uninstaller starts and the record leaves the library; `remove-only`: nothing can be deleted safely (the
/// reason says why), only Remove from library is offered; `refused`: not now (running, downloading, not
/// installed...), see `reason`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LocalDeletePlan {
    pub game_id: String,
    pub kind: LocalDeletePlanKind,
    /// Why the game cannot be deleted (refused / remove-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// files: what goes to the Recycle Bin; uninstaller: the program that runs.
    pub paths: Vec<String>,
    /// files: bytes of `paths`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<i64>,
    /// files: files of this ROM that another game of the library also uses; they are kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<Vec<String>>,
    /// store: the client's name ('Steam').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_name: Option<String>,
    /// files: a manual game's whole folder (everything inside it, saves included, goes to the Recycle Bin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<bool>,
    /// store: 'settings' when only Windows Settings › Apps opens (Xbox), where the user uninstalls the game.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opens: Option<LocalDeletePlanOpens>,
    /// files, PS3 / Switch / Xbox 360 games: the game's updates and DLC in EmulationUpdates and DLC (a PS3 game's
    /// folders in dev_hdd0game named after its serial; Switch / Xbox 360 files with its title id or a similar
    /// name). They go to the Recycle Bin too when the delete is run with `updatesDlc` (the prompt's checkbox, ticked
    /// by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates_dlc: Option<LocalDeletePlanUpdatesDlc>,
}

/// What "Delete from this PC" also deletes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LocalDeleteOptions {
    /// The game's updates and DLC (LocalDeletePlan.updatesDlc). Default false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates_dlc: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LocalDeleteResult {
    pub ok: bool,
    /// User-facing outcome or error.
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<LocalDeletePlanKind>,
    /// The record left the library (files; an uninstaller's game leaves later, once it is gone from the PC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<bool>,
}

// ---------------------------------------------------------------------------
// PS3 updates
// ---------------------------------------------------------------------------

string_enum! {
    /// `Ps3UpdateProgress.phase`.
    Ps3UpdateProgressPhase {
        Checking => "checking",
        Downloading => "downloading",
        Installing => "installing",
        Done => "done",
        UpToDate => "up-to-date",
        Failed => "failed",
        Waiting => "waiting",
    }
}

/// One PS3 game's update work, as the UI shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Ps3UpdateProgress {
    pub game_id: String,
    pub title: String,
    /// Started from the game menu (its result toasts there), not by the automatic pass.
    pub manual: bool,
    pub phase: Ps3UpdateProgressPhase,
    /// The version being installed, or the one the game is at ('done', 'up-to-date').
    pub version: Option<String>,
    /// downloading: bytes so far and the package's size.
    pub bytes: Option<i64>,
    pub total: Option<i64>,
    /// failed / waiting: why (RPCS3 is open, the server cannot be reached, ...).
    pub message: Option<String>,
}

string_enum! {
    /// `Ps3UpdateResult.outcome`.
    Ps3UpdateResultOutcome {
        Installed => "installed",
        UpToDate => "up-to-date",
        NoUpdates => "no-updates",
        Failed => "failed",
    }
}

/// The result of the game menu's "Update PS3 game".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Ps3UpdateResult {
    pub outcome: Ps3UpdateResultOutcome,
    /// The version the game is at now.
    pub version: Option<String>,
    pub message: String,
}
