//! Shared contract of the emulator setup (first-time download, unpack and set-up of the standalone emulators into the
//! "Emulators" folder next to PlayOut.exe). The design is in docs/emulator-setup.md.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use futures::future::BoxFuture;
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};

pub use crate::logger::Logger;

/// Where an emulator's Windows x64 build is found.
///
/// The variant is the original `kind` ([`SourceSpec::kind`] gives its text). Asset patterns are compiled `regex`
/// patterns (the catalog spells the JS `\d` and `\w` out as their ASCII sets).
#[derive(Debug, Clone)]
pub enum SourceSpec {
    /// A GitHub repo's /releases/latest (stable), the first asset whose name matches.
    Github { repo: String, asset: Regex },
    /// A Forgejo/Gitea API releases/latest URL (Ryujinx's git.ryujinx.app), the first asset whose name matches.
    Forgejo { api: String, asset: Regex },
    /// dolphin-emu.org's update JSON (the beta track is Dolphin's release track).
    Dolphin,
    /// The libretro buildbot's newest stable folder: RetroArch.7z plus RetroArch_cores.7z (version-matched cores).
    Retroarch,
    /// ScummVM's newest GitHub release tag, downloaded from downloads.scummvm.org (with its .sha256).
    Scummvm,
    /// A fixed URL with a pinned SHA-256 (Model 2: frozen at 1.1a since 2014, no versioned host).
    Fixed {
        url: String,
        version: String,
        sha256: String,
        file_name: String,
    },
    /// A public Google Drive folder holding the unpacked, ready-to-run emulator folder (RPCS3: the user's
    /// preconfigured copy), downloaded file by file (drive_folder.rs). `skip` names top-level entries left out
    /// (e.g. 'log'). An install from it keeps its own settings: PlayOut's presets are never applied to it, and no
    /// other build replaces it.
    DriveFolder {
        folder_id: String,
        skip: Option<Vec<String>>,
    },
    // The update channels of Update all emulators (update_sources.rs): the newest nightly / dev builds, from the
    // feed the emulator's own updater reads where it has one.
    /// A GitHub release under a fixed, moving tag (DuckStation's "preview"); the version is its date and digest.
    GithubTag {
        repo: String,
        tag: String,
        asset: Regex,
    },
    /// A GitHub repo's newest release, pre-releases included (PCSX2 nightlies, Azahar release candidates).
    GithubNewest { repo: String, asset: Vec<Regex> },
    /// RPCS3's update server (update.rpcs3.net, api v3): the newest master build.
    Rpcs3,
    /// dolphin-emu.org's update JSON on the dev track (development builds).
    DolphinDev,
    /// PPSSPP's buildbot (builds.ppsspp.org/meta/status.json): the newest dev build.
    PpssppDev,
    /// Flycast's CI bucket (flycast-builds S3 listing): the newest build of master.
    FlycastDev,
    /// melonDS's nightlies page (melonds.kuribo64.net/nightlies.php).
    MelondsNightly,
    /// mGBA's update manifest (mgba.io/latest.ini, [platform.win64] dev.*), the one its own updater reads.
    MgbaDev,
    /// Ryujinx's update server (update.ryujinx.app, rc=canary), the one its own updater reads.
    RyujinxCanary,
    /// ScummVM's daily builds (buildbot.scummvm.org/dailybuilds/master, the -latest zip).
    ScummvmDaily,
    /// The libretro buildbot's nightly: RetroArch_update.7z (frontend) plus RetroArch_cores.7z.
    RetroarchNightly,
}

impl SourceSpec {
    /// The original `kind` discriminant.
    pub fn kind(&self) -> &'static str {
        match self {
            SourceSpec::Github { .. } => "github",
            SourceSpec::Forgejo { .. } => "forgejo",
            SourceSpec::Dolphin => "dolphin",
            SourceSpec::Retroarch => "retroarch",
            SourceSpec::Scummvm => "scummvm",
            SourceSpec::Fixed { .. } => "fixed",
            SourceSpec::DriveFolder { .. } => "drive-folder",
            SourceSpec::GithubTag { .. } => "github-tag",
            SourceSpec::GithubNewest { .. } => "github-newest",
            SourceSpec::Rpcs3 => "rpcs3",
            SourceSpec::DolphinDev => "dolphin-dev",
            SourceSpec::PpssppDev => "ppsspp-dev",
            SourceSpec::FlycastDev => "flycast-dev",
            SourceSpec::MelondsNightly => "melonds-nightly",
            SourceSpec::MgbaDev => "mgba-dev",
            SourceSpec::RyujinxCanary => "ryujinx-canary",
            SourceSpec::ScummvmDaily => "scummvm-daily",
            SourceSpec::RetroarchNightly => "retroarch-nightly",
        }
    }
}

/// One file to download for an emulator (RetroArch has two: the frontend and its cores).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedDownload {
    /// The version installed (a tag, build number or date), recorded in the manifest.
    pub version: String,
    pub url: String,
    /// The file name to save it as (its extension is informational: archives are recognised by content).
    pub file_name: String,
    /// Lower-case hex SHA-256 when the source publishes one (GitHub digest, .sha256 file, pin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Size in bytes when known (progress before the response's content-length arrives).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Visual C++ 2015-2022 x64 runtime, or the DirectX 9 June 2010 runtime (d3dx9_42 / xinput1_3).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuntimeId {
    #[serde(rename = "vcredist")]
    Vcredist,
    #[serde(rename = "directx9")]
    Directx9,
}

