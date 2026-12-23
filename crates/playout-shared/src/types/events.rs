// Events (core -> UI): the PlayOutEvents map of src/shared/types.ts (part of `crate::types`, see types.rs).
//
// TS: `interface PlayOutEvents { 'library:changed': {...}; ... }` and `type PlayOutEventName = keyof PlayOutEvents`.
// Here: `enum PlayOutEvent`, one variant per event carrying its payload (variant = the event name in PascalCase),
// and the field-less `enum PlayOutEventName` with the original names. An inline payload type is `<Variant>Payload`.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::{
    string_enum, AccountStatus, ArtProgress, EmulatorSetupProgress, HltbProgress, IgdbLoginStatus,
    InstallProgress, InstallQueueEntry, LaunchError, MetadataProgress, ParseEnumError,
    PlayersProgress, Ps3UpdateProgress, RatingsProgress, RetroAchievementsStatus,
    RomDownloadProgress, ScanProgress, ScreenRemoteLibrary, ScreenshotsProgress, Settings,
    SteamScreenshot, StreamSession, StreamingStatus, SystemStatus, UpdateStatus,
};
use crate::controller_wake::ControllerWakeStatus;
use crate::convert::ConvertStatus;
use crate::emulation_move::EmulationMoveProgress;
use crate::memory::MemoryStatus;
use crate::metadata_cloud::{MetadataCloudNotice, MetadataCloudStatus};
use crate::overlay::{
    ComboCaptureEvent, HomeButtonStatus, OverlayPadState, OverlayState, PerformanceStatus,
};
use crate::overlay_extras::OverlayExtrasStatus;
use crate::peerparty::{
    OfflineModeStatus, PeerPartyCompatible, PeerPartyProgress, PeerPartySession, PeerPartyStatus,
};
use crate::recomp::{RecompHeldImage, RecompImageOffer, RecompImportProgress, RecompProgress};
use crate::upgrades::UpgradeProgress;
use crate::vr_mods::VrModProgress;
use crate::web_viewer::WebViewerState;

string_enum! {
    /// `PlayOutEvents['library:changed'].reason`.
    LibraryChangedReason {
        Scan => "scan",
        Update => "update",
        Metadata => "metadata",
        Session => "session",
        Remove => "remove",
        Import => "import",
    }
}

/// The payload of 'library:changed'.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryChangedPayload {
    pub reason: LibraryChangedReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_ids: Option<Vec<String>>,
    /// Games that left under one id and live on under another (a converted ROM's record follows its new file: the
    /// library service's rekeyRom): old id -> new id. An open game page follows its game.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<IndexMap<String, String>>,
}

/// The payload of 'install-size:progress': the install-size scan (installed folders measured, other games looked
/// up): `done` of `total` games, `remaining` = total - done. total 0 = idle. `paused`: the stores stopped answering;
/// the scan resumes later.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InstallSizeProgressPayload {
    pub remaining: i64,
    pub done: i64,
    pub total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    /// The game whose install folder is being added up right now (a large one takes a while).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

/// The payload of 'trim:started': Trim Games (Settings › Library) started converting ROM games: how many, their
/// titles, and whether they came from the look at the whole library when it was switched on (else they are new to
/// the library).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrimStartedPayload {
    pub count: i64,
    pub titles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_library: Option<bool>,
}

/// The payload of 'trim:skipped': Trim Games left ROM games as they are (a missing key or emulator, a format it
/// cannot convert): one game's title, or with `count` several games' titles for one reason.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrimSkippedPayload {
    pub title: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
}

/// The payload of 'streaming:logins': this PC took a paired host's logins for these services (it had none of its
/// own).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingLoginsPayload {
    pub host_name: String,
    pub services: Vec<String>,
}

/// The payload of 'streaming:igdb-login': this PC took a paired PC's IGDB login (it won: it works, or it is the
/// newest).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingIgdbLoginPayload {
    pub pc_name: String,
}

/// The payload of 'streaming:updates': a game this PC already has got its missing updates and DLC from a host in
/// the background (files > 0), or could not (error; shown once per game and run).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamingUpdatesPayload {
    pub title: String,
    pub host_name: String,
    pub files: i64,
    pub bytes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The payload of 'steam-dlc:applied': DLC choices planned at install time were applied (or failed) after the
/// install finished.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamDlcAppliedPayload {
    pub game_id: String,
    pub title: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The payload of 'recomp:changed': recompilations installed, removed, updated, preferred or their saves changed:
/// re-read what is shown.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompChangedPayload {
    pub ids: Vec<String>,
}

/// The payload of 'recomp:image-offers': the "Delete the original disc image?" questions waiting for an answer
/// changed: the UI asks them one at a time.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompImageOffersPayload {
    pub offers: Vec<RecompImageOffer>,
}

