// Upgrades (the game page's sparkles button, PC games only): five ways to improve an installed PC game, each built on
// an open-source project (docs/research/upgrades). Shared between the core (playout_core::upgrades) and the UI
// (the game page's UpgradeMenu).
// - DLL update: the game's DLSS / FSR / XeSS files replaced by the newest official ones (idea: DLSS Swapper; files
//   from NVIDIA, AMD and Intel's own GitHub releases only), originals kept to put back.
// - DLSS 5: NVIDIA's DLSS 5 Neural Rendering through the DLSS AiO Swapper app (downloaded, then opened).
// - Shaders: the game's shaders precompiled into the graphics driver's cache by SCSKiller's command line.
// - OptiScaler: installed into the game so AMD / Intel graphics can use its DLSS options (FSR / XeSS behind them).
// - Compression: the game folder compressed by Windows (compact.exe, as CompactGUI does), or uncompressed.

use std::collections::HashSet;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::i18n::Translate;
use crate::types::{js_num, string_enum};

string_enum! {
    /// The five upgrades.
    UpgradeId {
        Dlls => "dlls",
        Dlss5 => "dlss5",
        Shaders => "shaders",
        Optiscaler => "optiscaler",
        Compress => "compress",
    }
}

string_enum! {
    /// `GpuInfo.vendor`.
    GpuInfoVendor {
        Nvidia => "nvidia",
        Amd => "amd",
        Intel => "intel",
        Other => "other",
    }
}

/// The graphics card games run on (the dedicated one when there are several).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GpuInfo {
    pub vendor: GpuInfoVendor,
    /// As Windows names it ("NVIDIA GeForce RTX 4070").
    pub name: String,
    /// NVIDIA GeForce RTX series (20, 30, 40, 50), else null.
    pub rtx_series: Option<i64>,
    /// The vendor's driver version ("561.56" for NVIDIA), if known.
    pub driver: Option<String>,
}

string_enum! {
    /// A swappable upscaler / frame generation file, by the file name games ship it under.
    UpscalerDllKind {
        /// nvngx_dlss.dll
        Dlss => "dlss",
        /// nvngx_dlssg.dll (DLSS Frame Generation)
        Dlssg => "dlssg",
        /// nvngx_dlssd.dll (DLSS Ray Reconstruction)
        Dlssd => "dlssd",
        /// amd_fidelityfx_dx12.dll (FSR 3.1 loader)
        FsrDx12 => "fsr-dx12",
        /// amd_fidelityfx_vk.dll
        FsrVk => "fsr-vk",
        /// libxess.dll
        Xess => "xess",
        /// libxess_dx11.dll
        XessDx11 => "xess-dx11",
        /// libxess_fg.dll
        XessFg => "xess-fg",
        /// libxell.dll
        Xell => "xell",
    }
}

/// One upscaler file found in a game's folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FoundUpscalerDll {
    pub kind: UpscalerDllKind,
    /// Path inside the game's folder ("Engine\\Binaries\\ThirdParty\\nvngx_dlss.dll").
    pub rel_path: String,
    /// Its file version ("3.5.10.0"); null when unreadable.
    pub version: Option<String>,
    /// PlayOut replaced it and keeps the original to put back.
    pub swapped: bool,
}

/// One kind of upscaler file in a game, as the menu's DLL row sums it up (versions as the player knows them).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DllKindSummary {
    pub kind: UpscalerDllKind,
    /// The game's version ("3.5.10", FSR's own "3.1.1"); the oldest one when it has several files; null:
    /// unreadable.
    pub version: Option<String>,
    /// The newest official version ("310.9.16"); null when not known yet or unreachable.
    pub latest: Option<String>,
    /// A file of this kind can take the newest one.
    pub updatable: bool,
}

/// What can be done with a game's upscaler files.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DllUpgradeState {
    pub found: Vec<FoundUpscalerDll>,
    /// Per kind found (in the order found): the game's and the newest version, for the menu's hint.
    pub kinds: Vec<DllKindSummary>,
    /// The newest official version per kind found in the game (null: not known yet / unreachable).
    pub latest: IndexMap<UpscalerDllKind, Option<String>>,
    /// Some found file is older than the newest.
    pub updatable: bool,
    /// Some file was replaced by PlayOut (Restore puts the originals back).
    pub restorable: bool,
}

