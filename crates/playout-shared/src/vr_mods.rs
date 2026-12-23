// VR mods (Settings › VR): mods that play flat PC games in VR, listed by the Flat2VR release list (bundled as
// resources/vr/vr-mods.json, built by scripts/build-vr-mods.mjs). A mod published on GitHub can be downloaded into
// the "VR Mods" folder beside the Recompilations folder (one folder per mod); nothing downloaded is ever run. Shared
// between the core (playout_core::vr_mods) and the UI (Settings › VR and its browser).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::recomp::RecompRelease;
use crate::types::{js_num, string_enum};

string_enum! {
    /// What the list calls an entry: a new mod, an update or alpha build of one, a tool, or a game profile.
    VrModKind {
        Debut => "debut",
        Alpha => "alpha",
        Tool => "tool",
        Profile => "profile",
    }
}

/// A mod's GitHub repository, from its "Project / download" link.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VrModGithub {
    pub owner: String,
    pub repo: String,
    /// The release the link named (…/releases/tag/<tag>), else null.
    pub tag: Option<String>,
}

/// One entry of the VR mod list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VrModEntry {
    /// Stable id (from the title; "<slug>-<date>" for a later entry of the same name).
    pub id: String,
    pub title: String,
    pub author: String,
    /// When the list saw it released (YYYY-MM-DD), if known.
    pub date: Option<String>,
    /// The list's status line ("v0.9.0 beta", "First build").
    pub status: String,
    pub kind: VrModKind,
    /// "PCVR", "Quest standalone", "motion controls", "UEVR profile", …
    pub tags: Vec<String>,
    pub summary: String,
    pub highlights: Vec<String>,
    /// The "Project / download" link (GitHub, Nexus Mods, itch.io, Discord, …), if any.
    pub page: Option<String>,
    /// Set when `page` is a GitHub repository (PlayOut can read its releases and download them).
    pub github: Option<VrModGithub>,
    /// Where the list found it (a Discord or Reddit thread).
    pub thread: Option<String>,
    pub video: Option<String>,
    pub reddit: Option<String>,
    /// Released outside the Flat2VR server.
    pub outside: bool,
    /// The list's colour for it ("#baf56a"), if any.
    pub accent: Option<String>,
}

string_enum! {
    /// `VrModProgress.phase`: a recompilation's phases (RecompProgress.phase), or 'removing'.
    VrModProgressPhase {
        Queued => "queued",
        Checking => "checking",
        Downloading => "downloading",
        Verifying => "verifying",
        Extracting => "extracting",
        Installing => "installing",
        Done => "done",
        Failed => "failed",
        Removing => "removing",
    }
}

/// A download in progress (the same phases as a recompilation's), or a removal ('removing': the mod counts as busy,
/// so no download of it starts until its folder is gone).
///
/// PORT-NOTE: TS `Omit<RecompProgress, 'phase'> & { phase: RecompProgress['phase'] | 'removing' }`: RecompProgress's
/// other fields are repeated here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VrModProgress {
    pub id: String,
    pub phase: VrModProgressPhase,
    /// 0..1 while downloading.
    #[serde(serialize_with = "js_num::serialize")]
    pub progress: Option<f64>,
    pub bytes: Option<i64>,
    pub total: Option<i64>,
    pub message: Option<String>,
    /// A download that could not be verified installs with this warning.
    pub warning: Option<String>,
}

/// A release of a mod, with the file PlayOut would download (null = none it can keep).
pub type VrModRelease = RecompRelease;

string_enum! {
    /// `InstalledVrMod.verified`: GitHub published a checksum and the download matched it, or there was none.
    InstalledVrModVerified {
        Github => "github",
        Unverified => "unverified",
    }
}

/// A downloaded mod.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstalledVrMod {
    pub id: String,
    /// The mod's name and "owner/repo" when it was downloaded (kept should the list drop it).
    pub title: String,
    pub repo: String,
    /// Its folder in the VR Mods folder.
    pub dir: String,
    pub tag: String,
    pub published_at: Option<String>,
    /// The downloaded file's name.
    pub asset: String,
    pub download_bytes: i64,
    pub disk_bytes: Option<i64>,
    pub sha256: String,
    /// GitHub published a checksum and the download matched it, or there was none.
    pub verified: InstalledVrModVerified,
    /// Files the release put in the folder (lowercase '/' keys), to tell them from the user's on update.
    pub release_files: Vec<String>,
    pub installed_at: String,
    pub updated_at: String,
}

/// Settings › VR and its browser.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VrModsView {
    /// The VR Mods folder (beside the Recompilations folder).
    pub root: String,
    /// The page the list comes from.
    pub source: String,
    /// The newest release date on the list.
    pub updated: Option<String>,
    /// Newest first.
    pub mods: Vec<VrModEntry>,
    /// Downloaded mods, by id.
    pub installed: IndexMap<String, InstalledVrMod>,
    /// A newer release of a downloaded mod, by id (found by Check for updates).
    pub updates: IndexMap<String, String>,
}

/// The VR Mods folder's name (beside the Recompilations folder).
pub const VR_MODS_FOLDER: &str = "VR Mods";

/// The label of each VrModKind (TS `Record<VrModKind, string>`, in the object's order); `vr_mod_kind_label` looks
/// one up.
pub const VR_MOD_KIND_LABELS: &[(VrModKind, &str)] = &[
    (VrModKind::Debut, "New mod"),
    (VrModKind::Alpha, "Update"),
    (VrModKind::Tool, "Tool"),
    (VrModKind::Profile, "Profile"),
];

/// `VR_MOD_KIND_LABELS[kind]`.
pub fn vr_mod_kind_label(kind: VrModKind) -> &'static str {
    match kind {
        VrModKind::Debut => "New mod",
        VrModKind::Alpha => "Update",
        VrModKind::Tool => "Tool",
        VrModKind::Profile => "Profile",
    }
}

/// "owner/repo" of a GitHub mod.
pub fn vr_mod_repo(mod_: &VrModEntry) -> Option<String> {
    mod_.github
        .as_ref()
        .map(|github| format!("{}/{}", github.owner, github.repo))
}