/// `PlayOutEvents['recomp:held-images'].note`: a test's outcome to show (a toast), e.g. the test passed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompHeldImagesPayloadNote {
    pub ok: bool,
    pub message: String,
}

/// The payload of 'recomp:held-images': disc images moved aside for a recompilation's test run changed: the UI asks
/// the ones with a verdict one at a time.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompHeldImagesPayload {
    pub items: Vec<RecompHeldImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<RecompHeldImagesPayloadNote>,
}

/// The payload of 'vr-mods:changed': VR mods downloaded, updated or removed, or updates found: re-read what is
/// shown.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VrModsChangedPayload {
    pub ids: Vec<String>,
}

/// The payload of 'peerparty:session': a game started or stopped running through PeerParty.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerpartySessionPayload {
    pub session: Option<PeerPartySession>,
}

/// The payload of 'peerparty:offline-notice': with Offline Mode on, a game started normally instead of through
/// PeerParty: why (anti-cheat, no program …).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeerpartyOfflineNoticePayload {
    pub game_id: String,
    pub title: String,
    pub message: String,
}

/// The payload of 'steam-screenshots:updated': a Steam game's screenshot list or saved thumbnails changed (an open
/// game page shows them at once).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamScreenshotsUpdatedPayload {
    pub game_id: String,
    pub items: Vec<SteamScreenshot>,
}

/// The payload of 'overlay:ingame-notice': the in-game overlay was turned off for a game (it crashed, or the
/// overlay faulted): a toast in the main window.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OverlayIngameNoticePayload {
    pub game_id: String,
    pub title: String,
    pub message: String,
}

/// The payload of 'session:started'.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionStartedPayload {
    pub game_id: String,
    pub started_at: String,
}

/// The payload of 'session:ended'.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionEndedPayload {
    pub game_id: String,
    pub started_at: String,
    pub ended_at: String,
    pub minutes: i64,
}

/// The payload of 'launch:error'. `launchOptionId`: the launch option that failed to start (the PC-saves question
/// starts the same one again).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchErrorPayload {
    pub game_id: String,
    pub error: LaunchError,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_option_id: Option<String>,
}

/// The payload of 'pc-saves:changed': a game's PC Saves copy changed (copied, a conflict, a folder chosen or
/// cleared).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PcSavesChangedPayload {
    pub game_id: String,
}

/// The payload of 'window:focus'.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WindowFocusPayload {
    pub focused: bool,
}

/// An event without data (TS `Record<string, never>`): serializes as `{}`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmptyPayload {}

