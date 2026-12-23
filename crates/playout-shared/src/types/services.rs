// Scanning, store accounts and installs, emulation, metadata / scrapers: those sections of src/shared/types.ts
// (part of `crate::types`, see types.rs).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    js_num, string_enum, GameMetadata, LaunchOption, LaunchSpec, MediaKind, SourceId,
    StoreSourceId, TrackingSpec,
};

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

/// What a provider returns for one installed game; the library service merges it into a Game.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScannedGame {
    pub source: SourceId,
    pub external_id: String,
    pub platform_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rom_path: Option<String>,
    pub launch: LaunchSpec,
    pub tracking: TrackingSpec,
    /// More launch entries (see Game.launchOptions). None = keep what the library has; [] = none any more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_options: Option<Vec<LaunchOption>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_playtime_minutes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played: Option<String>,
    /// Local art already on disk (absolute paths); the media cache copies them. Never keyed 'screenshot'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_media: Option<IndexMap<MediaKind, String>>,
    /// Seed metadata known from the source (e.g. an ES-DE gamelist entry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<GameMetadata>,
    /// Strings, numbers and booleans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<IndexMap<String, Value>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    pub installed: bool,
    /// Path of the client executable or install directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SourceStatus {
    pub id: SourceId,
    pub name: String,
    pub enabled: bool,
    pub client: ClientInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scan_at: Option<String>,
    pub game_count: i64,
    /// Last scan error, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