/// `OptiScalerState.installed`: installed by PlayOut: into which folder (inside the game), under which file name,
/// which version.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OptiScalerStateInstalled {
    pub rel_dir: String,
    pub as_name: String,
    pub version: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OptiScalerState {
    /// Installed by PlayOut: into which folder (inside the game), under which file name, which version.
    pub installed: Option<OptiScalerStateInstalled>,
    /// The newest OptiScaler release ("0.9.5"), null when not known yet.
    pub latest: Option<String>,
    /// The game ships DLSS, FSR or XeSS files OptiScaler can take over (it needs one of them).
    pub has_inputs: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ShaderState {
    /// Why precompiling is not offered (Intel graphics, the game cannot be upgraded), else null.
    pub unavailable: Option<String>,
    /// Why the last precompile could not be done (SCSKiller does not list the game yet, the graphics driver cannot
    /// do it, the game needs a recording), else null. Shown as a hint only: the row stays enabled, since a later
    /// SCSKiller scan or a driver update can change the answer.
    pub note: Option<String>,
    /// When PlayOut last precompiled this game's shaders (ISO date), if ever.
    pub compiled_at: Option<String>,
}

string_enum! {
    /// `CompressState.state`. 'none': not compressed; 'partial': some files are (a game update rewrote others);
    /// 'compressed'.
    CompressStateState {
        None => "none",
        Partial => "partial",
        Compressed => "compressed",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompressState {
    pub state: CompressStateState,
    /// Size of the game's files / what they take on disk now (bytes), when measured.
    pub size: Option<i64>,
    pub on_disk: Option<i64>,
    /// CompactGUI's community estimate of the saving for this Steam game (0..1 of the size), if it has one.
    #[serde(serialize_with = "js_num::serialize")]
    pub estimated_saving: Option<f64>,
    /// Why it cannot be compressed here (not NTFS, a protected folder), else null.
    pub unavailable: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Dlss5State {
    /// Why DLSS 5 is not offered (not an NVIDIA RTX card), else null.
    pub unavailable: Option<String>,
    /// The DLSS AiO Swapper app is downloaded (Open starts it at once).
    pub app_ready: bool,
}

/// The ban-risk signals of a game (shown before an upgrade is turned on).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeRisk {
    /// The game's multiplayer Steam tags among RISK_TAGS.
    pub tags: Vec<String>,
    /// Anti-cheat found in its folder ("Easy Anti-Cheat", "BattlEye", …).
    pub anti_cheat: Vec<String>,
}

/// Everything the Upgrade menu shows for one game.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeStatus {
    pub game_id: String,
    pub gpu: Option<GpuInfo>,
    pub risk: UpgradeRisk,
    /// Why upgrades cannot be used for this game at all (no install folder, the game is running), else null.
    pub blocked: Option<String>,
    pub dlls: DllUpgradeState,
    pub dlss5: Dlss5State,
    pub shaders: ShaderState,
    pub optiscaler: OptiScalerState,
    pub compress: CompressState,
    /// An upgrade is running for this game.
    pub busy: Option<UpgradeId>,
    /// The game's folder is still being read (a big game's first look): its DLSS / FSR / XeSS files and OptiScaler
    /// are not known yet, so those rows wait; the menu asks again shortly.
    pub scanning: bool,
}

string_enum! {
    CompressAlgorithm {
        Xpress4k => "xpress4k",
        Xpress8k => "xpress8k",
        Xpress16k => "xpress16k",
        Lzx => "lzx",
    }
}

/// What the menu asks the core to do.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind")]
pub enum UpgradeAction {
    #[serde(rename = "dlls-update")]
    DllsUpdate,
    #[serde(rename = "dlls-restore")]
    DllsRestore,
    #[serde(rename = "dlss5-open")]
    Dlss5Open,
    #[serde(rename = "shaders-compile")]
    ShadersCompile,
    #[serde(rename = "optiscaler-install")]
    OptiscalerInstall,
    #[serde(rename = "optiscaler-remove")]
    OptiscalerRemove,
    #[serde(rename = "compress")]
    Compress { algorithm: CompressAlgorithm },
    #[serde(rename = "uncompress")]
    Uncompress,
}

string_enum! {
    /// The discriminant of an UpgradeAction (`UpgradeAction['kind']`).
    UpgradeActionKind {
        DllsUpdate => "dlls-update",
        DllsRestore => "dlls-restore",
        Dlss5Open => "dlss5-open",
        ShadersCompile => "shaders-compile",
        OptiscalerInstall => "optiscaler-install",
        OptiscalerRemove => "optiscaler-remove",
        Compress => "compress",
        Uncompress => "uncompress",
    }
}

impl UpgradeAction {
    pub fn kind(&self) -> UpgradeActionKind {
        match self {
            UpgradeAction::DllsUpdate => UpgradeActionKind::DllsUpdate,
            UpgradeAction::DllsRestore => UpgradeActionKind::DllsRestore,
            UpgradeAction::Dlss5Open => UpgradeActionKind::Dlss5Open,
            UpgradeAction::ShadersCompile => UpgradeActionKind::ShadersCompile,
            UpgradeAction::OptiscalerInstall => UpgradeActionKind::OptiscalerInstall,
            UpgradeAction::OptiscalerRemove => UpgradeActionKind::OptiscalerRemove,
            UpgradeAction::Compress { .. } => UpgradeActionKind::Compress,
            UpgradeAction::Uncompress => UpgradeActionKind::Uncompress,
        }
    }
}

/// Actions that turn an upgrade on (the ban-risk warning comes first on a risky game); the rest undo one.
///
/// PORT-NOTE: a `ReadonlySet` in TS; a slice here (`ENABLING_ACTIONS.contains(&action.kind())`), as a set cannot be
/// a `const`.
pub const ENABLING_ACTIONS: &[UpgradeActionKind] = &[
    UpgradeActionKind::DllsUpdate,
    UpgradeActionKind::Dlss5Open,
    UpgradeActionKind::ShadersCompile,
    UpgradeActionKind::OptiscalerInstall,
    UpgradeActionKind::Compress,
];

string_enum! {
    /// `UpgradeProgress.state`.
    UpgradeProgressState {
        Running => "running",
        Done => "done",
        Failed => "failed",
    }
}

/// Progress of a running upgrade ('upgrades:progress').
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeProgress {
    pub game_id: String,
    pub upgrade: UpgradeId,
    pub state: UpgradeProgressState,
    /// 0..1 when known.
    #[serde(serialize_with = "js_num::serialize")]
    pub progress: Option<f64>,
    /// One line for the player ("Downloading DLSS 310.9.16…", "Compressed: 41.2 GB → 30.8 GB").
    pub message: String,
}

/// Steam tags of games whose anti-cheat may ban modified clients (the user's list): any of them on a game brings
/// the warning before an upgrade is turned on.
pub const RISK_TAGS: &[&str] = &[
    "Free to Play",
    "PvP",
    "eSports",
    "Competitive",
    "Team-Based",
    "Massively Multiplayer",
    "Online Co-Op",
    "Multiplayer",
];

/// The upgrade an action belongs to.
pub fn upgrade_of(action: &UpgradeAction) -> UpgradeId {
    match action {
        UpgradeAction::DllsUpdate | UpgradeAction::DllsRestore => UpgradeId::Dlls,
        UpgradeAction::Dlss5Open => UpgradeId::Dlss5,
        UpgradeAction::ShadersCompile => UpgradeId::Shaders,
        UpgradeAction::OptiscalerInstall | UpgradeAction::OptiscalerRemove => UpgradeId::Optiscaler,
        UpgradeAction::Compress { .. } | UpgradeAction::Uncompress => UpgradeId::Compress,
    }
}

/// JS `String.prototype.trim`: Rust's `trim` plus U+FEFF, which JavaScript counts as white space, and without
/// U+0085, which it does not.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}')
}

/// The risk-tag matches among a game's tags (case-insensitive, in RISK_TAGS order).
pub fn risk_tags_of<S: AsRef<str>>(tags: &[S]) -> Vec<String> {
    let have: HashSet<String> = tags
        .iter()
        .map(|t| js_trim(t.as_ref()).to_lowercase())
        .collect();
    RISK_TAGS
        .iter()
        .filter(|t| have.contains(&t.to_lowercase()))
        .map(|t| t.to_string())
        .collect()
}

/// Name of the folder beside PlayOut.exe holding the downloaded tools and files (kept by updates).
pub const UPGRADES_FOLDER: &str = "Upgrades";

/// Why Play, PeerParty or deleting a game is refused while an upgrade runs for it (it may be rewriting the game's
/// files). Both the core and the UI show it, so the caller passes its translator.
pub fn upgrade_running_message(t: &Translate) -> String {
    t("upgrades.running", None)
}

// PORT-NOTE: upgrades.ts has no test file; these check the tag matching and the wire shape of an action.
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn risk_tags_match_trimmed_and_case_insensitive_in_risk_tags_order() {
        assert_eq!(
            risk_tags_of(&["\u{FEFF} multiplayer ", "RPG", "pvp", "PvP"]),
            vec!["PvP".to_string(), "Multiplayer".to_string()]
        );
        // JavaScript's trim keeps U+0085.
        assert!(risk_tags_of(&["PvP\u{85}"]).is_empty());
    }

    #[test]
    fn an_action_keeps_the_typescript_shape() {
        let action = UpgradeAction::Compress {
            algorithm: CompressAlgorithm::Xpress8k,
        };
        let value = serde_json::to_value(action).unwrap();
        assert_eq!(
            value,
            json!({ "kind": "compress", "algorithm": "xpress8k" })
        );
        assert_eq!(
            serde_json::from_value::<UpgradeAction>(value).unwrap(),
            action
        );
        assert_eq!(upgrade_of(&action), UpgradeId::Compress);
        assert!(ENABLING_ACTIONS.contains(&action.kind()));
        assert!(!ENABLING_ACTIONS.contains(&UpgradeAction::Uncompress.kind()));
        assert_eq!(
            serde_json::to_value(UpgradeAction::DllsRestore).unwrap(),
            json!({ "kind": "dlls-restore" })
        );
    }
}
