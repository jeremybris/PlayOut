//! PlayOut — the typed API the UI calls (port of `src/shared/api.ts`).
//!
//! In the Electron app this interface was implemented twice: by the preload bridge (every method ->
//! `ipcRenderer.invoke('playout:<method>', ...args)`) and by an in-memory mock so the UI ran in a plain browser. Here
//! there is no IPC bridge: `playout-core` implements [`PlayOutApi`] in its `ipc` module and the UI only ever holds an
//! `Arc<dyn PlayOutApi>`.
//!
//! Conventions of the port (so implementers and callers agree without reading each other):
//! - every TS method `fooBar(args): Promise<T>` is `async fn foo_bar(&self, args) -> ApiResult<T>`;
//! - `string` parameters are `&str`, arrays are slices, `x?: T` / `T | null` are `Option<..>` (`Option<&str>`,
//!   `Option<&[T]>`); records (patches, requests, options objects) are passed by value;
//! - an inline options object is the struct `<MethodName>Options`, an inline result the struct `<MethodName>Result`
//!   (both defined in this file), an inline literal union a small enum defined in this file;
//! - `api.on(event, listener)` is [`PlayOutApi::on`] with one listener for every event, plus [`on_event`] /
//!   [`on_events`] for the "one event name" form of the original.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::controller_wake::ControllerWakeStatus;
use crate::convert::{
    ConvertDirectionRequest, ConvertMissing, ConvertNeed, ConvertRequest, ConvertStatus,
};
use crate::emulation_move::{
    EmulationFolderOffer, EmulationMoveMode, EmulationMovePlan, EmulationMoveRequest,
    EmulationMoveResult,
};
use crate::friends::SteamFriendsStatus;
use crate::memory::MemoryStatus;
use crate::metadata_cloud::{MetadataCloudConfigPatch, MetadataCloudStatus, MetadataSuggestion};
use crate::metadata_edit::{MetadataEdit, MetadataEditField, MetadataLayers};
use crate::overlay::{
    DisplayMode, DisplayStatus, HomeButtonStatus, MediaAction, MediaSession, MusicLibrary,
    OverlayState, PerformanceStatus, PowerChoice,
};
use crate::overlay_extras::{
    IntelGraphicsStatus, LiveStats, OverlayExtrasStatus, PerfOverlayLevel,
};
use crate::parked_notices::ParkedNotice;
use crate::pc_saves::{PcSaveFolderCheck, PcSaveView};
use crate::peerparty::{
    OfflineModeStatus, PeerPartyCompatible, PeerPartyInviteResult, PeerPartyOverlayStatus,
    PeerPartyPlayOptions, PeerPartySession, PeerPartyStatus,
};
use crate::recomp::{
    GameFileState, GameRecomps, RecompAddInput, RecompBrowseView, RecompCatalogStatus,
    RecompCloudState, RecompDeleteChoice, RecompExecutables, RecompHeldAnswer, RecompHeldImage,
    RecompImageOffer, RecompImportRequest, RecompImportResult, RecompImportScan,
    RecompLaunchResult, RecompRelease, RecompRepoCheck, RecompSaves, RecompSettingsView,
};
use crate::types::{
    AccountStatus, AchievementsInfo, AppInfo, CredentialCheck, CredentialService, DiscoveredHost,
    EmulatorSetupStatus, EmulatorStatus, GameDetails, GameUserPatch, IgdbLoginStatus,
    ImportOwnedResult, ImportResult, InstallProgress, InstallQueueEntry, InstallResult,
    LaunchResult, LibraryGame, LocalDeleteOptions, LocalDeletePlan, LocalDeleteResult,
    MetadataCandidate, PairedHost, ParkResumeState, PerfSample, PlayOutEvent, PlayOutEventName,
    PlaySession, PowerAction, PowerMode, Ps3UpdateResult, RetroAchievementsStatus, ScanResult,
    ScreenLibrarySnapshot, ScreenRemoteLibrary, ServiceCredentials, Settings, SettingsPatch,
    SourceId, SourceStatus, SteamDlcInfo, SteamDlcResult, SteamScreenshot, StorageDrive,
    StoreSourceId, StreamingStatus, SystemInfo, SystemStatus, UpdateStatus, WindowsSettingsPage,
};
use crate::upgrades::{UpgradeAction, UpgradeStatus};
use crate::vr_mods::{VrModRelease, VrModsView};
use crate::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerState};

// ---------------------------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------------------------

/// What an API call rejects with: the message the UI shows (the `Error.message` of the original; user-facing ones are
/// already translated by the side that raised them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub message: String,
}

impl ApiError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The message, as the UI shows it.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        // `{:#}`: a context added on the way up stays in front of the cause ("context: cause"); an error without
        // context is its own message, as in the original.
        Self::new(format!("{err:#}"))
    }
}

impl From<String> for ApiError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for ApiError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(err: serde_json::Error) -> Self {
        Self::new(err.to_string())
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

// ---------------------------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------------------------

/// A listener for main-process events. It gets every event; [`on_event`] wraps one that wants a single event name.
pub type EventListener = Arc<dyn Fn(&PlayOutEvent) + Send + Sync>;

/// Stops a subscription made with [`PlayOutApi::on`]. Dropping it without calling it keeps the subscription.
pub type Unsubscribe = Box<dyn FnOnce() + Send + Sync>;

/// Subscribe to one event (the original `api.on(event, listener)`); returns an unsubscribe function.
pub fn on_event(
    api: &dyn PlayOutApi,
    event: PlayOutEventName,
    listener: impl Fn(&PlayOutEvent) + Send + Sync + 'static,
) -> Unsubscribe {
    api.on(Arc::new(move |payload: &PlayOutEvent| {
        if payload.name() == event {
            listener(payload)
        }
    }))
}

/// Subscribe to several events with one listener; returns an unsubscribe function.
pub fn on_events(
    api: &dyn PlayOutApi,
    events: &[PlayOutEventName],
    listener: impl Fn(&PlayOutEvent) + Send + Sync + 'static,
) -> Unsubscribe {
    let events: Vec<PlayOutEventName> = events.to_vec();
    api.on(Arc::new(move |payload: &PlayOutEvent| {
        if events.contains(&payload.name()) {
            listener(payload)
        }
    }))
}

/// The listener list behind [`PlayOutApi::on`], for implementers of the API (the main process, the UI's mock): what
/// the preload bridge's `ipcRenderer.on(IPC_EVENT_CHANNEL, ...)` fan-out was.
#[derive(Default)]
pub struct EventHub {
    inner: Arc<Mutex<EventHubInner>>,
}

#[derive(Default)]
struct EventHubInner {
    next_id: u64,
    listeners: Vec<(u64, EventListener)>,
}

impl EventHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a listener; the returned function removes it (calling it twice is harmless).
    pub fn subscribe(&self, listener: EventListener) -> Unsubscribe {
        let id = {
            let mut inner = self.inner.lock();
            inner.next_id += 1;
            let id = inner.next_id;
            inner.listeners.push((id, listener));
            id
        };
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.lock().listeners.retain(|(other, _)| *other != id);
            }
        })
    }

    /// Call every listener, in the order they subscribed. The list is copied first, so a listener may subscribe or
    /// unsubscribe while it runs.
    pub fn emit(&self, event: &PlayOutEvent) {
        let listeners: Vec<EventListener> = self
            .inner
            .lock()
            .listeners
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(event);
        }
    }

    pub fn listener_count(&self) -> usize {
        self.inner.lock().listeners.len()
    }
}

impl Clone for EventHub {
    /// Another handle on the same listener list.
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl fmt::Debug for EventHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventHub")
            .field("listeners", &self.listener_count())
            .finish()
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Inline types of the interface (literal unions, options objects, results)
// ---------------------------------------------------------------------------------------------------------------

/// A string-literal union: an enum that serializes as the original strings, with `as_str()` and `FromStr`.
macro_rules! string_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        $vis enum $name {
            $($(#[$vmeta])* $variant),+
        }

        impl $name {
            /// Every value, in the original's order.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The original string.
            pub fn as_str(&self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = anyhow::Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($text => Ok($name::$variant),)+
                    other => Err(anyhow::anyhow!(concat!("unknown ", stringify!($name), ": {}"), other)),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                value.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

string_enum! {
    /// `resolveMetadataSuggestion`'s action: approve (merge) or reject (close).
    pub enum MetadataSuggestionAction {
        Approve => "approve",
        Reject => "reject",
    }
}

string_enum! {
    /// `generateFolders`'s kind: an empty "roms" folder or an "Emulation" folder.
    pub enum GenerateFoldersKind {
        Roms => "roms",
        Emulation => "emulation",
    }
}

string_enum! {
    /// `setCustomMedia`'s kind: the art a user-chosen image replaces.
    pub enum CustomMediaKind {
        Cover => "cover",
        Hero => "hero",
        Logo => "logo",
        Icon => "icon",
    }
}

string_enum! {
    /// Both sides of a save copy changed (`resolveRecompConflict`, `resolvePcSaveConflict`): keep this PC's saves
    /// ('local'), the Emulation folder's copy ('cloud'), or start fresh ('fresh').
    pub enum SaveConflictKeep {
        Local => "local",
        Cloud => "cloud",
        Fresh => "fresh",
    }
}

string_enum! {
    /// `openRecompFolder`'s folder: the install folder, the first save folder, or the folder holding the copies.
    pub enum RecompFolderKind {
        Install => "install",
        Saves => "saves",
        Copies => "copies",
    }
}

string_enum! {
    /// `answerRecompImageOffer`'s answer: a `RecompDeleteChoice`, or 'keep'.
    pub enum RecompImageOfferAnswer {
        Delete => "delete",
        DeleteFolder => "delete-folder",
        DeleteBoth => "delete-both",
        Keep => "keep",
    }
}

impl RecompImageOfferAnswer {
    /// The delete the answer asks for; `None` for 'keep'.
    pub fn delete_choice(&self) -> Option<RecompDeleteChoice> {
        match self {
            RecompImageOfferAnswer::Keep => None,
            other => other.as_str().parse().ok(),
        }
    }
}

impl From<RecompDeleteChoice> for RecompImageOfferAnswer {
    fn from(choice: RecompDeleteChoice) -> Self {
        // RecompDeleteChoice's strings are a subset of this enum's.
        choice
            .as_str()
            .parse()
            .unwrap_or(RecompImageOfferAnswer::Keep)
    }
}

/// `applyPowerProfile`'s profile: a `PowerChoice`, or 'none' (back to how Windows was before PlayOut changed it).
#[derive(Clone, Debug, PartialEq)]
pub enum ApplyPowerProfileChoice {
    None,
    Profile(PowerChoice),
}

impl ApplyPowerProfileChoice {
    /// The profile to switch to; `None` for 'none'.
    pub fn profile(&self) -> Option<&PowerChoice> {
        match self {
            ApplyPowerProfileChoice::None => None,
            ApplyPowerProfileChoice::Profile(profile) => Some(profile),
        }
    }
}

impl From<PowerChoice> for ApplyPowerProfileChoice {
    fn from(profile: PowerChoice) -> Self {
        ApplyPowerProfileChoice::Profile(profile)
    }
}

impl Serialize for ApplyPowerProfileChoice {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ApplyPowerProfileChoice::None => serializer.serialize_str("none"),
            ApplyPowerProfileChoice::Profile(profile) => profile.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ApplyPowerProfileChoice {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.as_str() == Some("none") {
            return Ok(ApplyPowerProfileChoice::None);
        }
        PowerChoice::deserialize(value)
            .map(ApplyPowerProfileChoice::Profile)
            .map_err(serde::de::Error::custom)
    }
}

/// `addManualGame`'s input.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddManualGameInput {
    pub exe_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// The same record under the `<MethodName>Options` name.
pub type AddManualGameOptions = AddManualGameInput;

/// `generateFolders`'s result: the folder made, how many folders were created and how many already existed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GenerateFoldersResult {
    pub path: String,
    pub created: u32,
    pub existing: u32,
}

/// `launchGame`'s options: with `emulatorId`, through that emulator; with `launchOptionId`, that launch option.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchGameOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulator_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_option_id: Option<String>,
}

/// `getRunningGame`'s result: the game currently tracked as running.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunningGame {
    pub game_id: String,
    /// ISO time.
    pub started_at: String,
}

/// `refreshMetadata`'s options.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RefreshMetadataOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
}

/// `refreshMetadata`'s result: how many games were queued.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RefreshMetadataResult {
    pub queued: u32,
}