string_enum! {
    /// `ScanProgress.phase`.
    ScanProgressPhase {
        Detecting => "detecting",
        Scanning => "scanning",
        Done => "done",
        Error => "error",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScanProgress {
    pub source_id: SourceId,
    pub phase: ScanProgressPhase,
    pub found: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScanResult {
    pub sources: Vec<SourceStatus>,
    pub added: i64,
    pub updated: i64,
    pub removed: i64,
    /// ROM subfolders that matched no known system.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_folders: Option<Vec<String>>,
}

// ---------------------------------------------------------------------------
// Store accounts and installs (docs/ARCHITECTURE.md §4.8, docs/research/store-accounts.md)
// ---------------------------------------------------------------------------

string_enum! {
    /// `AccountStatus.errorKind`. 'store': `error` is a problem on the store's side (its servers answered 5xx / 429,
    /// or could not be reached); the library is unchanged and PlayOut retries by itself, so the UI shows it as a
    /// notice rather than a failure.
    AccountStatusErrorKind {
        Store => "store",
    }
}

/// One row of the Library "Settings" tab: what PlayOut knows about a store account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatus {
    pub source: StoreSourceId,
    /// False when this release cannot import the store's owned library (then `reason` says why, user-facing).
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub signed_in: bool,
    /// Account / persona name shown as "Signed in as …".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// ISO timestamp and count of the last successful owned-library import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_import_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_import_count: Option<i64>,
    /// True while an import for this source is running.
    pub importing: bool,
    /// The credential comes from Settings > Metadata (Steam's Web API key + SteamID64), not from a sign-in: the row
    /// shows where to remove it instead of a Sign out button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_settings: Option<bool>,
    /// Last sign-in or import error, user-presentable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<AccountStatusErrorKind>,
}

/// One game a store account owns, as the account importer reports it. `externalId` must be the same id the store's
/// provider uses for the installed game (Steam appid, Epic AppName, GOG product id, Xbox package family name,
/// Battle.net product code, EA content id) so `mergeOwned` and `mergeScan` land on the same Game record.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OwnedGame {
    pub external_id: String,
    pub title: String,
    /// Art URLs the store API returned (https); imported before any scraper runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hero_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_playtime_minutes: Option<i64>,
    /// ISO timestamp of the store's last-played time, when the store reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_at: Option<String>,
    /// ISO timestamp of when the account got the game, when the store reports one (Steam's "Date Added to
    /// Library"). It becomes the record's `addedAt`, so Sort > Recently added follows the store's own order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_at: Option<String>,
    /// 'YYYY-MM-DD', 'YYYY-MM' or 'YYYY'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    /// Provider-specific ids, same keys as the provider writes (steamAppId, epicNamespace, gogProductId,
    /// storeId...): strings, numbers and booleans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<IndexMap<String, Value>>,
}

/// One entry of `ImportOwnedResult.sources`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImportOwnedResultSource {
    pub id: StoreSourceId,
    /// Owned games the store listed.
    pub imported: i64,
    /// New library records created (owned, not installed).
    pub added: i64,
    /// Records the account no longer lists (owned cleared; removed when never installed and never played).
    pub removed: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImportOwnedResult {
    pub sources: Vec<ImportOwnedResultSource>,
}

/// One DLC of a Steam game, for the install-time picker and Manage DLC (the core's steam_dlc). Steam keeps the
/// choice in the game's `appmanifest_<appid>.acf`: `UserConfig.DisabledDLC` lists the DLC turned off (what Steam
/// should do), `MountedConfig.DisabledDLC` what it has done, and an `InstalledDepots` entry with this `dlcappid` is
/// content on disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamDlcItem {
    pub app_id: i64,
    pub name: String,
    /// Download size in bytes of the DLC's content (its Windows depots); null when it has none (it only unlocks).
    pub size_bytes: Option<i64>,
    /// The signed-in Steam account owns it; null when that is unknown (not signed in to Steam in PlayOut).
    pub owned: Option<bool>,
    /// On in Steam: not in `UserConfig.DisabledDLC` (true for a game not installed, Steam's default).
    pub enabled: bool,
    /// Its content is on this PC (a depot of it in `InstalledDepots`).
    pub installed: bool,
    /// Steam has not applied the latest choice for it yet (UserConfig differs from MountedConfig).
    pub pending: bool,
    /// Opt-in content (Workshop tools and the like) or DLC the game manages itself: only Steam's own page changes
    /// it.
    pub steam_only: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamDlcInfo {
    pub game_id: String,
    pub app_id: i64,
    /// The game is installed on this PC (its appmanifest exists).
    pub installed: bool,
    /// Owned (or ownership unknown) DLC, by name.
    pub dlc: Vec<SteamDlcItem>,
    /// DLC the account does not own, left out of `dlc` (0 when ownership is unknown).
    pub not_owned_count: i64,
    /// Steam is running: applying a change closes it and opens it again.
    pub steam_running: bool,
    /// Why a change cannot be applied now (a game running, Steam downloading), user-presentable; null when it can.
    pub blocked: Option<String>,
    /// DLC turned off at install time, applied once the install finishes; null when nothing waits.
    pub planned_disabled: Option<Vec<i64>>,
    /// Set when the DLC list could not be read (offline, Steam's info service down); user-presentable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamDlcResult {
    pub ok: bool,
    /// Set when ok is false; user-presentable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The game is not installed yet: the choice is saved and applied when its install finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned: Option<bool>,
    /// Steam was closed and opened again to apply the choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarted_steam: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstallResult {
    pub ok: bool,
    /// Set when ok is false; user-presentable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Set when another game is downloading: the game waits in PlayOut's install queue, at this place (1 = next).
    /// Its store or host is only asked once every game before it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<i64>,
}

string_enum! {
    /// `InstallQueueEntry.kind`: a store install (handed to the store client and tracked), or a ROM download from
    /// another PC.
    InstallQueueEntryKind {
        Store => "store",
        HostRom => "host-rom",
    }
}

string_enum! {
    /// `InstallQueueEntry.source`: the store, or 'host' for a ROM from another PC.
    InstallQueueEntrySource {
        Steam => "steam",
        Epic => "epic",
        Gog => "gog",
        Ea => "ea",
        Battlenet => "battlenet",
        Ubisoft => "ubisoft",
        Xbox => "xbox",
        Host => "host",
    }
}

impl From<StoreSourceId> for InstallQueueEntrySource {
    fn from(source: StoreSourceId) -> Self {
        match source {
            StoreSourceId::Steam => InstallQueueEntrySource::Steam,
            StoreSourceId::Epic => InstallQueueEntrySource::Epic,
            StoreSourceId::Gog => InstallQueueEntrySource::Gog,
            StoreSourceId::Ea => InstallQueueEntrySource::Ea,
            StoreSourceId::Battlenet => InstallQueueEntrySource::Battlenet,
            StoreSourceId::Ubisoft => InstallQueueEntrySource::Ubisoft,
            StoreSourceId::Xbox => InstallQueueEntrySource::Xbox,
        }
    }
}

impl InstallQueueEntrySource {
    /// The store, `None` for 'host'.
    pub fn as_store(&self) -> Option<StoreSourceId> {
        match self {
            InstallQueueEntrySource::Steam => Some(StoreSourceId::Steam),
            InstallQueueEntrySource::Epic => Some(StoreSourceId::Epic),
            InstallQueueEntrySource::Gog => Some(StoreSourceId::Gog),
            InstallQueueEntrySource::Ea => Some(StoreSourceId::Ea),
            InstallQueueEntrySource::Battlenet => Some(StoreSourceId::Battlenet),
            InstallQueueEntrySource::Ubisoft => Some(StoreSourceId::Ubisoft),
            InstallQueueEntrySource::Xbox => Some(StoreSourceId::Xbox),
            InstallQueueEntrySource::Host => None,
        }
    }
}

string_enum! {
    /// `InstallQueueEntry.state`. 'active': downloading now (progress in 'install:progress' or
    /// 'streaming:download'); 'waiting': waits its turn. At most one entry is active.
    InstallQueueEntryState {
        Active => "active",
        Waiting => "waiting",
    }
}

/// One game in PlayOut's install queue (docs/ARCHITECTURE.md §4.8 "Install queue"): one game downloads at a time,
/// whatever the store, and ROM downloads from another PC wait their turn too. Emitted as the whole list
/// ('installs:queue'), the active entry first.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstallQueueEntry {
    pub game_id: String,
    pub title: String,
    pub kind: InstallQueueEntryKind,
    pub source: InstallQueueEntrySource,
    /// Where it comes from, for display: the store's name ('Steam') or the host's name.
    pub from: String,
    pub state: InstallQueueEntryState,
    /// ISO time it was added.
    pub added_at: String,
    /// Why a waiting entry is held back rather than next in line, for display ("Waiting for <host> to come back
    /// online": a ROM whose host cannot be reached). Unset for an entry that simply waits its turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    /// Paused by the user (pauseInstall): a waiting game keeps its place but is skipped until resumed. A ROM
    /// download from another PC stops (what it has is kept, resumeInstall continues it) and waits paused. A store
    /// install PlayOut cannot pause: it stays the active download, marked paused, while the user pauses it in the
    /// store (its downloads page is opened). Kept across a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
}