impl RuntimeId {
    pub fn as_str(&self) -> &'static str {
        match self {
            RuntimeId::Vcredist => "vcredist",
            RuntimeId::Directx9 => "directx9",
        }
    }
}

impl fmt::Display for RuntimeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RuntimeId {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "vcredist" => Ok(RuntimeId::Vcredist),
            "directx9" => Ok(RuntimeId::Directx9),
            other => Err(anyhow::anyhow!("unknown runtime id: {other}")),
        }
    }
}

/// `EmulatorSpec.update`: where the newest build comes from and what that channel is called.
#[derive(Debug, Clone)]
pub struct EmulatorSpecUpdate {
    pub source: SourceSpec,
    pub channel: String,
    /// Runtimes the update channel's build needs beyond `runtimes` (Azahar's MSVC build: Visual C++).
    pub runtimes: Option<Vec<RuntimeId>>,
}

#[derive(Debug, Clone)]
pub struct EmulatorSpec {
    /// The find-rules id (%EMULATOR_X%), e.g. 'RPCS3', 'DOLPHIN'.
    pub id: String,
    /// Display name.
    pub name: String,
    /// The folder under the emulators root: <root>\<folder>.
    pub folder: String,
    /// The main executable, relative to <root>\<folder>.
    pub exe: String,
    pub source: SourceSpec,
    /// Runtimes the emulator needs that a clean Windows lacks.
    pub runtimes: Option<Vec<RuntimeId>>,
    /// Update all emulators: where the newest build comes from (the feed the emulator's own updater reads, on its
    /// nightly / dev channel) and what that channel is called. Absent: the emulator publishes no newer builds
    /// (Model 2).
    pub update: Option<EmulatorSpecUpdate>,
    /// Files (or folders, ending in '/') of a new build that are user settings: not replaced when already installed
    /// (overlay.rs keep_rule). Folders under a junction are never written anyway.
    pub keep: Option<Vec<String>>,
}

/// The options of a [`Runner`] call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunnerOptions {
    pub cwd: Option<PathBuf>,
    pub timeout_ms: Option<u64>,
}

/// What a [`Runner`] call gives: the exit code (None when the program gave none) and what it wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunnerResult {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs a program and waits (injectable for tests). Never uses a shell.
pub type Runner = Arc<
    dyn Fn(
            &str,
            &[String],
            Option<RunnerOptions>,
        ) -> BoxFuture<'static, anyhow::Result<RunnerResult>>
        + Send
        + Sync,
>;

/// What every configurator gets.
#[derive(Clone)]
pub struct ConfigureContext {
    /// The emulator's folder: <root>\<folder>.
    pub emu_dir: PathBuf,
    /// The data Emulation folder in use (Settings › Library › Emulation Folder; default <userData>\Emulation).
    pub data_dir: PathBuf,
    pub run: Runner,
    pub log: Logger,
}

/// The manifest at <root>\.playout\emulators.json.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetupManifest {
    /// Always 1.
    pub version: u32,
    /// id -> what is installed.
    pub installed: IndexMap<String, InstalledEmulator>,
    /// The data Emulation folder the emulators were last pointed at (reconfigure when it changes).
    pub configured_for: Option<String>,
    /// id -> the configure version (configure.rs CONFIGURE_VERSIONS) the emulator was last configured with. Below
    /// the current one, startup configures that emulator again (e.g. RPCS3's dev_hdd0 moving to roms\PS3 HDD in
    /// 0.1.109). Missing: 1 (older manifests read as {}).
    pub configured: IndexMap<String, i64>,
    /// Every catalog emulator was installed here once: automatic setup at launch stops (Settings > Emulators can
    /// still install). Kept per root, so a dev run into another folder does not mark the packaged app's root done.
    pub completed: bool,
    /// id -> the PRESETS_VERSION (presets/mod.rs) of the fullscreen and controller presets applied to that
    /// emulator. Missing: never applied (the next startup applies them with first_time true). Older manifests read
    /// as {}.
    pub presets: IndexMap<String, i64>,
}

/// `InstalledEmulator.source`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InstalledEmulatorSource {
    #[serde(rename = "drive-folder")]
    DriveFolder,
}

impl InstalledEmulatorSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            InstalledEmulatorSource::DriveFolder => "drive-folder",
        }
    }
}

impl fmt::Display for InstalledEmulatorSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for InstalledEmulatorSource {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "drive-folder" => Ok(InstalledEmulatorSource::DriveFolder),
            other => Err(anyhow::anyhow!("unknown install source: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstalledEmulator {
    pub version: String,
    /// Absolute path of the main executable.
    pub exe: String,
    pub installed_at: String,
    /// 'drive-folder': installed from a preconfigured Drive folder, whose settings win (PlayOut's presets are never
    /// applied to it). Missing for every other source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<InstalledEmulatorSource>,
    /// The channel of `version` when Update all emulators put it in (nightly, dev, ...); absent for the setup's
    /// build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// When Update all emulators last put a build in (ISO).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}