/// One file type of a file dialog (`chooseFile`'s `filters`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileFilter {
    pub name: String,
    pub extensions: Vec<String>,
}

/// `chooseFile`'s options.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChooseFileOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<Vec<FileFilter>>,
    /// The folder the dialog opens in (ignored when it does not exist).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_path: Option<String>,
}

/// `openFolders`'s options. `recompilations`: the Recompilations folder too (Filters > Recompilations).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenFoldersOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recompilations: Option<bool>,
}

/// `openFolders`'s result: the folders that exist were opened, the rest are returned as missing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenFoldersResult {
    pub opened: Vec<String>,
    pub missing: Vec<String>,
}

/// `addRecomp`'s result: the added recompilation's id and the key of the title it joined.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddRecompResult {
    pub id: String,
    pub title_key: String,
}

/// The result of answering a disc-image question (`answerRecompImageOffer`, `answerRecompHeldImage`). `ok` false:
/// `message` says why nothing more was deleted / what stayed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecompAnswerResult {
    pub ok: bool,
    pub message: String,
}

/// The same record under the `<MethodName>Result` names.
pub type AnswerRecompImageOfferResult = RecompAnswerResult;
pub type AnswerRecompHeldImageResult = RecompAnswerResult;

/// `applyPowerProfile`'s options. `targetFps`: Dynamic TDP's frame rate (kept as the game's own with `forGame`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApplyPowerProfileOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_fps: Option<u32>,
}

/// `getSteamFriends`'s options. `refresh`: do not serve an answer under 30 s old again.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GetSteamFriendsOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<bool>,
}

// ---------------------------------------------------------------------------------------------------------------
// The API
// ---------------------------------------------------------------------------------------------------------------