string_enum! {
    InstallState {
        /// The install URI was sent; waiting for the store client to show its dialog / create its manifest.
        Starting => "starting",
        Queued => "queued",
        Downloading => "downloading",
        /// Verifying, committing, finalizing: the download is complete but the game is not yet installed.
        Installing => "installing",
        /// The installed scan reported the game installed; the tracker is finished.
        Done => "done",
        /// Cancelled in the client, or no change for 30 minutes.
        Failed => "failed",
        /// The client exposes no state for this install (indeterminate bar).
        Unknown => "unknown",
    }
}

/// A fixed local drive and its space (Settings › Storage; the core's system drives).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StorageDrive {
    /// The drive's root, like C:\
    pub root: String,
    /// Its volume name ("Games"), if it has one.
    pub label: Option<String>,
    pub total_bytes: i64,
    pub free_bytes: i64,
}

/// Progress of one background install PlayOut tracks (one per game); emitted as 'install:progress'.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstallProgress {
    pub game_id: String,
    pub source: StoreSourceId,
    pub state: InstallState,
    /// 0-100 when measurable; absent = indeterminate bar.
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
    /// User-facing line, e.g. 'Installing through Steam…' or 'Confirm the install in Steam'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The store showed the install but nothing moved for a while (the core's stalledMessage, 'it may be paused
    /// there'): not failed, keeps its turn. The UI goes by this flag, never by the words of `message`, which are
    /// translated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalled: Option<bool>,
    pub started_at: String,
    pub updated_at: String,
}

// ---------------------------------------------------------------------------
// Emulation
// ---------------------------------------------------------------------------

/// One ES-DE style system definition (resources/systems/systems.json).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SystemDefinition {
    /// ROM subfolder name and platform id, e.g. 'snes'.
    pub id: String,
    pub name: String,
    /// Extra folder names that also map to this system.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<String>>,
    pub extensions: Vec<String>,
    /// Key into platform-ids.json for scrapers.
    pub platform_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_year: Option<i64>,
    pub emulators: Vec<EmulatorCommand>,
    /// Directories with these extensions are games (e.g. '.ps3', '.wiiu').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir_extensions: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulatorCommand {
    /// Stable id such as 'retroarch-snes9x' or 'dolphin'.
    pub id: String,
    /// The name PlayOut shows: a RetroArch core's ends in "(RetroArch)" ("PCSX2 (RetroArch)"), a standalone
    /// emulator's is its own name ("PCSX2", ES-DE's "PCSX2 (Standalone)"); see shared emulators'
    /// display_emulator_label.
    pub label: String,
    /// ES-DE's own label of the command (gamelists name commands by it), when it differs from `label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub esde_label: Option<String>,
    /// ES-DE command template using %EMULATOR_X%, %CORE_X%, %ROM%, %BASENAME%, %GAMEDIR% ...
    pub command: String,
    /// Ids and labels of the ES-DE commands this one replaced (scripts/build-systems.mjs COMMAND_MERGES): a game,
    /// preference or ES-DE import that names one of them runs this command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<String>>,
    /// The emulator cannot open .zip / .7z ROMs (scripts/build-systems.mjs COMMAND_DEFAULTS): when it is the
    /// system's default and nothing else was chosen, an archived ROM runs the system's first RetroArch command,
    /// which unpacks it. Only ever `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_archives: Option<bool>,
}