/// Generates PlayOutEvent, PlayOutEventName and the mapping between them from one table, so they cannot drift.
macro_rules! playout_events {
    ($( $(#[$m:meta])* $variant:ident($payload:ty) => $name:literal ),+ $(,)?) => {
        /// An event the core sends to the UI (TS `PlayOutEvents`: event name → payload), with its payload.
        /// As JSON: `{ "event": "<name>", "payload": <payload> }`.
        #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
        #[serde(tag = "event", content = "payload")]
        pub enum PlayOutEvent {
            $( $(#[$m])* #[serde(rename = $name)] $variant($payload) ),+
        }

        /// The name of an event (TS `keyof PlayOutEvents`).
        #[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum PlayOutEventName {
            $( $(#[$m])* #[serde(rename = $name)] $variant ),+
        }

        impl PlayOutEventName {
            /// Every event name, in the order of the TypeScript interface.
            pub const ALL: &'static [PlayOutEventName] = &[$(PlayOutEventName::$variant),+];

            /// The original event name ('library:changed').
            pub const fn as_str(&self) -> &'static str {
                match self { $(PlayOutEventName::$variant => $name),+ }
            }
        }

        impl ::std::str::FromStr for PlayOutEventName {
            type Err = ParseEnumError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($name => Ok(PlayOutEventName::$variant),)+
                    _ => Err(ParseEnumError { type_name: "PlayOutEventName", value: s.to_string() }),
                }
            }
        }

        impl PlayOutEvent {
            /// Which event this is.
            pub fn name(&self) -> PlayOutEventName {
                match self { $(PlayOutEvent::$variant(_) => PlayOutEventName::$variant),+ }
            }

            /// The payload as JSON (what the TypeScript listener received).
            pub fn payload_json(&self) -> Result<serde_json::Value, serde_json::Error> {
                match self { $(PlayOutEvent::$variant(payload) => serde_json::to_value(payload)),+ }
            }

            /// The event `name` with the payload read from JSON.
            pub fn from_payload_json(
                name: PlayOutEventName,
                payload: serde_json::Value,
            ) -> Result<Self, serde_json::Error> {
                Ok(match name {
                    $(PlayOutEventName::$variant => PlayOutEvent::$variant(serde_json::from_value(payload)?)),+
                })
            }
        }
    };
}

impl ::std::fmt::Display for PlayOutEventName {
    fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
        f.write_str(self.as_str())
    }
}

playout_events! {
    LibraryChanged(LibraryChangedPayload) => "library:changed",
    ScanProgress(ScanProgress) => "scan:progress",
    MetadataProgress(MetadataProgress) => "metadata:progress",
    /// The game art downloads (covers, then the remaining art), a few times a second at most; total 0 = idle.
    ArtProgress(ArtProgress) => "art:progress",
    /// The install-size scan; total 0 = idle.
    InstallSizeProgress(InstallSizeProgressPayload) => "install-size:progress",
    /// LaunchBox's player counts being downloaded and read, a few times a second at most; total 0 = idle.
    PlayersProgress(PlayersProgress) => "players:progress",
    /// Settings › Convert: the converter's download and the run, each file's state.
    ConvertProgress(ConvertStatus) => "convert:progress",
    /// The Emulation folder being moved (Settings › Library), a few times a second at most; 'done' when it ended.
    EmulationMoveProgress(EmulationMoveProgress) => "emulation-move:progress",
    /// Trim Games (Settings › Library) started converting ROM games.
    TrimStarted(TrimStartedPayload) => "trim:started",
    /// Trim Games left ROM games as they are.
    TrimSkipped(TrimSkippedPayload) => "trim:skipped",
    /// A recompilation installing / updating (the core's recomp), a few times a second at most.
    RecompProgress(RecompProgress) => "recomp:progress",
    /// Settings › Recompilations › Import moving the folders.
    RecompImportProgress(RecompImportProgress) => "recomp:import-progress",
    /// This PC took a paired host's logins for these services (it had none of its own).
    StreamingLogins(StreamingLoginsPayload) => "streaming:logins",
    /// This PC took a paired PC's IGDB login (it won: it works, or it is the newest).
    StreamingIgdbLogin(StreamingIgdbLoginPayload) => "streaming:igdb-login",
    /// A game this PC already has got its missing updates and DLC from a host in the background, or could not.
    StreamingUpdates(StreamingUpdatesPayload) => "streaming:updates",
    /// The metadata cloud's sync, token or queue changed (Settings › Metadata › Cloud metadata).
    MetadataCloudStatus(MetadataCloudStatus) => "metadata-cloud:status",
    /// A saved edit was published, suggested, queued or refused (a toast).
    MetadataCloudNotice(MetadataCloudNotice) => "metadata-cloud:notice",
    /// DLC choices planned at install time were applied (or failed) after the install finished.
    SteamDlcApplied(SteamDlcAppliedPayload) => "steam-dlc:applied",
    /// An Upgrade menu action running, done or failed for a game.
    UpgradesProgress(UpgradeProgress) => "upgrades:progress",
    /// A PS3 game's update being checked, downloaded or installed.
    Ps3UpdateProgress(Ps3UpdateProgress) => "ps3-update:progress",
    /// Recompilations installed, removed, updated, preferred or their saves changed: re-read what is shown.
    RecompChanged(RecompChangedPayload) => "recomp:changed",
    /// The "Delete the original disc image?" questions waiting for an answer changed.
    RecompImageOffers(RecompImageOffersPayload) => "recomp:image-offers",
    /// Disc images moved aside for a recompilation's test run changed.
    RecompHeldImages(RecompHeldImagesPayload) => "recomp:held-images",
    /// A VR mod downloading (the core's vr_mods), a few times a second at most.
    VrModsProgress(VrModProgress) => "vr-mods:progress",
    /// VR mods downloaded, updated or removed, or updates found: re-read what is shown.
    VrModsChanged(VrModsChangedPayload) => "vr-mods:changed",
    /// A game's PeerParty eligibility was (re)checked.
    PeerpartyStatus(PeerPartyStatus) => "peerparty:status",
    /// The games PeerParty is offered for (Filters > L.A.N. Party), after a sweep of unscanned folders ended.
    PeerpartyCompatible(PeerPartyCompatible) => "peerparty:compatible",
    /// PeerParty downloading, checking or starting a game, a few times a second at most.
    PeerpartyProgress(PeerPartyProgress) => "peerparty:progress",
    /// A game started or stopped running through PeerParty.
    PeerpartySession(PeerpartySessionPayload) => "peerparty:session",
    /// Offline Mode's PeerParty downloading, checked or failed (Settings › Library).
    PeerpartyOffline(OfflineModeStatus) => "peerparty:offline",
    /// With Offline Mode on, a game started normally instead of through PeerParty: why.
    PeerpartyOfflineNotice(PeerpartyOfflineNoticePayload) => "peerparty:offline-notice",
    /// The background HowLongToBeat pass, a few times a second at most; total 0 = idle.
    HltbProgress(HltbProgress) => "hltb:progress",
    /// The background Steam screenshot downloads, a few times a second at most; total 0 = idle.
    ScreenshotsProgress(ScreenshotsProgress) => "screenshots:progress",
    /// Copying the paired hosts' metadata and art into this PC, a few times a second at most; total 0 = idle.
    HostSyncProgress(ScreenshotsProgress) => "host-sync:progress",
    /// The emulator setup's progress (a few times a second at most; total 0 = idle).
    EmulatorSetupProgress(EmulatorSetupProgress) => "emulator-setup:progress",
    /// A Steam game's screenshot list or saved thumbnails changed (an open game page shows them at once).
    SteamScreenshotsUpdated(SteamScreenshotsUpdatedPayload) => "steam-screenshots:updated",
    /// The review scores pass, a few times a second at most; total 0 = idle.
    RatingsProgress(RatingsProgress) => "ratings:progress",
    /// Twitch refused the saved IGDB credentials, or a refusal was lifted.
    IgdbLogin(IgdbLoginStatus) => "igdb:login",
    SettingsChanged(Settings) => "settings:changed",
    /// The home button's state changed (Settings › Controls).
    HomeStatus(HomeButtonStatus) => "home:status",
    /// Settings › Controls is recording a new combo: the buttons held so far, and the combo when done.
    HomeCapture(ComboCaptureEvent) => "home:capture",
    /// The overlay opened or closed (both windows).
    OverlayState(OverlayState) => "overlay:state",
    /// The in-app web viewer of the game page's Steam links opened, navigated or closed.
    WebViewerState(WebViewerState) => "web-viewer:state",
    /// The pads, while the in-game overlay is open (its UI navigates with them; it has no focus).
    OverlayPad(OverlayPadState) => "overlay:pad",
    /// The in-game overlay was turned off for a game (it crashed, or the overlay faulted): a toast in the main
    /// window.
    OverlayIngameNotice(OverlayIngameNoticePayload) => "overlay:ingame-notice",
    /// The power profile in effect changed.
    PerformanceStatus(PerformanceStatus) => "performance:status",
    /// A memory cleanup pass started or ended, or the setting or the power helper changed (Settings › System).
    MemoryStatus(MemoryStatus) => "memory:status",
    /// Wake with the Xbox button: its administrator step ran (Settings › System).
    ControllerWakeStatus(ControllerWakeStatus) => "controller-wake:status",
    /// The overlay's extra tiles changed (frame limit, sync, performance overlay, Auto HDR, CPU boost, RTSS).
    OverlayExtras(OverlayExtrasStatus) => "overlay:extras",
    SessionStarted(SessionStartedPayload) => "session:started",
    SessionEnded(SessionEndedPayload) => "session:ended",
    /// `launchOptionId`: the launch option that failed to start (the PC-saves question starts the same one again).
    LaunchError(LaunchErrorPayload) => "launch:error",
    /// A game's PC Saves copy changed (copied, a conflict, a folder chosen or cleared).
    PcSavesChanged(PcSavesChangedPayload) => "pc-saves:changed",
    /// Every change of a tracked install, at most once per second per game.
    InstallProgress(InstallProgress) => "install:progress",
    /// The install queue changed (added, started, finished, removed, moved): every entry, the active one first.
    InstallsQueue(Vec<InstallQueueEntry>) => "installs:queue",
    /// Sign-in, sign-out, import start/end: the full account list.
    AccountsChanged(Vec<AccountStatus>) => "accounts:changed",
    SystemStatus(SystemStatus) => "system:status",
    /// Every step of an update of PlayOut, and its download progress.
    UpdateStatus(UpdateStatus) => "update:status",
    /// The RetroAchievements account's state changed (a check, a sync, a sign-out).
    RetroachievementsStatus(RetroAchievementsStatus) => "retroachievements:status",
    WindowFocus(WindowFocusPayload) => "window:focus",
    /// The main window's page is about to be unloaded to save memory (the core's window park): it saves what it has
    /// pending now. Only the main window acts on it.
    WindowParking(EmptyPayload) => "window:parking",
    /// The parked page loads right after this (the park was not called off): the page's unload must not save again.
    /// Only the main window acts on it.
    WindowUnloading(EmptyPayload) => "window:unloading",
    /// Any change of the host or client side of Streaming (tool downloads, port forwarding, pairing, hosts online).
    StreamingStatus(StreamingStatus) => "streaming:status",
    /// The paired hosts' games changed (refresh, host online/offline, a client game added or removed).
    StreamingLibrary(ScreenRemoteLibrary) => "streaming:library",
    /// A stream starting, running or ending on this PC (client).
    StreamingSession(StreamSession) => "streaming:session",
    /// A ROM download from a host, at most a few times a second.
    StreamingDownload(RomDownloadProgress) => "streaming:download",
}