#[async_trait]
pub trait PlayOutApi: Send + Sync {
    // --- library -------------------------------------------------------------
    async fn get_library(&self) -> ApiResult<ScreenLibrarySnapshot>;
    /// A game as the screens get it (shared/library-game.ts): the library's games leave out the long fields only the
    /// game page shows; getGameDetails has those.
    async fn get_game(&self, id: &str) -> ApiResult<Option<LibraryGame>>;
    /// The game page's long fields (description, short description, Steam store screenshots) as shown: the cloud's and
    /// the user's own edit laid over, for this PC's games and a paired host's (`remote:` id). Null for an unknown game.
    async fn get_game_details(&self, id: &str) -> ApiResult<Option<GameDetails>>;
    async fn update_game(&self, id: &str, patch: GameUserPatch) -> ApiResult<LibraryGame>;
    /// A game's metadata layers (scraped, cloud, the user's own edit) for the Edit sheet (shared/metadata-edit.ts).
    async fn get_metadata_layers(&self, id: &str) -> ApiResult<MetadataLayers>;
    /// Save the user's own corrections: each field given replaces that field of the game's edit; the fields of `clear`
    /// lose theirs (one save). Returns the game as shown.
    async fn set_metadata_edit(
        &self,
        id: &str,
        edit: MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame>;
    /// Remove the user's edit of `fields` (all when absent): they fall back to the cloud, else the scrapers.
    async fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame>;

    // --- metadata cloud (shared/metadata-cloud.ts; Settings › Metadata › Cloud metadata) ---------------------
    /// Sync state, owner token state (never the token) and queued suggestions. Changes arrive as 'metadata-cloud:status'.
    async fn get_metadata_cloud_status(&self) -> ApiResult<MetadataCloudStatus>;
    /// Change the relay URL, the owner token ('' / null removes it; a new one is checked at once) or suggesting.
    async fn set_metadata_cloud_config(
        &self,
        patch: MetadataCloudConfigPatch,
    ) -> ApiResult<MetadataCloudStatus>;
    /// Ask GitHub again whether the saved token may write to the metadata repository.
    async fn check_metadata_cloud_token(&self) -> ApiResult<MetadataCloudStatus>;
    /// Download all.json now.
    async fn sync_metadata_cloud(&self) -> ApiResult<MetadataCloudStatus>;
    /// Owner: the open suggestions (pull requests labelled 'suggestion') with each field's old -> new value.
    async fn list_metadata_suggestions(&self) -> ApiResult<Vec<MetadataSuggestion>>;
    /// Owner: approve (merge) or reject (close) a suggestion. `headSha`: the suggestion's headSha as listed; approving
    /// is refused when the pull request moved on since.
    async fn resolve_metadata_suggestion(
        &self,
        number: i64,
        action: MetadataSuggestionAction,
        head_sha: &str,
    ) -> ApiResult<()>;
    /// Owner: write this PC's relay URL to the repository, so every PlayOut suggests through it.
    async fn share_metadata_relay_url(&self) -> ApiResult<()>;
    async fn remove_game(&self, id: &str) -> ApiResult<()>;
    /// What "Delete from this PC" would do to an installed game of this PC (for the confirm text); changes nothing.
    async fn get_local_delete_plan(&self, id: &str) -> ApiResult<LocalDeletePlan>;
    /// Delete the game from this PC only: ROM files or a manual game's folder to the Recycle Bin, or the store's uninstall.
    async fn delete_game_locally(
        &self,
        id: &str,
        options: Option<LocalDeleteOptions>,
    ) -> ApiResult<LocalDeleteResult>;
    /// Check Sony's update list for a PS3 game and install what it is missing through RPCS3 (the game menu).
    async fn update_ps3_game(&self, game_id: &str) -> ApiResult<Ps3UpdateResult>;
    async fn get_sessions(&self, game_id: &str) -> ApiResult<Vec<PlaySession>>;

    // --- sources / scanning ----------------------------------------------------
    async fn get_sources(&self) -> ApiResult<Vec<SourceStatus>>;
    /// Scan the given sources (all enabled ones when omitted). Progress arrives through 'scan:progress' events.
    async fn scan_sources(&self, ids: Option<&[SourceId]>) -> ApiResult<ScanResult>;
    /// Settings › Library: asks where, then creates an empty "roms" folder (one folder per ES-DE system) or "Emulation"
    /// folder (bios, hdpacks, roms, saves, storage, texturepacks, tools and their subfolders, EmuDeck's layout) there.
    /// Nothing that exists is changed. null: the picker was cancelled. Settings are left to the caller.
    async fn generate_folders(
        &self,
        kind: GenerateFoldersKind,
    ) -> ApiResult<Option<GenerateFoldersResult>>;
    /// Settings › Library › Emulation Folder: where a pick would put the Emulation folder, what moving it there takes
    /// (size, drive, free space) and whether it may go there (never inside PlayOut's install or data folder).
    async fn plan_emulation_move(
        &self,
        request: EmulationMoveRequest,
    ) -> ApiResult<EmulationMovePlan>;
    /// Move the Emulation folder to `to` (a plan's), or switch to it without moving ('switch'); progress on
    /// 'emulation-move:progress'. Rejects with a translated message (Cancel too); the old folder and setting then stand.
    async fn start_emulation_move(
        &self,
        to: &str,
        mode: EmulationMoveMode,
    ) -> ApiResult<EmulationMoveResult>;
    async fn cancel_emulation_move(&self) -> ApiResult<()>;
    /// The Emulation folder is inside PlayOut's install folder and the user was not asked yet: move it to Documents?
    async fn get_emulation_folder_offer(&self) -> ApiResult<Option<EmulationFolderOffer>>;
    /// The question was answered: not asked again.
    async fn answer_emulation_folder_offer(&self) -> ApiResult<()>;
    async fn add_manual_game(&self, input: AddManualGameInput) -> ApiResult<LibraryGame>;
    /// Scan a folder for executables that look like games and add them; returns the added games.
    async fn add_games_from_folder(&self, folder: &str) -> ApiResult<Vec<LibraryGame>>;

    // --- store accounts / installs (ARCHITECTURE.md §4.8) -----------------------
    /// One status per store, in STORE_SOURCES order. Changes arrive through 'accounts:changed'.
    async fn get_accounts(&self) -> ApiResult<Vec<AccountStatus>>;
    /// Open the store's own sign-in page in a separate window; resolves when that window closes. A sign-in that was
    /// cancelled resolves with `signedIn` unchanged. A successful sign-in starts an import of the owned library.
    async fn sign_in(&self, source: StoreSourceId) -> ApiResult<AccountStatus>;
    /// Forget the account: tokens deleted, the sign-in window's storage cleared. Owned-only games lose `owned`.
    async fn sign_out(&self, source: StoreSourceId) -> ApiResult<AccountStatus>;
    /// Import the owned libraries of the given signed-in sources (every signed-in supported source when omitted).
    async fn import_owned(&self, sources: Option<&[StoreSourceId]>)
        -> ApiResult<ImportOwnedResult>;
    /// Hand an owned, not installed game to its store client's install flow and start tracking the install; while
    /// another game downloads it is added to the install queue instead (`queued` set) and handed over in its turn.
    async fn install_game(&self, id: &str) -> ApiResult<InstallResult>;
    /// A Steam game's DLC with Steam's current choice for each (main steam-dlc/). Rejects for a game that is not Steam's.
    async fn steam_dlc(&self, game_id: &str) -> ApiResult<SteamDlcInfo>;
    /// Turn a Steam game's DLC on or off: `disabled` lists every DLC to turn off (the rest are on). Installed game:
    /// applied now (Steam closed and opened again). Not installed: saved and applied once its install finishes.
    async fn set_steam_dlc(&self, game_id: &str, disabled: &[i64]) -> ApiResult<SteamDlcResult>;
    /// Open the game's page in Steam (its Manage DLC lives there): `steam://nav/games/details/<appid>`.
    async fn open_steam_dlc_page(&self, game_id: &str) -> ApiResult<()>;
    /// The game page's Upgrade menu (PC games, main upgrades/): what each upgrade can do for the installed game now (its
    /// DLSS / FSR / XeSS files, DLSS 5, shader precompiling, OptiScaler, compression) and its ban-risk signals.
    async fn upgrade_status(&self, game_id: &str) -> ApiResult<UpgradeStatus>;
    /// Run an Upgrade menu action; progress comes as 'upgrades:progress', and the new status is returned.
    async fn run_upgrade(&self, game_id: &str, action: UpgradeAction) -> ApiResult<UpgradeStatus>;
    /// Stop the game's running upgrade (shader precompiling, compression), if any.
    async fn cancel_upgrade(&self, game_id: &str) -> ApiResult<()>;
    /// The PC's fixed drives with their size and free space (Settings › Storage). Empty when Windows cannot say.
    async fn get_storage_drives(&self) -> ApiResult<Vec<StorageDrive>>;
    /// Stop tracking an install (the client keeps downloading; the next scan still picks the game up).
    async fn cancel_install_tracking(&self, id: &str) -> ApiResult<()>;
    /// Every install currently tracked, so a reloaded renderer can restore its progress bars.
    async fn get_installs(&self) -> ApiResult<Vec<InstallProgress>>;
    /// The install queue: the game downloading now first, then the ones waiting. Changes arrive as 'installs:queue'.
    async fn get_install_queue(&self) -> ApiResult<Vec<InstallQueueEntry>>;
    /// Take a game out of the queue. A waiting one is just removed. The active one: a ROM download from another PC is
    /// cancelled; a store install stops being tracked (the store may keep downloading) and the next game starts.
    async fn remove_from_install_queue(&self, game_id: &str) -> ApiResult<()>;
    /// Move a waiting game one place earlier (-1) or later (1); the active download keeps its place.
    async fn move_in_install_queue(&self, game_id: &str, delta: i32) -> ApiResult<()>;
    /// Pause one game of the install queue (InstallQueueEntry.paused), or every game when gameId is null. The next game
    /// not paused starts; an active store install stays active (PlayOut cannot pause a store's download: its downloads page
    /// opens so the user pauses it there).
    async fn pause_install(&self, game_id: Option<&str>) -> ApiResult<()>;
    /// Resume one paused game (or every one when gameId is null); it downloads in its turn.
    async fn resume_install(&self, game_id: Option<&str>) -> ApiResult<()>;

    // --- emulation -------------------------------------------------------------
    async fn get_systems(&self) -> ApiResult<Vec<SystemInfo>>;
    async fn get_emulators(&self) -> ApiResult<Vec<EmulatorStatus>>;
    async fn set_emulator_path(
        &self,
        emulator_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<EmulatorStatus>>;
    /// The emulators PlayOut installs: where, which are installed, and the setup's progress.
    async fn get_emulator_setup(&self) -> ApiResult<EmulatorSetupStatus>;
    /// Download and set up these emulators (all missing ones when omitted), in the background.
    async fn setup_emulators(&self, ids: Option<&[String]>) -> ApiResult<EmulatorSetupStatus>;
    /// Update every emulator PlayOut installed to its newest nightly build (stable where none is published). Resolves
    /// when the run has ended, with its report as the status's lastUpdate (the progress goes out meanwhile).
    async fn update_emulators(&self) -> ApiResult<EmulatorSetupStatus>;
    /// Import metadata and media from an existing ES-DE installation (gamelists + downloaded_media).
    async fn import_esde(&self) -> ApiResult<ImportResult>;

    // --- launching -------------------------------------------------------------
    /// Start a game: with `emulatorId`, through that emulator; with `launchOptionId`, that launch option
    /// (shared/launch-options.ts); without either, the remembered choice, else the default.
    async fn launch_game(
        &self,
        id: &str,
        options: Option<LaunchGameOptions>,
    ) -> ApiResult<LaunchResult>;
    /// Remember (`optionId`) or forget (null: ask every time) the launch option Play starts. Only one of the game's play
    /// choices can be remembered.
    async fn set_launch_default(&self, id: &str, option_id: Option<&str>)
        -> ApiResult<LibraryGame>;
    /// A PC game's other programs in its install folder, kept as suggested launch options (manual games only).
    async fn find_launch_programs(&self, id: &str) -> ApiResult<LibraryGame>;
    /// The game currently tracked as running, if any.
    async fn get_running_game(&self) -> ApiResult<Option<RunningGame>>;

    // --- metadata --------------------------------------------------------------
    /// Queue metadata + artwork fetching for the given games (all games without metadata when omitted).
    /// Scrape games again: `ids`, else every game whose metadata never finished plus (without `force`, "Refresh
    /// missing") every matched game missing art, whose missing art only is looked for. Resolves to how many were queued.
    async fn refresh_metadata(
        &self,
        ids: Option<&[String]>,
        options: Option<RefreshMetadataOptions>,
    ) -> ApiResult<RefreshMetadataResult>;
    async fn search_metadata(
        &self,
        game_id: &str,
        query: &str,
    ) -> ApiResult<Vec<MetadataCandidate>>;
    async fn apply_metadata(
        &self,
        game_id: &str,
        candidate: MetadataCandidate,
    ) -> ApiResult<LibraryGame>;
    /// Steam games: the Steam Web API (signed-in account or Settings key). ROMs: RetroAchievements.
    async fn get_achievements(&self, game_id: &str) -> ApiResult<Option<AchievementsInfo>>;
    /// A Steam game's store-page screenshots (fetched from Steam the first time and then kept with the game for a month);
    /// null for a game that is not a Steam game, or when Steam cannot be reached and none were saved.
    async fn get_steam_screenshots(&self, game_id: &str)
        -> ApiResult<Option<Vec<SteamScreenshot>>>;
    /// The game panel opened: measure an installed game that has no size yet, or fetch the store's storage requirement
    /// for one that is not installed. Resolves with the game afterwards.
    async fn refresh_install_size(&self, game_id: &str) -> ApiResult<Option<LibraryGame>>;
    /// A Steam game's panel is open: read the players online now (Steam's Web API, again after ten minutes) and the
    /// all-time peak (SteamCharts, again after a day). Resolves with the game afterwards (null for other games).
    async fn refresh_live_players(&self, game_id: &str) -> ApiResult<Option<LibraryGame>>;
    /// The Library shows the Active Players sort: read the latest player count of every Steam game from SteamCharts (one
    /// game at a time, skipping counts younger than six hours). Resolves when the run is through; the games arrive as
    /// 'library:changed' batches meanwhile.
    async fn refresh_active_players(&self) -> ApiResult<()>;
    /// The Library shows the H.L.T.B. sort: look up the HowLongToBeat times of the games that have none (never looked up,
    /// or HLTB had no match for over a month), one game at a time at HLTB's pace, stopping while HLTB is paused. One run
    /// at a time; resolves when it is through. Progress arrives as 'hltb:progress', the games as 'library:changed' batches.
    async fn refresh_hltb_times(&self) -> ApiResult<()>;
    /// The Library no longer shows the H.L.T.B. sort (another sort, a tab's settings, another screen): refreshHltbTimes's run stops after the lookup in progress.
    async fn stop_hltb_times(&self) -> ApiResult<()>;
    /// Copy a user-chosen image into the media cache and set it as the game's cover/hero/logo/icon.
    async fn set_custom_media(
        &self,
        game_id: &str,
        kind: CustomMediaKind,
        file_path: Option<&str>,
    ) -> ApiResult<LibraryGame>;

    // --- settings --------------------------------------------------------------
    async fn get_settings(&self) -> ApiResult<Settings>;
    async fn update_settings(&self, patch: SettingsPatch) -> ApiResult<Settings>;
    /// Ask a metadata service whether these credentials work (Settings › Metadata tests what the user typed). Never
    /// rejects for a network or service problem: those come back as `unchecked`.
    async fn test_credentials(
        &self,
        service: CredentialService,
        credentials: ServiceCredentials,
    ) -> ApiResult<CredentialCheck>;
    /// Whether Twitch refused the saved IGDB credentials (Settings › Metadata). Changes arrive through 'igdb:login'.
    async fn get_igdb_login_status(&self) -> ApiResult<IgdbLoginStatus>;
    /// The RetroAchievements account (Settings › Emulators). Changes arrive through 'retroachievements:status'.
    async fn get_retro_achievements_status(&self) -> ApiResult<RetroAchievementsStatus>;
    /// Check the account again and refresh every ROM's achievement counts.
    async fn sync_retro_achievements(&self) -> ApiResult<RetroAchievementsStatus>;

    // --- dialogs ---------------------------------------------------------------
    async fn choose_folder(&self, title: Option<&str>) -> ApiResult<Option<String>>;
    async fn choose_file(&self, options: Option<ChooseFileOptions>) -> ApiResult<Option<String>>;

    // --- system ----------------------------------------------------------------
    async fn get_system_status(&self) -> ApiResult<SystemStatus>;
    async fn set_volume(&self, level: f64) -> ApiResult<()>;
    async fn set_muted(&self, muted: bool) -> ApiResult<()>;
    async fn set_brightness(&self, percent: f64) -> ApiResult<()>;
    async fn set_power_mode(&self, mode: PowerMode) -> ApiResult<()>;
    async fn power_action(&self, action: PowerAction) -> ApiResult<()>;
    async fn open_windows_settings(&self, page: WindowsSettingsPage) -> ApiResult<()>;
    async fn get_perf_sample(&self) -> ApiResult<PerfSample>;

    // --- app / window ----------------------------------------------------------
    async fn get_app_info(&self) -> ApiResult<AppInfo>;
    async fn set_fullscreen(&self, fullscreen: bool) -> ApiResult<()>;
    async fn is_fullscreen(&self) -> ApiResult<bool>;
    async fn open_external(&self, url: &str) -> ApiResult<()>;
    /// The in-app web viewer (main/web-viewer): show a Steam game's link (Store, Workshop, PCGamingWiki, Guides) inside
    /// PlayOut's window. Main builds the address from the kind and the app id; its state comes with 'web-viewer:state'.
    async fn open_web_viewer(&self, kind: SteamLinkKind, app_id: i64) -> ApiResult<WebViewerState>;
    async fn close_web_viewer(&self) -> ApiResult<()>;
    /// The game's page opened on a Steam game whose Workshop answer is not known (shared/web-viewer steamWorkshopUnknown):
    /// main asks Steam for that one app, once per game per run (not while the Steam tags are off), and keeps the answer;
    /// the game comes again with 'library:changed' (a paired host's game: 'streaming:library'), its Workshop square shown
    /// when it has one. Resolves with the answer, null when there is none.
    async fn steam_workshop_check(&self, game_id: &str) -> ApiResult<Option<bool>>;
    /// The viewer's Back / Forward / Reload / Open in browser.
    async fn web_viewer_action(&self, action: WebViewerAction) -> ApiResult<()>;
    /// Scroll the viewer's page by `deltaY` CSS pixels (down positive): the controller's D-pad and right stick.
    async fn scroll_web_viewer(&self, delta_y: f64) -> ApiResult<()>;
    /// Where the viewer's page sits in the window (the renderer's CSS pixels).
    async fn set_web_viewer_bounds(&self, bounds: WebViewerBounds) -> ApiResult<()>;
    /// Hide the viewer's page while something of PlayOut's sits over the viewer (the native page would cover it).
    async fn set_web_viewer_visible(&self, visible: bool) -> ApiResult<()>;
    async fn open_path(&self, path: &str) -> ApiResult<()>;
    async fn show_item_in_folder(&self, path: &str) -> ApiResult<()>;
    /// Open each folder in File Explorer (the Library's folder button; at most 10): the ones that exist are opened, the
    /// rest are returned as missing. `recompilations`: the Recompilations folder too (Filters > Recompilations).
    async fn open_folders(
        &self,
        paths: &[String],
        options: Option<OpenFoldersOptions>,
    ) -> ApiResult<OpenFoldersResult>;
    /// Show the Windows touch keyboard (no-op where unavailable).
    async fn show_touch_keyboard(&self) -> ApiResult<()>;

    // --- app updates (ARCHITECTURE.md §4.9) --------------------------------------
    /// Where the update stands, so a reopened Settings tab can restore its progress bar.
    async fn get_update_status(&self) -> ApiResult<UpdateStatus>;
    /// Look for a newer GitHub release. Every step also arrives through 'update:status'.
    async fn check_for_updates(&self) -> ApiResult<UpdateStatus>;
    /// Download the release a check found; resolves when the download ended.
    async fn download_update(&self) -> ApiResult<UpdateStatus>;
    /// Close PlayOut, run the downloaded installer and reopen. Rejects while a game is running.
    async fn install_update(&self) -> ApiResult<UpdateStatus>;

    // --- PeerParty (LAN play, main/peerparty) ---------------------------------------
    /// Whether the game page offers PeerParty; may answer `checking` first, then 'peerparty:status'.
    async fn peer_party_status(&self, game_id: &str) -> ApiResult<PeerPartyStatus>;
    /// Start the game through PeerParty (downloads or updates PeerParty first; progress on 'peerparty:progress'): LAN
    /// play by default, or `{ mode: 'split', pads }` for split-screen on this PC with one player per controller.
    async fn play_with_peer_party(
        &self,
        game_id: &str,
        options: Option<PeerPartyPlayOptions>,
    ) -> ApiResult<LaunchResult>;
    /// Filters > L.A.N. Party: the games PeerParty is offered for. Folders never scanned are then checked in the
    /// background, one at a time ('peerparty:status' for each, 'peerparty:compatible' when all are done).
    async fn peer_party_compatible(&self) -> ApiResult<PeerPartyCompatible>;
    /// The game running through PeerParty now, or null.
    async fn peer_party_session(&self) -> ApiResult<Option<PeerPartySession>>;
    /// Offline Mode's PeerParty (Settings › Library): downloaded or not, a download running, the last failure.
    async fn peer_party_offline_status(&self) -> ApiResult<OfflineModeStatus>;
    /// Download Offline Mode's PeerParty now, or look for a newer nightly build (Settings › Library's Try again); every
    /// step also arrives through 'peerparty:offline'.
    async fn peer_party_offline_refresh(&self) -> ApiResult<OfflineModeStatus>;
    /// The overlay's PeerParty tab (shown instead of Friends while the game under the overlay runs through PeerParty):
    /// whether LAN play is on and how many players of the game PeerParty sees on the network. Read only while the tab is
    /// open.
    async fn peer_party_overlay(&self) -> ApiResult<PeerPartyOverlayStatus>;
    /// The PeerParty tab's "Invite everyone on the LAN": asks the PeerParty game to invite every player on the network.
    async fn peer_party_invite(&self) -> ApiResult<PeerPartyInviteResult>;

    // --- Convert (Settings › Convert: Game Format Converter, downloaded on first use) -----
    /// The converter (downloaded or not) and the current or last run.
    async fn get_convert_status(&self) -> ApiResult<ConvertStatus>;
    /// What a conversion direction needs that this PC lacks (keys, emulators), each with where it goes.
    async fn check_convert(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<ConvertMissing>>;
    /// Pick the files (or folders) to convert: the direction's format only, several at once.
    async fn choose_convert_paths(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<String>>;
    /// Start converting (progress on 'convert:progress'); rejects while one runs or when something blocks it.
    async fn start_convert(&self, request: ConvertRequest) -> ApiResult<ConvertStatus>;
    async fn stop_convert(&self) -> ApiResult<()>;
    /// Open the folder a missing key goes in (made when it is not there yet).
    async fn open_convert_place(&self, need: ConvertNeed) -> ApiResult<()>;

    // --- Recompilations (main/recomp; the UP button, the Recompilation page, Settings › Recompilations) ----
    /// The game's recompilations (null = none): versions, what is installed, updates, game files.
    async fn get_game_recomps(&self, game_id: &str) -> ApiResult<Option<GameRecomps>>;
    /// Use `recompId` for the game from now on (the UP button launches it).
    async fn set_preferred_recomp(&self, game_id: &str, recomp_id: &str) -> ApiResult<()>;
    /// Download and install a recompilation (progress on 'recomp:progress'); `tag` = a specific release.
    async fn install_recomp(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()>;
    /// Update one installed recompilation to its newest release.
    async fn update_recomp(&self, recomp_id: &str) -> ApiResult<()>;
    /// Switch an installed recompilation to another release of the same project (`tag`) through the install pipeline
    /// (saves, game files and the chosen program are kept as an update keeps them). A release older than the newest
    /// pins it there (pinnedTag: automatic updates and Update all skip it); the newest clears the pin. `tag` null =
    /// Back to latest: install the newest release and clear the pin.
    async fn set_recomp_version(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()>;
    /// Update every installed recompilation that has an update (one after another).
    async fn update_all_recomps(&self) -> ApiResult<()>;
    /// Check every installed recompilation for updates now.
    async fn check_recomp_updates(&self) -> ApiResult<IndexMap<String, String>>;
    async fn uninstall_recomp(&self, recomp_id: &str) -> ApiResult<()>;
    /// Start the game's recompilation (preferred unless `recompId`); may ask for game files or a save choice first.
    async fn launch_recomp(
        &self,
        game_id: &str,
        recomp_id: Option<&str>,
    ) -> ApiResult<RecompLaunchResult>;
    /// The project's releases (newest first) for the Updates list.
    async fn get_recomp_releases(&self, recomp_id: &str) -> ApiResult<Vec<RecompRelease>>;
    /// The project's README (Markdown), '' when it has none or GitHub cannot be reached.
    async fn get_recomp_readme(&self, recomp_id: &str) -> ApiResult<String>;
    /// Pick a file/folder for a game-file need (null path clears it); returns the entry's game-file state.
    async fn pick_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
    ) -> ApiResult<Vec<GameFileState>>;
    async fn set_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<GameFileState>>;
    /// The program the recompilation starts and the programs in its folder it could start instead.
    async fn list_recomp_executables(&self, recomp_id: &str) -> ApiResult<RecompExecutables>;
    /// Start `path` from now on (a `path` from listRecompExecutables: relative to the install folder, or a full path);
    /// null = Automatic (PlayOut's own pick). It must be an existing .exe file.
    async fn set_recomp_executable(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<RecompExecutables>;
    /// Choose the program in a file picker (.exe; it may be outside the install folder). Unchanged when cancelled.
    async fn pick_recomp_executable(&self, recomp_id: &str) -> ApiResult<RecompExecutables>;
    /// Settings › Recompilations.
    async fn get_recomp_settings(&self) -> ApiResult<RecompSettingsView>;
    /// Every recompilation in the catalogs, by game (Settings › Recompilations › Browse).
    async fn browse_recomps(&self) -> ApiResult<RecompBrowseView>;
    /// Favourite (or not) one recompilation in the browser; its own library card follows.
    async fn set_recomp_favorite(&self, recomp_id: &str, favorite: bool) -> ApiResult<()>;
    /// Add one recompilation to the library as its own card (not installed); the card's game id.
    async fn add_recomp_to_library(&self, recomp_id: &str) -> ApiResult<String>;
    /// The browser's Add → Check: whether a GitHub repository (a link or "owner/repo") can be added: public, not listed
    /// yet, with a release that has a Windows download. Nothing is downloaded or run.
    async fn check_recomp_repo(&self, url: &str) -> ApiResult<RecompRepoCheck>;
    /// Add a checked repository to the browser (shown at once as "Added by you"); then the owner publishes it to
    /// PlayOut's list, anyone else suggests it (Settings › Metadata › Cloud metadata's Suggest my edits). Returns its id
    /// and the key of the title it joined.
    async fn add_recomp(&self, input: RecompAddInput) -> ApiResult<AddRecompResult>;
    /// Take a recompilation added on this PC out of the browser (a waiting suggestion is not sent). `uninstall`: an
    /// installed one's folder goes to the Recycle Bin too; else it stays installed.
    async fn remove_added_recomp(&self, recomp_id: &str, uninstall: bool) -> ApiResult<()>;
    /// The clipboard's text (trimmed, at most 2 KB): the Add dialog's Paste.
    async fn read_recomp_clipboard(&self) -> ApiResult<String>;
    /// Settings › Recompilations › Import: the recompilations another launcher (Quiver Launcher, RecompLauncher, Decomp
    /// Buddy) installed in `paths` (absent: the folders the user picks; null = the picker was cancelled). Only those
    /// folders and their own app folders are read; nothing moves.
    async fn scan_recomp_import(
        &self,
        paths: Option<&[String]>,
    ) -> ApiResult<Option<RecompImportScan>>;
    /// Move each folder (from the last scan) into the Recompilations folder as that recompilation and record it as
    /// installed, one after another (progress on 'recomp:import-progress').
    async fn import_recomps(&self, items: &[RecompImportRequest]) -> ApiResult<RecompImportResult>;
    /// Stop the import: the folder being copied is put back, the rest are not started.
    async fn cancel_recomp_import(&self) -> ApiResult<()>;
    /// Fetch both catalogs again and re-match the library.
    async fn refresh_recomp_catalog(&self) -> ApiResult<RecompCatalogStatus>;
    async fn set_recomp_auto_update(&self, recomp_id: &str, on: bool) -> ApiResult<()>;
    /// Use these save folders (templates or real paths); null = detect them again.
    async fn set_recomp_save_paths(
        &self,
        recomp_id: &str,
        paths: Option<&[String]>,
    ) -> ApiResult<Vec<String>>;
    /// Add a save folder: `path` (a suggestion from findRecompSaveFolders), else one picked in a folder picker. Returns
    /// the save folders in use. Folders too broad to copy (AppData, Documents, the install folder...) are refused.
    async fn add_recomp_save_folder(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<String>>;
    /// The save folders, suggestions and where the copies live (the Recompilation page's Saves section).
    async fn get_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompSaves>;
    /// Look for the save folders in the usual places (Documents, Saved Games, AppData, the install folder): one found
    /// while none is known is used; otherwise what is found is offered as suggestions.
    async fn find_recomp_save_folders(&self, recomp_id: &str) -> ApiResult<RecompSaves>;
    /// Copy this recompilation's saves to and from the Emulation folder (on by default).
    async fn set_recomp_cloud(&self, recomp_id: &str, enabled: bool) -> ApiResult<()>;
    /// Bring this recompilation's saves and their copy in the Emulation folder in step now.
    async fn sync_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompCloudState>;
    /// Both sides changed: keep this PC's saves ('local') or the Emulation folder's copy ('cloud'); the other is backed up.
    async fn resolve_recomp_conflict(
        &self,
        recomp_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<RecompCloudState>;

    // --- PC Saves (a game the user added: its save folder copied to <Emulation>/PC Saves) ---
    /// The game's save copy; null for a game that is not one the user added (or a paired host's).
    async fn get_pc_saves(&self, game_id: &str) -> ApiResult<Option<PcSaveView>>;
    /// A folder's size before it is chosen as the game's save folder; rejects with the reason it is refused.
    async fn inspect_pc_save_folder(
        &self,
        game_id: &str,
        path: &str,
    ) -> ApiResult<PcSaveFolderCheck>;
    /// Choose the game's save folder (checked again, then copied when the game is not running); null clears it.
    async fn set_pc_save_folder(&self, game_id: &str, path: Option<&str>) -> ApiResult<PcSaveView>;
    /// Copy now (refused while the game runs).
    async fn sync_pc_saves(&self, game_id: &str) -> ApiResult<PcSaveView>;
    /// Both sides changed: keep this PC's saves ('local') or the Emulation folder's copy ('cloud').
    async fn resolve_pc_save_conflict(
        &self,
        game_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<PcSaveView>;
    /// The answer to "Use the copy from <PC>?".
    async fn answer_pc_save_copy(&self, game_id: &str, use_: bool) -> ApiResult<PcSaveView>;
    /// Open the install folder, the first save folder, or the folder holding the copies in the Emulation folder.
    async fn open_recomp_folder(&self, recomp_id: &str, which: RecompFolderKind) -> ApiResult<()>;
    /// The "Delete the original disc image?" questions waiting for an answer (also sent on 'recomp:image-offers'): asked
    /// when the player identified a recompilation's program, or after PlayOut's own pick started the game twice.
    async fn get_recomp_image_offers(&self) -> ApiResult<Vec<RecompImageOffer>>;
    /// Answer one: 'delete' moves the image (its whole file set) to the Recycle Bin and keeps the card, which then starts
    /// the recompilation; 'delete-folder' moves the unpacked game folder the question offers there, 'delete-both' both;
    /// 'keep' is remembered for everything it asked about (never asked again), and so is the item a delete left out.
    /// `ok` false: nothing more was deleted (`message` says why). Re-checked when answering.
    async fn answer_recomp_image_offer(
        &self,
        key: &str,
        answer: RecompImageOfferAnswer,
    ) -> ApiResult<RecompAnswerResult>;
    /// Ask about the game's disc image and/or the game folder PlayOut unpacked for its setup program again (the
    /// Recompilation page), even after Keep it; rejects when neither may go.
    async fn ask_recomp_image_delete(
        &self,
        game_id: &str,
        recomp_id: &str,
    ) -> ApiResult<RecompImageOffer>;
    /// Disc images (and unpacked game folders) a Delete answer moved aside while the recompilation is started to check
    /// it runs without them (also sent on 'recomp:held-images'); see RecompHeldImage.
    async fn get_recomp_held_images(&self) -> ApiResult<Vec<RecompHeldImage>>;
    /// Answer a held image's question: 'restore' puts every file back at its exact path (never over something there now)
    /// and makes the card an ordinary ROM card again (the image is then kept for that recompilation); 'delete' moves them
    /// to the Recycle Bin; 'retry' starts the test again. `ok` false: `message` says what stayed.
    async fn answer_recomp_held_image(
        &self,
        hold_id: &str,
        answer: RecompHeldAnswer,
    ) -> ApiResult<RecompAnswerResult>;

    // --- VR mods (main/vr-mods; Settings › VR and its browser) -------------------------------------
    /// The VR mod list, what is downloaded and the updates found.
    async fn get_vr_mods(&self) -> ApiResult<VrModsView>;
    /// A GitHub mod's releases (newest first); rejects when GitHub cannot be reached and nothing is cached.
    async fn get_vr_mod_releases(&self, mod_id: &str) -> ApiResult<Vec<VrModRelease>>;
    /// A GitHub mod's README (Markdown), '' when it has none or GitHub cannot be reached.
    async fn get_vr_mod_readme(&self, mod_id: &str) -> ApiResult<String>;
    /// Download a GitHub mod's release into its folder in the VR Mods folder (progress on 'vr-mods:progress'); `tag` = a
    /// specific release. Archives are unpacked; any other file is kept as it is. Nothing is ever run.
    async fn download_vr_mod(&self, mod_id: &str, tag: Option<&str>) -> ApiResult<()>;
    /// Download the newest release of a downloaded mod over it.
    async fn update_vr_mod(&self, mod_id: &str) -> ApiResult<()>;
    /// Check every downloaded mod for a newer release now: the newer tag by id.
    async fn check_vr_mod_updates(&self) -> ApiResult<IndexMap<String, String>>;
    /// Delete a downloaded mod's folder.
    async fn remove_vr_mod(&self, mod_id: &str) -> ApiResult<()>;
    /// Open a downloaded mod's folder, or the VR Mods folder (no id).
    async fn open_vr_mod_folder(&self, mod_id: Option<&str>) -> ApiResult<()>;

    // --- streaming (ARCHITECTURE.md §4.13) ---------------------------------------
    /// Both sides of Streaming: this PC as host (Sunshine, port forwarding, PIN, clients) and as client (hosts).
    async fn get_streaming_status(&self) -> ApiResult<StreamingStatus>;
    /// Host: show a new 4-digit PIN a client can pair with (valid a few minutes). Rejects while locked out.
    async fn start_streaming_pairing(&self) -> ApiResult<StreamingStatus>;
    /// Host: stop accepting the shown PIN.
    async fn cancel_streaming_pairing(&self) -> ApiResult<StreamingStatus>;
    /// Host: forget a paired client (it can no longer see or stream this PC's games).
    async fn remove_streaming_client(&self, client_id: &str) -> ApiResult<StreamingStatus>;
    /// Client: look for PlayOut hosts on the local network (a few seconds).
    async fn find_streaming_hosts(&self) -> ApiResult<Vec<DiscoveredHost>>;
    /// PlayOut's first start on this PC: the PlayOut hosts found on the network, to offer pairing with one ([] else).
    async fn first_start_hosts(&self) -> ApiResult<Vec<DiscoveredHost>>;
    /// The main window's page parking (main/window-park.ts). The page holds it while an editor or a progress dialog is
    /// open (true) and lets it go (false); no-op where there is no main window to park (Android, the mock).
    async fn set_park_hold(&self, hold: bool) -> ApiResult<()>;
    /// Where the user is (open pages, search), kept in memory while the page is parked.
    async fn set_park_resume_state(&self, state: ParkResumeState) -> ApiResult<()>;
    /// On load: where the user was before the page was parked; null when this load is not a return from parking.
    async fn take_park_resume_state(&self) -> ApiResult<Option<ParkResumeState>>;
    /// On load: the notices kept while the page was parked (taken once); the page gets events from now on.
    async fn take_parked_notices(&self) -> ApiResult<Vec<ParkedNotice>>;
    /// Client: pair with the host at `address` (IP or name, optional :port) using the PIN it shows.
    async fn pair_streaming_host(&self, address: &str, pin: &str) -> ApiResult<PairedHost>;
    /// Client: forget a paired host (also unpairs on the host when it can be reached).
    async fn remove_streaming_host(&self, host_id: &str) -> ApiResult<StreamingStatus>;
    /// A paired host's internet address or name (null forgets it); its games are fetched again from there.
    async fn set_streaming_host_address(
        &self,
        host_id: &str,
        address: Option<&str>,
    ) -> ApiResult<StreamingStatus>;
    /// Client: the paired hosts' games (host-only games and this PC's games a host also has).
    async fn get_remote_library(&self) -> ApiResult<ScreenRemoteLibrary>;
    /// Client: ask every paired host for its games again.
    async fn refresh_remote_library(&self) -> ApiResult<ScreenRemoteLibrary>;
    /// Client: stream a game from a host (progress on 'streaming:session'). `gameId` is a `remote:` id, or this PC's
    /// game id with `hostId` (a game both PCs have). Resolves once Moonlight started; rejects when it cannot start.
    async fn stream_game(&self, game_id: &str, host_id: Option<&str>) -> ApiResult<()>;
    /// Client: end the running stream (the game closes on the host).
    async fn stop_stream(&self) -> ApiResult<()>;
    /// Client: make a host-only game (`remote:` id) a favourite or not, on its host(s) (the favourites sync,
    /// Settings › Streaming). The remote library ('streaming:library') shows the change. Rejects while the sync is off
    /// here or when no host of the game takes it (unreachable, or an older PlayOut).
    async fn set_remote_favorite(&self, game_id: &str, favorite: bool) -> ApiResult<()>;
    /// Client: download a host-only ROM game into this PC's ROM folder (progress on 'streaming:download'). While another
    /// game downloads it waits in the install queue ('installs:queue') and starts in its turn.
    async fn download_remote_rom(&self, game_id: &str) -> ApiResult<()>;
    async fn cancel_remote_rom_download(&self, game_id: &str) -> ApiResult<()>;

    // --- home button and overlay (docs/home-overlay.md) -------------------------
    /// The home button: the controller reader, the pads, the Steam and Game Bar overrides, clashes.
    async fn get_home_button_status(&self) -> ApiResult<HomeButtonStatus>;
    /// Record a new combo: the buttons held arrive on 'home:capture' until every button is released (done). While it
    /// records, the home button does not open the overlay. Resolves at once.
    async fn start_combo_capture(&self) -> ApiResult<()>;
    async fn stop_combo_capture(&self) -> ApiResult<()>;
    /// Open the overlay (as the home button would); close it.
    async fn open_overlay(&self) -> ApiResult<()>;
    async fn close_overlay(&self) -> ApiResult<()>;
    async fn get_overlay_state(&self) -> ApiResult<OverlayState>;
    /// Bring PlayOut's own window back (closing the overlay).
    async fn show_play_out(&self) -> ApiResult<()>;
    /// End the running game (closing the overlay).
    async fn quit_running_game(&self) -> ApiResult<bool>;

    // --- performance (the overlay's Power section) ------------------------------
    async fn get_performance_status(&self) -> ApiResult<PerformanceStatus>;
    /// Switch to a profile now ('none': back to how Windows was before PlayOut changed it; 'dynamic': Dynamic TDP, with
    /// the power helper). `forGame`: also keep it as that game's own profile (null clears the game's profile).
    /// `options.targetFps`: Dynamic TDP's frame rate (kept as the game's own with `forGame`).
    async fn apply_power_profile(
        &self,
        profile: ApplyPowerProfileChoice,
        for_game: Option<Option<&str>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> ApiResult<PerformanceStatus>;
    /// Install the elevated power helper for watts (one Windows administrator prompt).
    async fn install_power_helper(&self) -> ApiResult<PerformanceStatus>;
    async fn remove_power_helper(&self) -> ApiResult<PerformanceStatus>;
    /// "Free up memory while PlayOut is running" (shared/memory.ts): the setting, the helper's part, the last pass.
    async fn get_memory_status(&self) -> ApiResult<MemoryStatus>;
    /// Wake with the Xbox button (Settings › System): the Xbox devices that can wake the PC, read now.
    async fn get_controller_wake_status(&self) -> ApiResult<ControllerWakeStatus>;
    /// Run a memory cleanup pass now, with every exclusion of an automatic one (also with the setting off). Resolves
    /// with the status once the pass has ended (`last.error` says when it did nothing); rejects while PlayOut is not
    /// ready for one.
    async fn free_memory_now(&self) -> ApiResult<MemoryStatus>;

    // --- display -------------------------------------------------------------------
    /// The overlay's monitor: its current mode and the modes it supports.
    async fn get_display_status(&self) -> ApiResult<Option<DisplayStatus>>;
    async fn set_display_mode(&self, mode: DisplayMode) -> ApiResult<Option<DisplayStatus>>;

    // --- overlay extras (shared/overlay-extras.ts) ---------------------------------
    /// The extra tiles' state: frame limit, sync, performance overlay, Auto HDR, CPU boost, RTSS.
    async fn get_overlay_extras(&self) -> ApiResult<OverlayExtrasStatus>;
    /// The header chips' live fps and watts (the overlay polls it about once a second while open).
    async fn get_live_stats(&self) -> ApiResult<LiveStats>;
    /// Limit the running game's frame rate (0 = unlimited: RTSS's per-game profile is put back as it was) and remember
    /// it for that game. Rejects when the limit cannot be applied (status.frameLimit.reason says why).
    async fn set_frame_limit(&self, fps: u32) -> ApiResult<OverlayExtrasStatus>;
    /// The frame limit follows the display's refresh rate (settings.performance.syncFpsToRefresh).
    async fn set_frame_limit_sync(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus>;
    /// The performance overlay's level (settings.performance.perfOverlay); 0 turns it off.
    async fn set_perf_overlay_level(
        &self,
        level: PerfOverlayLevel,
    ) -> ApiResult<OverlayExtrasStatus>;
    /// Windows' global Auto HDR switch (games started afterwards).
    async fn set_auto_hdr(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus>;
    /// CPU boost of the profile in effect (Custom's own setting, or a preset's override).
    async fn set_cpu_boost(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus>;
    /// The Intel graphics driver settings the overlay offers (Endurance Gaming); empty features when absent.
    async fn get_intel_graphics(&self) -> ApiResult<IntelGraphicsStatus>;
    /// Endurance Gaming (global, every game): one of status.enduranceGaming.options[].key ('off', 'auto:balanced', ...).
    /// Answers with the value read back from the driver; rejects a key the driver does not list.
    async fn set_endurance_gaming(&self, value: &str) -> ApiResult<IntelGraphicsStatus>;

    // --- media and music ----------------------------------------------------------------
    /// What Windows is playing now (any app), or null.
    async fn get_media_session(&self) -> ApiResult<Option<MediaSession>>;
    async fn media_control(&self, action: MediaAction) -> ApiResult<Option<MediaSession>>;
    /// The music folder's tracks (`playout-music://track/<path>` plays one).
    async fn get_music_library(&self) -> ApiResult<MusicLibrary>;
    /// Pick the music folder (a folder dialog); null when cancelled.
    async fn choose_music_folder(&self) -> ApiResult<Option<String>>;

    // --- friends (shared/friends.ts) ----------------------------------------------------
    /// The overlay's Friends tab: the user's Steam friends and what they play (Steam Web API key + SteamID64 of
    /// Settings › Metadata). An answer under 30 s old is served again unless `refresh`. Never rejects: `error` says why
    /// the list could not be read.
    async fn get_steam_friends(
        &self,
        options: Option<GetSteamFriendsOptions>,
    ) -> ApiResult<SteamFriendsStatus>;
    /// Close the overlay and open Steam's chat with that friend (steam://friends/message/<SteamID64>).
    async fn message_steam_friend(&self, steam_id: &str) -> ApiResult<()>;

    // --- events ----------------------------------------------------------------
    /// Subscribe to main-process events; returns an unsubscribe function. The listener gets every event: match on
    /// the [`PlayOutEvent`], or use [`on_event`] for one event name (the original `on(event, listener)`).
    fn on(&self, listener: EventListener) -> Unsubscribe;
}

/// Names of every invokable method (everything except `on`), as the original spells them. They named the IPC
/// channels; here they are what logs and the method registry go by.
pub const API_METHODS: [&str; 227] = [
    "getLibrary",
    "getGame",
    "getGameDetails",
    "updateGame",
    "getMetadataLayers",
    "setMetadataEdit",
    "clearMetadataEdit",
    "getMetadataCloudStatus",
    "setMetadataCloudConfig",
    "checkMetadataCloudToken",
    "syncMetadataCloud",
    "listMetadataSuggestions",
    "resolveMetadataSuggestion",
    "shareMetadataRelayUrl",
    "removeGame",
    "getLocalDeletePlan",
    "deleteGameLocally",
    "updatePs3Game",
    "getSessions",
    "getSources",
    "scanSources",
    "generateFolders",
    "planEmulationMove",
    "startEmulationMove",
    "cancelEmulationMove",
    "getEmulationFolderOffer",
    "answerEmulationFolderOffer",
    "addManualGame",
    "addGamesFromFolder",
    "getAccounts",
    "signIn",
    "signOut",
    "importOwned",
    "installGame",
    "steamDlc",
    "setSteamDlc",
    "openSteamDlcPage",
    "upgradeStatus",
    "runUpgrade",
    "cancelUpgrade",
    "getStorageDrives",
    "cancelInstallTracking",
    "getInstalls",
    "getInstallQueue",
    "removeFromInstallQueue",
    "moveInInstallQueue",
    "pauseInstall",
    "resumeInstall",
    "getSystems",
    "getEmulators",
    "setEmulatorPath",
    "getEmulatorSetup",
    "setupEmulators",
    "updateEmulators",
    "importEsde",
    "launchGame",
    "setLaunchDefault",
    "findLaunchPrograms",
    "getRunningGame",
    "refreshMetadata",
    "searchMetadata",
    "applyMetadata",
    "getAchievements",
    "getSteamScreenshots",
    "refreshInstallSize",
    "refreshLivePlayers",
    "refreshActivePlayers",
    "refreshHltbTimes",
    "stopHltbTimes",
    "setCustomMedia",
    "getSettings",
    "updateSettings",
    "testCredentials",
    "getIgdbLoginStatus",
    "getRetroAchievementsStatus",
    "syncRetroAchievements",
    "chooseFolder",
    "chooseFile",
    "getSystemStatus",
    "setVolume",
    "setMuted",
    "setBrightness",
    "setPowerMode",
    "powerAction",
    "openWindowsSettings",
    "getPerfSample",
    "getAppInfo",
    "setFullscreen",
    "isFullscreen",
    "openExternal",
    "openWebViewer",
    "closeWebViewer",
    "steamWorkshopCheck",
    "webViewerAction",
    "scrollWebViewer",
    "setWebViewerBounds",
    "setWebViewerVisible",
    "openPath",
    "showItemInFolder",
    "openFolders",
    "showTouchKeyboard",
    "getUpdateStatus",
    "peerPartyStatus",
    "playWithPeerParty",
    "peerPartyCompatible",
    "peerPartySession",
    "peerPartyOfflineStatus",
    "peerPartyOfflineRefresh",
    "peerPartyOverlay",
    "peerPartyInvite",
    "getConvertStatus",
    "checkConvert",
    "chooseConvertPaths",
    "startConvert",
    "stopConvert",
    "openConvertPlace",
    "getGameRecomps",
    "setPreferredRecomp",
    "installRecomp",
    "updateRecomp",
    "setRecompVersion",
    "updateAllRecomps",
    "checkRecompUpdates",
    "uninstallRecomp",
    "launchRecomp",
    "getRecompReleases",
    "getRecompReadme",
    "pickRecompGameFile",
    "setRecompGameFile",
    "listRecompExecutables",
    "setRecompExecutable",
    "pickRecompExecutable",
    "getRecompSettings",
    "browseRecomps",
    "setRecompFavorite",
    "addRecompToLibrary",
    "checkRecompRepo",
    "addRecomp",
    "removeAddedRecomp",
    "readRecompClipboard",
    "scanRecompImport",
    "importRecomps",
    "cancelRecompImport",
    "refreshRecompCatalog",
    "setRecompAutoUpdate",
    "setRecompSavePaths",
    "addRecompSaveFolder",
    "getRecompSaves",
    "findRecompSaveFolders",
    "setRecompCloud",
    "syncRecompSaves",
    "resolveRecompConflict",
    "openRecompFolder",
    "getPcSaves",
    "inspectPcSaveFolder",
    "setPcSaveFolder",
    "syncPcSaves",
    "resolvePcSaveConflict",
    "answerPcSaveCopy",
    "getRecompImageOffers",
    "answerRecompImageOffer",
    "askRecompImageDelete",
    "getRecompHeldImages",
    "answerRecompHeldImage",
    "getVrMods",
    "getVrModReleases",
    "getVrModReadme",
    "downloadVrMod",
    "updateVrMod",
    "checkVrModUpdates",
    "removeVrMod",
    "openVrModFolder",
    "getStreamingStatus",
    "startStreamingPairing",
    "cancelStreamingPairing",
    "removeStreamingClient",
    "findStreamingHosts",
    "firstStartHosts",
    "setParkHold",
    "setParkResumeState",
    "takeParkResumeState",
    "takeParkedNotices",
    "pairStreamingHost",
    "removeStreamingHost",
    "setStreamingHostAddress",
    "getRemoteLibrary",
    "refreshRemoteLibrary",
    "streamGame",
    "stopStream",
    "setRemoteFavorite",
    "downloadRemoteRom",
    "cancelRemoteRomDownload",
    "checkForUpdates",
    "downloadUpdate",
    "installUpdate",
    "getHomeButtonStatus",
    "startComboCapture",
    "stopComboCapture",
    "openOverlay",
    "closeOverlay",
    "getOverlayState",
    "showPlayOut",
    "quitRunningGame",
    "getPerformanceStatus",
    "applyPowerProfile",
    "installPowerHelper",
    "removePowerHelper",
    "getMemoryStatus",
    "getControllerWakeStatus",
    "freeMemoryNow",
    "getDisplayStatus",
    "setDisplayMode",
    "getOverlayExtras",
    "getLiveStats",
    "setFrameLimit",
    "setFrameLimitSync",
    "setPerfOverlayLevel",
    "setAutoHdr",
    "setCpuBoost",
    "getIntelGraphics",
    "setEnduranceGaming",
    "getMediaSession",
    "mediaControl",
    "getMusicLibrary",
    "chooseMusicFolder",
    "getSteamFriends",
    "messageSteamFriend",
];

/// One invokable method of [`PlayOutApi`] (a name of [`API_METHODS`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ApiMethod {
    GetLibrary,
    GetGame,
    GetGameDetails,
    UpdateGame,
    GetMetadataLayers,
    SetMetadataEdit,
    ClearMetadataEdit,
    GetMetadataCloudStatus,
    SetMetadataCloudConfig,
    CheckMetadataCloudToken,
    SyncMetadataCloud,
    ListMetadataSuggestions,
    ResolveMetadataSuggestion,
    ShareMetadataRelayUrl,
    RemoveGame,
    GetLocalDeletePlan,
    DeleteGameLocally,
    UpdatePs3Game,
    GetSessions,
    GetSources,
    ScanSources,
    GenerateFolders,
    PlanEmulationMove,
    StartEmulationMove,
    CancelEmulationMove,
    GetEmulationFolderOffer,
    AnswerEmulationFolderOffer,
    AddManualGame,
    AddGamesFromFolder,
    GetAccounts,
    SignIn,
    SignOut,
    ImportOwned,
    InstallGame,
    SteamDlc,
    SetSteamDlc,
    OpenSteamDlcPage,
    UpgradeStatus,
    RunUpgrade,
    CancelUpgrade,
    GetStorageDrives,
    CancelInstallTracking,
    GetInstalls,
    GetInstallQueue,
    RemoveFromInstallQueue,
    MoveInInstallQueue,
    PauseInstall,
    ResumeInstall,
    GetSystems,
    GetEmulators,
    SetEmulatorPath,
    GetEmulatorSetup,
    SetupEmulators,
    UpdateEmulators,
    ImportEsde,
    LaunchGame,
    SetLaunchDefault,
    FindLaunchPrograms,
    GetRunningGame,
    RefreshMetadata,
    SearchMetadata,
    ApplyMetadata,
    GetAchievements,
    GetSteamScreenshots,
    RefreshInstallSize,
    RefreshLivePlayers,
    RefreshActivePlayers,
    RefreshHltbTimes,
    StopHltbTimes,
    SetCustomMedia,
    GetSettings,
    UpdateSettings,
    TestCredentials,
    GetIgdbLoginStatus,
    GetRetroAchievementsStatus,
    SyncRetroAchievements,
    ChooseFolder,
    ChooseFile,
    GetSystemStatus,
    SetVolume,
    SetMuted,
    SetBrightness,
    SetPowerMode,
    PowerAction,
    OpenWindowsSettings,
    GetPerfSample,
    GetAppInfo,
    SetFullscreen,
    IsFullscreen,
    OpenExternal,
    OpenWebViewer,
    CloseWebViewer,
    SteamWorkshopCheck,
    WebViewerAction,
    ScrollWebViewer,
    SetWebViewerBounds,
    SetWebViewerVisible,
    OpenPath,
    ShowItemInFolder,
    OpenFolders,
    ShowTouchKeyboard,
    GetUpdateStatus,
    PeerPartyStatus,
    PlayWithPeerParty,
    PeerPartyCompatible,
    PeerPartySession,
    PeerPartyOfflineStatus,
    PeerPartyOfflineRefresh,
    PeerPartyOverlay,
    PeerPartyInvite,
    GetConvertStatus,
    CheckConvert,
    ChooseConvertPaths,
    StartConvert,
    StopConvert,
    OpenConvertPlace,
    GetGameRecomps,
    SetPreferredRecomp,
    InstallRecomp,
    UpdateRecomp,
    SetRecompVersion,
    UpdateAllRecomps,
    CheckRecompUpdates,
    UninstallRecomp,
    LaunchRecomp,
    GetRecompReleases,
    GetRecompReadme,
    PickRecompGameFile,
    SetRecompGameFile,
    ListRecompExecutables,
    SetRecompExecutable,
    PickRecompExecutable,
    GetRecompSettings,
    BrowseRecomps,
    SetRecompFavorite,
    AddRecompToLibrary,
    CheckRecompRepo,
    AddRecomp,
    RemoveAddedRecomp,
    ReadRecompClipboard,
    ScanRecompImport,
    ImportRecomps,
    CancelRecompImport,
    RefreshRecompCatalog,
    SetRecompAutoUpdate,
    SetRecompSavePaths,
    AddRecompSaveFolder,
    GetRecompSaves,
    FindRecompSaveFolders,
    SetRecompCloud,
    SyncRecompSaves,
    ResolveRecompConflict,
    OpenRecompFolder,
    GetPcSaves,
    InspectPcSaveFolder,
    SetPcSaveFolder,
    SyncPcSaves,
    ResolvePcSaveConflict,
    AnswerPcSaveCopy,
    GetRecompImageOffers,
    AnswerRecompImageOffer,
    AskRecompImageDelete,
    GetRecompHeldImages,
    AnswerRecompHeldImage,
    GetVrMods,
    GetVrModReleases,
    GetVrModReadme,
    DownloadVrMod,
    UpdateVrMod,
    CheckVrModUpdates,
    RemoveVrMod,
    OpenVrModFolder,
    GetStreamingStatus,
    StartStreamingPairing,
    CancelStreamingPairing,
    RemoveStreamingClient,
    FindStreamingHosts,
    FirstStartHosts,
    SetParkHold,
    SetParkResumeState,
    TakeParkResumeState,
    TakeParkedNotices,
    PairStreamingHost,
    RemoveStreamingHost,
    SetStreamingHostAddress,
    GetRemoteLibrary,
    RefreshRemoteLibrary,
    StreamGame,
    StopStream,
    SetRemoteFavorite,
    DownloadRemoteRom,
    CancelRemoteRomDownload,
    CheckForUpdates,
    DownloadUpdate,
    InstallUpdate,
    GetHomeButtonStatus,
    StartComboCapture,
    StopComboCapture,
    OpenOverlay,
    CloseOverlay,
    GetOverlayState,
    ShowPlayOut,
    QuitRunningGame,
    GetPerformanceStatus,
    ApplyPowerProfile,
    InstallPowerHelper,
    RemovePowerHelper,
    GetMemoryStatus,
    GetControllerWakeStatus,
    FreeMemoryNow,
    GetDisplayStatus,
    SetDisplayMode,
    GetOverlayExtras,
    GetLiveStats,
    SetFrameLimit,
    SetFrameLimitSync,
    SetPerfOverlayLevel,
    SetAutoHdr,
    SetCpuBoost,
    GetIntelGraphics,
    SetEnduranceGaming,
    GetMediaSession,
    MediaControl,
    GetMusicLibrary,
    ChooseMusicFolder,
    GetSteamFriends,
    MessageSteamFriend,
}

impl ApiMethod {
    /// Every method, in [`API_METHODS`] order.
    pub const ALL: [ApiMethod; 227] = [
        ApiMethod::GetLibrary,
        ApiMethod::GetGame,
        ApiMethod::GetGameDetails,
        ApiMethod::UpdateGame,
        ApiMethod::GetMetadataLayers,
        ApiMethod::SetMetadataEdit,
        ApiMethod::ClearMetadataEdit,
        ApiMethod::GetMetadataCloudStatus,
        ApiMethod::SetMetadataCloudConfig,
        ApiMethod::CheckMetadataCloudToken,
        ApiMethod::SyncMetadataCloud,
        ApiMethod::ListMetadataSuggestions,
        ApiMethod::ResolveMetadataSuggestion,
        ApiMethod::ShareMetadataRelayUrl,
        ApiMethod::RemoveGame,
        ApiMethod::GetLocalDeletePlan,
        ApiMethod::DeleteGameLocally,
        ApiMethod::UpdatePs3Game,
        ApiMethod::GetSessions,
        ApiMethod::GetSources,
        ApiMethod::ScanSources,
        ApiMethod::GenerateFolders,
        ApiMethod::PlanEmulationMove,
        ApiMethod::StartEmulationMove,
        ApiMethod::CancelEmulationMove,
        ApiMethod::GetEmulationFolderOffer,
        ApiMethod::AnswerEmulationFolderOffer,
        ApiMethod::AddManualGame,
        ApiMethod::AddGamesFromFolder,
        ApiMethod::GetAccounts,
        ApiMethod::SignIn,
        ApiMethod::SignOut,
        ApiMethod::ImportOwned,
        ApiMethod::InstallGame,
        ApiMethod::SteamDlc,
        ApiMethod::SetSteamDlc,
        ApiMethod::OpenSteamDlcPage,
        ApiMethod::UpgradeStatus,
        ApiMethod::RunUpgrade,
        ApiMethod::CancelUpgrade,
        ApiMethod::GetStorageDrives,
        ApiMethod::CancelInstallTracking,
        ApiMethod::GetInstalls,
        ApiMethod::GetInstallQueue,
        ApiMethod::RemoveFromInstallQueue,
        ApiMethod::MoveInInstallQueue,
        ApiMethod::PauseInstall,
        ApiMethod::ResumeInstall,
        ApiMethod::GetSystems,
        ApiMethod::GetEmulators,
        ApiMethod::SetEmulatorPath,
        ApiMethod::GetEmulatorSetup,
        ApiMethod::SetupEmulators,
        ApiMethod::UpdateEmulators,
        ApiMethod::ImportEsde,
        ApiMethod::LaunchGame,
        ApiMethod::SetLaunchDefault,
        ApiMethod::FindLaunchPrograms,
        ApiMethod::GetRunningGame,
        ApiMethod::RefreshMetadata,
        ApiMethod::SearchMetadata,
        ApiMethod::ApplyMetadata,
        ApiMethod::GetAchievements,
        ApiMethod::GetSteamScreenshots,
        ApiMethod::RefreshInstallSize,
        ApiMethod::RefreshLivePlayers,
        ApiMethod::RefreshActivePlayers,
        ApiMethod::RefreshHltbTimes,
        ApiMethod::StopHltbTimes,
        ApiMethod::SetCustomMedia,
        ApiMethod::GetSettings,
        ApiMethod::UpdateSettings,
        ApiMethod::TestCredentials,
        ApiMethod::GetIgdbLoginStatus,
        ApiMethod::GetRetroAchievementsStatus,
        ApiMethod::SyncRetroAchievements,
        ApiMethod::ChooseFolder,
        ApiMethod::ChooseFile,
        ApiMethod::GetSystemStatus,
        ApiMethod::SetVolume,
        ApiMethod::SetMuted,
        ApiMethod::SetBrightness,
        ApiMethod::SetPowerMode,
        ApiMethod::PowerAction,
        ApiMethod::OpenWindowsSettings,
        ApiMethod::GetPerfSample,
        ApiMethod::GetAppInfo,
        ApiMethod::SetFullscreen,
        ApiMethod::IsFullscreen,
        ApiMethod::OpenExternal,
        ApiMethod::OpenWebViewer,
        ApiMethod::CloseWebViewer,
        ApiMethod::SteamWorkshopCheck,
        ApiMethod::WebViewerAction,
        ApiMethod::ScrollWebViewer,
        ApiMethod::SetWebViewerBounds,
        ApiMethod::SetWebViewerVisible,
        ApiMethod::OpenPath,
        ApiMethod::ShowItemInFolder,
        ApiMethod::OpenFolders,
        ApiMethod::ShowTouchKeyboard,
        ApiMethod::GetUpdateStatus,
        ApiMethod::PeerPartyStatus,
        ApiMethod::PlayWithPeerParty,
        ApiMethod::PeerPartyCompatible,
        ApiMethod::PeerPartySession,
        ApiMethod::PeerPartyOfflineStatus,
        ApiMethod::PeerPartyOfflineRefresh,
        ApiMethod::PeerPartyOverlay,
        ApiMethod::PeerPartyInvite,
        ApiMethod::GetConvertStatus,
        ApiMethod::CheckConvert,
        ApiMethod::ChooseConvertPaths,
        ApiMethod::StartConvert,
        ApiMethod::StopConvert,
        ApiMethod::OpenConvertPlace,
        ApiMethod::GetGameRecomps,
        ApiMethod::SetPreferredRecomp,
        ApiMethod::InstallRecomp,
        ApiMethod::UpdateRecomp,
        ApiMethod::SetRecompVersion,
        ApiMethod::UpdateAllRecomps,
        ApiMethod::CheckRecompUpdates,
        ApiMethod::UninstallRecomp,
        ApiMethod::LaunchRecomp,
        ApiMethod::GetRecompReleases,
        ApiMethod::GetRecompReadme,
        ApiMethod::PickRecompGameFile,
        ApiMethod::SetRecompGameFile,
        ApiMethod::ListRecompExecutables,
        ApiMethod::SetRecompExecutable,
        ApiMethod::PickRecompExecutable,
        ApiMethod::GetRecompSettings,
        ApiMethod::BrowseRecomps,
        ApiMethod::SetRecompFavorite,
        ApiMethod::AddRecompToLibrary,
        ApiMethod::CheckRecompRepo,
        ApiMethod::AddRecomp,
        ApiMethod::RemoveAddedRecomp,
        ApiMethod::ReadRecompClipboard,
        ApiMethod::ScanRecompImport,
        ApiMethod::ImportRecomps,
        ApiMethod::CancelRecompImport,
        ApiMethod::RefreshRecompCatalog,
        ApiMethod::SetRecompAutoUpdate,
        ApiMethod::SetRecompSavePaths,
        ApiMethod::AddRecompSaveFolder,
        ApiMethod::GetRecompSaves,
        ApiMethod::FindRecompSaveFolders,
        ApiMethod::SetRecompCloud,
        ApiMethod::SyncRecompSaves,
        ApiMethod::ResolveRecompConflict,
        ApiMethod::OpenRecompFolder,
        ApiMethod::GetPcSaves,
        ApiMethod::InspectPcSaveFolder,
        ApiMethod::SetPcSaveFolder,
        ApiMethod::SyncPcSaves,
        ApiMethod::ResolvePcSaveConflict,
        ApiMethod::AnswerPcSaveCopy,
        ApiMethod::GetRecompImageOffers,
        ApiMethod::AnswerRecompImageOffer,
        ApiMethod::AskRecompImageDelete,
        ApiMethod::GetRecompHeldImages,
        ApiMethod::AnswerRecompHeldImage,
        ApiMethod::GetVrMods,
        ApiMethod::GetVrModReleases,
        ApiMethod::GetVrModReadme,
        ApiMethod::DownloadVrMod,
        ApiMethod::UpdateVrMod,
        ApiMethod::CheckVrModUpdates,
        ApiMethod::RemoveVrMod,
        ApiMethod::OpenVrModFolder,
        ApiMethod::GetStreamingStatus,
        ApiMethod::StartStreamingPairing,
        ApiMethod::CancelStreamingPairing,
        ApiMethod::RemoveStreamingClient,
        ApiMethod::FindStreamingHosts,
        ApiMethod::FirstStartHosts,
        ApiMethod::SetParkHold,
        ApiMethod::SetParkResumeState,
        ApiMethod::TakeParkResumeState,
        ApiMethod::TakeParkedNotices,
        ApiMethod::PairStreamingHost,
        ApiMethod::RemoveStreamingHost,
        ApiMethod::SetStreamingHostAddress,
        ApiMethod::GetRemoteLibrary,
        ApiMethod::RefreshRemoteLibrary,
        ApiMethod::StreamGame,
        ApiMethod::StopStream,
        ApiMethod::SetRemoteFavorite,
        ApiMethod::DownloadRemoteRom,
        ApiMethod::CancelRemoteRomDownload,
        ApiMethod::CheckForUpdates,
        ApiMethod::DownloadUpdate,
        ApiMethod::InstallUpdate,
        ApiMethod::GetHomeButtonStatus,
        ApiMethod::StartComboCapture,
        ApiMethod::StopComboCapture,
        ApiMethod::OpenOverlay,
        ApiMethod::CloseOverlay,
        ApiMethod::GetOverlayState,
        ApiMethod::ShowPlayOut,
        ApiMethod::QuitRunningGame,
        ApiMethod::GetPerformanceStatus,
        ApiMethod::ApplyPowerProfile,
        ApiMethod::InstallPowerHelper,
        ApiMethod::RemovePowerHelper,
        ApiMethod::GetMemoryStatus,
        ApiMethod::GetControllerWakeStatus,
        ApiMethod::FreeMemoryNow,
        ApiMethod::GetDisplayStatus,
        ApiMethod::SetDisplayMode,
        ApiMethod::GetOverlayExtras,
        ApiMethod::GetLiveStats,
        ApiMethod::SetFrameLimit,
        ApiMethod::SetFrameLimitSync,
        ApiMethod::SetPerfOverlayLevel,
        ApiMethod::SetAutoHdr,
        ApiMethod::SetCpuBoost,
        ApiMethod::GetIntelGraphics,
        ApiMethod::SetEnduranceGaming,
        ApiMethod::GetMediaSession,
        ApiMethod::MediaControl,
        ApiMethod::GetMusicLibrary,
        ApiMethod::ChooseMusicFolder,
        ApiMethod::GetSteamFriends,
        ApiMethod::MessageSteamFriend,
    ];

    /// The original (camelCase) method name.
    pub fn as_str(&self) -> &'static str {
        API_METHODS[*self as usize]
    }

    /// The trait method's name (`getGameDetails` -> `get_game_details`).
    pub fn rust_name(&self) -> String {
        snake_case(self.as_str())
    }
}

impl fmt::Display for ApiMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApiMethod {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        API_METHODS
            .iter()
            .position(|name| *name == value)
            .map(|index| ApiMethod::ALL[index])
            .ok_or_else(|| anyhow::anyhow!("unknown ApiMethod: {value}"))
    }
}

impl Serialize for ApiMethod {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ApiMethod {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// `getGameDetails` -> `get_game_details`, `updatePs3Game` -> `update_ps3_game` (a digit stays with its word).
fn snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 8);
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            if !out.is_empty() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

pub const IPC_PREFIX: &str = "playout:";
pub const IPC_EVENT_CHANNEL: &str = "playout:event";

pub fn ipc_channel(method: ApiMethod) -> String {
    format!("{IPC_PREFIX}{}", method.as_str())
}

// PORT-NOTE: the original's `MissingApiMethod` type failed the typecheck when a PlayOutApi member was left out of
// API_METHODS. Rust cannot list a trait's methods in the type system, so the same check is a test: it reads this
// file's own text and compares the trait's `async fn`s with API_METHODS, both ways.
#[cfg(test)]
mod tests {
    use super::*;

    fn trait_methods() -> Vec<String> {
        let source = include_str!("api.rs");
        let start = source
            .find("pub trait PlayOutApi")
            .expect("the trait is in this file");
        let end = start
            + source[start..]
                .find("\n}\n")
                .expect("the trait ends in this file");
        let pattern = regex::Regex::new(r"(?m)^\s*async fn ([a-z0-9_]+)\(").unwrap();
        pattern
            .captures_iter(&source[start..end])
            .map(|c| c[1].to_string())
            .collect()
    }

    #[test]
    fn every_api_member_except_on_is_listed_in_api_methods() {
        let in_trait = trait_methods();
        assert!(in_trait.len() > 200);
        let listed: Vec<String> = ApiMethod::ALL.iter().map(|m| m.rust_name()).collect();
        let missing: Vec<&String> = in_trait.iter().filter(|m| !listed.contains(m)).collect();
        let unknown: Vec<&String> = listed.iter().filter(|m| !in_trait.contains(m)).collect();
        assert!(missing.is_empty(), "not in API_METHODS: {missing:?}");
        assert!(unknown.is_empty(), "not in PlayOutApi: {unknown:?}");
        assert_eq!(in_trait.len(), listed.len());
    }

    #[test]
    fn api_methods_are_listed_once_and_round_trip() {
        assert_eq!(API_METHODS.len(), ApiMethod::ALL.len());
        for (index, method) in ApiMethod::ALL.iter().enumerate() {
            assert_eq!(*method as usize, index);
            assert_eq!(method.as_str(), API_METHODS[index]);
            assert_eq!(method.as_str().parse::<ApiMethod>().unwrap(), *method);
            assert_eq!(
                API_METHODS
                    .iter()
                    .filter(|n| **n == method.as_str())
                    .count(),
                1
            );
        }
        assert!("on".parse::<ApiMethod>().is_err());
        assert_eq!(ipc_channel(ApiMethod::GetLibrary), "playout:getLibrary");
        assert_eq!(ApiMethod::UpdatePs3Game.rust_name(), "update_ps3_game");
    }

    #[test]
    fn api_error_keeps_the_message() {
        let err: ApiError = anyhow::anyhow!("Steam is not installed.").into();
        assert_eq!(err.message(), "Steam is not installed.");
        assert_eq!(err.to_string(), "Steam is not installed.");
        let back: anyhow::Error = err.into();
        assert_eq!(back.to_string(), "Steam is not installed.");
    }

    #[test]
    fn inline_unions_keep_the_original_strings() {
        assert_eq!(
            serde_json::to_string(&RecompImageOfferAnswer::DeleteFolder).unwrap(),
            "\"delete-folder\""
        );
        assert_eq!(
            serde_json::from_str::<SaveConflictKeep>("\"fresh\"").unwrap(),
            SaveConflictKeep::Fresh
        );
        assert!(serde_json::from_str::<GenerateFoldersKind>("\"bios\"").is_err());
        assert_eq!(CustomMediaKind::ALL.len(), 4);
    }
}