string_enum! {
    /// `EmulatorStatus.foundBy`: 'override' when set by the user in settings; 'playout' when PlayOut downloaded and
    /// set it up.
    EmulatorStatusFoundBy {
        Override => "override",
        Playout => "playout",
        Rule => "rule",
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulatorStatus {
    /// Emulator name as used in %EMULATOR_X% placeholders, e.g. 'RETROARCH', 'DOLPHIN'.
    pub id: String,
    pub name: String,
    /// Resolved executable path, if found or overridden.
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found_by: Option<EmulatorStatusFoundBy>,
    /// Where the find rules looked.
    pub searched_paths: Vec<String>,
    /// For RetroArch: detected cores directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cores_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    /// PlayOut can download and set this emulator up itself (Settings › Emulators › Install).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installable: Option<bool>,
}

string_enum! {
    /// `EmulatorSetupProgress.stage`: Visual C++ / DirectX runtimes, downloads and unpacking, linking BIOS files, or
    /// Update all emulators (checking for and putting in the newest builds).
    EmulatorSetupProgressStage {
        Runtimes => "runtimes",
        Emulators => "emulators",
        Bios => "bios",
        Updates => "updates",
    }
}

/// The emulator setup's progress (first-time setup, Set up emulators, Install). total 0 = idle.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulatorSetupProgress {
    /// Emulators finished (installed or failed) in this run.
    pub done: i64,
    /// Emulators in this run; 0 when idle.
    pub total: i64,
    /// The step under way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<EmulatorSetupProgressStage>,
    /// Names of the emulators being downloaded or set up right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<Vec<String>>,
    /// Bytes downloaded so far in this run, and the total known so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_done: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_total: Option<i64>,
    /// Files of an emulator downloaded as a folder (RPCS3 from Google Drive): present so far, and in all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_done: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_total: Option<i64>,
}

string_enum! {
    /// `EmulatorSetupItem.state`.
    EmulatorSetupItemState {
        Installed => "installed",
        Missing => "missing",
        Installing => "installing",
        Failed => "failed",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulatorSetupItem {
    /// Find-rules id, e.g. 'RPCS3'.
    pub id: String,
    pub name: String,
    pub state: EmulatorSetupItemState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The build channel of the installed version when Update all emulators put it in (nightly, dev, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// The executable PlayOut installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
    /// Why the last attempt failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulatorSetupStatus {
    /// Where the emulators are installed: the Emulation folder next to PlayOut.exe.
    pub root: String,
    /// The data Emulation folder (BIOS, saves, states, texture packs).
    pub emulation_dir: String,
    pub bios_dir: String,
    pub items: Vec<EmulatorSetupItem>,
    pub progress: EmulatorSetupProgress,
    /// Problems that need the user (a declined runtime install, BIOS files not found, ...).
    pub notices: Vec<String>,
    /// What the last Update all emulators did (since PlayOut started); absent before the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update: Option<EmulatorUpdateReport>,
}

string_enum! {
    /// `EmulatorUpdateItem.result`. updated: the newest build is in; current: it already was; running: left alone
    /// because the emulator is open; failed: the check or the update failed (the installed build is kept);
    /// unavailable: it publishes no newer builds.
    EmulatorUpdateItemResult {
        Updated => "updated",
        Current => "current",
        Running => "running",
        Failed => "failed",
        Unavailable => "unavailable",
    }
}

/// One emulator's outcome in Update all emulators.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulatorUpdateItem {
    pub id: String,
    pub name: String,
    pub result: EmulatorUpdateItemResult,
    /// The version installed before, and the newest one found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The build channel used: nightly, dev, canary, ... (or 'stable' when there is no nightly).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulatorUpdateReport {
    /// When the run ended (ISO).
    pub at: String,
    pub items: Vec<EmulatorUpdateItem>,
}

/// A SystemDefinition with what this PC has for it.
///
/// PORT-NOTE: TS `interface SystemInfo extends SystemDefinition`; the inherited fields are repeated here so the JSON
/// and the field access (`info.id`) stay the same. `definition()` gives the SystemDefinition part.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    /// ROM subfolder name and platform id, e.g. 'snes'.
    pub id: String,
    pub name: String,
    /// Extra folder names that also map to this system.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<String>>,
    pub extensions: Vec<String>,
    /// Key into platform-ids.json for scrapers.
    pub platform_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_year: Option<i64>,
    pub emulators: Vec<EmulatorCommand>,
    /// Directories with these extensions are games (e.g. '.ps3', '.wiiu').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir_extensions: Option<Vec<String>>,
    pub game_count: i64,
    /// Ids of this system's EmulatorCommands whose %EMULATOR_X% references all resolved to a file.
    pub available_emulators: Vec<String>,
}

impl SystemInfo {
    /// `{ ...definition, gameCount, availableEmulators }`.
    pub fn from_definition(
        definition: SystemDefinition,
        game_count: i64,
        available_emulators: Vec<String>,
    ) -> Self {
        SystemInfo {
            id: definition.id,
            name: definition.name,
            aliases: definition.aliases,
            extensions: definition.extensions,
            platform_key: definition.platform_key,
            manufacturer: definition.manufacturer,
            release_year: definition.release_year,
            emulators: definition.emulators,
            dir_extensions: definition.dir_extensions,
            game_count,
            available_emulators,
        }
    }

    /// The SystemDefinition this extends.
    pub fn definition(&self) -> SystemDefinition {
        SystemDefinition {
            id: self.id.clone(),
            name: self.name.clone(),
            aliases: self.aliases.clone(),
            extensions: self.extensions.clone(),
            platform_key: self.platform_key.clone(),
            manufacturer: self.manufacturer.clone(),
            release_year: self.release_year,
            emulators: self.emulators.clone(),
            dir_extensions: self.dir_extensions.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub games_updated: i64,
    pub media_copied: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// ---------------------------------------------------------------------------
// Metadata / scrapers
// ---------------------------------------------------------------------------

string_enum! {
    ScraperId {
        Steamgriddb => "steamgriddb",
        Igdb => "igdb",
        Screenscraper => "screenscraper",
        Thegamesdb => "thegamesdb",
        Steam => "steam",
        Hltb => "hltb",
        Gog => "gog",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataCandidate {
    pub scraper: ScraperId,
    pub external_id: String,
    pub title: String,
    /// Found by the game's own id (a Steam app id, a GOG product id, a ROM's hash), not by its name: the right game
    /// whatever its title says, so it is used without comparing titles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_id: Option<bool>,
    /// Other names the source knows the game by (IGDB's alternative and regional names): a match on one counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_titles: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// The source's own ids of the platforms it lists the game on (IGDB platform ids, TheGamesDB's, ScreenScraper's
    /// system id): of same-titled results, one on the console the game was found on is taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_ids: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
}

/// `AchievementsInfo.points`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AchievementsInfoPoints {
    pub earned: i64,
    pub total: i64,
}

/// One entry of `AchievementsInfo.list`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AchievementsInfoListItem {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub unlocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlocked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// RetroAchievements: the achievement's points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points: Option<i64>,
    /// RetroAchievements: earned in hardcore mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardcore: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AchievementsInfo {
    /// Where the list comes from: Steam, RetroAchievements (ROMs), GOG or Epic (their games)... Absent means Steam.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<AchievementsProvider>,
    pub total: i64,
    pub unlocked: i64,
    /// RetroAchievements: points earned and possible; recomp: gamerscore; Epic: XP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points: Option<AchievementsInfoPoints>,
    /// RetroAchievements: the game's page; GOG / Epic: the game's store page, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub list: Vec<AchievementsInfoListItem>,
}

string_enum! {
    /// 'recomp': an installed Xbox 360 recompilation's own unlock file and the game's own achievement table. 'gog':
    /// GOG's achievements of a GOG game, read with the GOG account signed in to PlayOut. 'epic': Epic's achievements
    /// of an Epic game, read with the Epic account signed in to PlayOut.
    AchievementsProvider {
        Steam => "steam",
        Retroachievements => "retroachievements",
        Recomp => "recomp",
        Gog => "gog",
        Epic => "epic",
    }
}

string_enum! {
    /// `RetroAchievementsStatus.state`. signed-out: no username or key. checking: a check or sync is running.
    /// signed-in: the key was accepted. invalid: RetroAchievements rejected the username or key. error: it could not
    /// be reached (message says why).
    RetroAchievementsStatusState {
        SignedOut => "signed-out",
        Checking => "checking",
        SignedIn => "signed-in",
        Invalid => "invalid",
        Error => "error",
    }
}

/// The RetroAchievements account of Settings > Emulators, as the last check or sync left it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RetroAchievementsStatus {
    pub state: RetroAchievementsStatusState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Avatar image URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Hardcore points (RetroAchievements' main score).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub softcore_points: Option<i64>,
    /// ROMs matched to a RetroAchievements game by the last sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<i64>,
    /// ROMs the last sync looked at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roms: Option<i64>,
    /// When the last sync finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Bumped by every change of the username or key: a status with a higher revision than the one shown when the
    /// user edited answers that edit (an older sync still running reports the old revision).
    pub revision: i64,
}

string_enum! {
    /// `RatingsProgress.stage`.
    RatingsProgressStage {
        Gmr => "gmr",
        Steam => "steam",
        Igdb => "igdb",
    }
}

/// The review scores pass: `done` of `total` games looked at. `stage` 'steam': Steam's review summaries (100 games
/// a request, seconds for a library); 'igdb': IGDB for the games without a Steam score (title searches, a few a
/// second). `paused`: Steam or IGDB stopped answering; the pass waits 15 minutes. `current`: the game searched
/// for. total 0 = no pass runs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RatingsProgress {
    pub done: i64,
    pub total: i64,
    pub stage: RatingsProgressStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

string_enum! {
    /// `PlayersProgress.stage`.
    PlayersProgressStage {
        Download => "download",
        Reading => "reading",
    }
}

/// LaunchBox's player counts: `stage` 'download' (bytes of Metadata.zip) or 'reading' (bytes of its Metadata.xml
/// read). total 0 = idle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlayersProgress {
    pub stage: PlayersProgressStage,
    pub done: i64,
    pub total: i64,
}

string_enum! {
    /// `HltbProgress.source`. 'sort': the H.L.T.B. sort's lookups of games without a time, shown as the Library's
    /// "Looking up H.L.T.B. times" line; absent: the start-up pass (bottom bar).
    HltbProgressSource {
        Sort => "sort",
    }
}

/// The background HowLongToBeat pass (games never matched, earlier misses, times from older versions): `done` of
/// `total` games looked at, `current` the one being matched. total 0 = no pass runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HltbProgress {
    pub done: i64,
    pub total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<HltbProgressSource>,
}

string_enum! {
    /// Which art the bottom bar is counting: one cover per game (cover lane), then the rest of each game's art.
    ArtProgressStage {
        Cover => "cover",
        Art => "art",
    }
}

/// The game art downloads (ARCHITECTURE.md §4.6 "Art progress"): `done` of `total` games through the stage on show;
/// covers while the cover lane has games, then the full lane's art. total 0 = idle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ArtProgress {
    pub stage: ArtProgressStage,
    pub done: i64,
    pub total: i64,
}

string_enum! {
    /// `MetadataProgress.status`.
    MetadataProgressStatus {
        Pending => "pending",
        Done => "done",
        Failed => "failed",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataProgress {
    pub game_id: String,
    pub status: MetadataProgressStatus,
    /// Games still waiting or in flight in either lane.
    pub remaining: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Which lane produced the event (ARCHITECTURE.md 4.6 "Art pipeline"); absent from the browser mock's events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<MetadataLane>,
    /// Games accepted by `enqueue` and not yet finished by both lanes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<i64>,
    /// Games the cover lane still has to look at (waiting + in flight).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_lane: Option<i64>,
    /// Games the full lane still has to look at (waiting, in flight, or paused behind the cover lane).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_lane: Option<i64>,
    /// Games finished by both lanes since the queues were last empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<i64>,
}

string_enum! {
    /// The two metadata queues: the cover lane lands one cover per game from local caches, direct URLs and
    /// SteamGridDB ahead of everything else; the full lane runs the text chain, the remaining art kinds and HLTB.
    MetadataLane {
        Cover => "cover",
        Full => "full",
    }
}
