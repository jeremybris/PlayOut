//! Streaming (ARCHITECTURE.md §4.13): the one service that ties the streaming modules together. As a host it runs
//! PlayOut's HTTPS host service, the LAN discovery answer, the named pipe Sunshine's app talks to, the router's port
//! forwarding and Sunshine itself, all switched by Settings > Streaming. As a client it keeps the paired hosts, their
//! games (folded into this PC's library by remote_library.rs), Moonlight streams and ROM downloads. Status and the
//! remote library reach the renderer through the four `streaming:*` events.
//!
//! PORT-NOTE: the original is one closure of 4600 lines; here its parts are the submodules of this one, over the
//! shared [`Inner`]. What JavaScript's single thread kept together (everything between two awaits) is done under the
//! state's lock, which is never held while something outside this service is called.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, OnceLock, Weak};
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::DateTime;
use futures::future::{join_all, BoxFuture, Shared};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use indexmap::{IndexMap, IndexSet};
use parking_lot::{Mutex, MutexGuard, ReentrantMutex};
use playout_shared::api::Unsubscribe;
use playout_shared::library_game::screen_remote_library;
use playout_shared::metadata_edit::{effective_game, MetadataEdit};
use playout_shared::recomp_play::{plays_only_recomp, recomp_only_key};
use playout_shared::translate_vars;
use playout_shared::types::*;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::discovery::{
    create_discovery_responder, discover_hosts, DiscoverOptions, DiscoveryInfo, DiscoveryResponder,
    DiscoveryResponderDeps, FoundHost,
};
use super::emulation_sync::rules::SyncScope;
use super::emulation_sync::scan::ScanError;
use super::emulation_sync::types::{EmulationCommit, EmulationDelete, EmulationManifest};
use super::emulation_sync::{
    create_emulation_sync, scope_for, EmulationSync, EmulationSyncDeps, SyncProgress, SyncRefused,
    SyncWithHostOptions,
};
use super::favorites_sync::{
    combined_favorite, combined_states, copies_to_change, favorite_at_ms, favorite_groups,
    parse_favorite_entries, pick_favorite, proposals, FavoriteEntry, FavoriteGroup, FavoritePick,
    FavoriteState, MAX_FAVORITE_ENTRIES,
};
use super::firewall::{firewall_problem, FirewallResult, HostFirewall};
use super::host_achievements::sanitize_achievements_info;
use super::host_client::{
    create_host_client, CertificateMismatchError, ConnectOptions, DownloadOptions, DownloadSession,
    HostClient, HostClientDeps, HostConnection, HostRequestError, IgdbLoginAnswer,
    MoonlightPairAnswer, PlaytimeRequest, SteamAchievementsRequest,
};
use super::host_logins::{
    logins_to_fill, logins_to_share, LoginsToFill, LoginsToFillOptions, SharedService,
    SERVICE_NAMES,
};
use super::host_server::{
    create_host_server, ClientRecord, EmulationUpload, FavoritesAnswer as HostFavoritesAnswer,
    HostHandlers, HostInfo, HostServer, HostServerDeps, HostServerDepsTls,
    LibraryTabsAnswer as HostLibraryTabsAnswer, MediaKindParam, MediaResult,
    MoonlightPairAnswer as HostMoonlightPairAnswer, PairError, PairRequest, PairResult,
    PlaytimeAnswer as HostPlaytimeAnswer, PrepareError, PrepareResult, RequestContext,
    ReviewScoresAnswer as HostReviewScoresAnswer, RomFile as WireRomFile, RomFileList,
    RomFilesOptions, ScanStatus, SteamAchievementsAnswer as HostSteamAchievementsAnswer,
    StreamLastError, StreamStatus,
};
use super::igdb_login_sync::{
    igdb_login_wire, own_igdb_login, parse_igdb_login, pick_igdb_login, IgdbLoginChoice,
    IgdbLoginSide, PickIgdbLoginOptions,
};
use super::library_tabs_sync::{
    create_library_tabs_sync, LibraryTabsSettings, LibraryTabsSync, LibraryTabsSyncDeps,
    TabsOfferFrom,
};
use super::moonlight::{
    create_moonlight, Moonlight, MoonlightChild, MoonlightDeps, MoonlightDisplayMode,
    MoonlightPairing, MoonlightScreen, MoonlightStreamOptions,
};
use super::natpmp::{create_nat_pmp_client, with_nat_pmp_fallback, NatPmpDeps};
use super::pairing::{
    create_pin_pairing, hash_token, is_moonlight_pin, new_pin, new_token, token_matches,
    PinPairing, PinPairingOptions, PinVerifyResult,
};
use super::playtime_sync::{
    compare_cursors, copy_for_store, create_playtime_sync_state, cursor_of, parse_cursor,
    parse_game_ids, parse_wire_sessions, sessions_after, to_wire, CreatePlaytimeSyncStateOptions,
    PlaytimeHostState, PlaytimeSyncState, SessionCursor, SessionsAfter, WireSession,
    MAX_PLAYTIME_GAMES, MAX_PLAYTIME_ROUNDS, MAX_SESSIONS_PER_REQUEST,
};
use super::recency_relay::{
    create_recency_relay, is_later_play, is_store_game_id, latest_recency, own_recency,
    parse_recency, parse_wanted, played_at, CreateRecencyRelayOptions, RecencyEntry, RecencyRelay,
    MAX_RECENCY_WANTED,
};
use super::remote_library::{
    build_remote_library, host_game_as_game, host_offer, is_media_revision, local_matches,
    offered_id, parse_remote_game_id, sanitize_host_game, surely_same_game, with_remote_retro,
    with_remote_workshop, HostGame, HostOfferInput, HostOfferOptions, RemoteGameId,
    RemoteRetroAnswer, HOST_ID, MEDIA_REV,
};
use super::review_scores_sync::{
    accepts_synced_igdb_score, igdb_score_exchange, offered_igdb_score, parse_synced_scores,
    IgdbScoreExchange, IgdbScoreFill, SyncedIgdbScore,
};
use super::rom_transfer::{
    download_rom_set, open_rom_file, rom_file_set, rom_game_path, rom_target,
    DownloadRomSetOptions, FetchRomFile, RomArea, RomDownloadStep, RomFetchRequest, RomFile,
    RomFileSet, RomFileSetOptions,
};
use super::secrets::{create_secrets_store, SecretsStore, StoredClient, StoredHost, StoredMapping};
use super::steam_achievements_sync::{
    parse_steam_id, parse_steam_reads, same_steam_account, steam_reads_to_send,
};
use super::stream_launch::{
    create_stream_launch_server, ensure_stream_launch_token, session_end_waiter, OnClientGoneFn,
    OnRunFn, SessionEndSources, StreamLaunchRunResult, StreamLaunchServer, StreamLaunchServerDeps,
    WaitEndedFn,
};
use super::sunshine::{
    create_sunshine, sunshine_ports, ApprovePairingOptions, SecretSlot, Sunshine, SunshineConfig,
    SunshineDeps, SUNSHINE_APP_NAME, SUNSHINE_DEFAULT_PORT,
};
use super::texture_packs::{
    game_id_kind_of, is_texture_pack_transfer_path, texture_pack_files, texture_packs_dir,
    TEXTURE_AREA,
};
use super::tls::{ensure_host_certificate, same_fingerprint, HostCertificate};
use super::tools::read_installed_tool;
use super::upnp::{
    create_upnp_client, local_ipv4_addresses, pick_internal_client, DeletePortMappingRequest,
    PortMappingRequest, PortProtocol, UpnpClient, UpnpDeps, UpnpGateway,
};
use crate::achievements::achievements_service::{AchievementsService, SteamRead, SteamReads};
use crate::emulation::disc_id::{create_game_id_reader, ids_from_name, ChdReader, GameIdReader};
use crate::emulation::ps3_hdd::{
    active_ps3_hdd_dir, is_ps3_hdd_transfer_path, ps3_hdd_files_with, ps3_title_ids,
    updates_dlc_dir, MAX_HDD_FILES, PS3_HDD_AREA,
};
use crate::emulation::ps3_installed::{
    game_standing_for, installed_ps3_folder, is_installed_ps3_game,
};
use crate::emulation::updates_dlc::{
    is_updates_dlc_transfer_path, updates_dlc_files, UpdatesDlcGame, UPDATES_DLC_AREA,
};
use crate::events::EventBus;
use crate::game_database::files::iso_of_ms;
use crate::i18n::t_main;
use crate::installs::queue::{
    InstallQueue, InstallQueueItem, InstallQueueOutcome, InstallQueueRunner, InstallQueueStart,
    InstallQueueStartOptions, InstallQueueStopReason,
};
use crate::launcher::types::{LaunchOptions, LauncherService, WindowController};
use crate::logger::Logger;
use crate::main_process::{catch_panic_async, caught, spawn_awaited, spawn_awaited_on};
use crate::scrapers::igdb_login::{igdb_login_key, IgdbLoginStatus};
use crate::scrapers::review_scores::SyncedIgdbFill;
use crate::services::library_service::{
    ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService, SyncedLastPlayed,
};
use crate::services::scan_service::ScanService;
use crate::util::fs::{behind_lost_link, error_code, read_json, rename_retry, RenameRetryOptions};
use crate::util::game_title::display_title;
use crate::util::text::js_trim;

/// `t_main` with the placeholders written in place: `tr!("key", "name" => value)`.
macro_rules! tr {
    ($key:expr $(,)?) => {
        t_main($key, None)
    };
    ($key:expr, $($name:expr => $value:expr),+ $(,)?) => {
        t_main($key, Some(&translate_vars! { $($name => $value),+ }))
    };
}

mod api;
mod client;
mod downloads;
mod handlers;
mod host;
mod library;
mod streams;
mod sync;

use downloads::{AwaitedFiles, DownloadJob, HostRomRunner};
use handlers::Handlers;
use library::{UpdatesFetch, UpdatesMemory};
use streams::ActiveStream;
use sync::{synced_session, Exchange, Pass};

/// A play session taken from a paired PC, for one of this PC's games (its times on this PC's clock).
pub use crate::services::library_service::SyncedSession;

// ---------------------------------------------------------------------------------------------------------------------
// What the service touches outside itself
// ---------------------------------------------------------------------------------------------------------------------

macro_rules! streaming_io {
    ($($(#[$meta:meta])* $name:ident: $type:ty),+ $(,)?) => {
        /// Everything the service touches outside itself, replaceable in tests.
        #[derive(Clone)]
        pub struct StreamingIo {
            $($(#[$meta])* pub $name: $type),+
        }

        /// The parts of [`StreamingIo`] a caller replaces; the rest are the real ones.
        #[derive(Clone, Default)]
        pub struct PartialStreamingIo {
            $($(#[$meta])* pub $name: Option<$type>),+
        }
    };
}

streaming_io! {
    secrets: Arc<dyn SecretsStore>,
    certificate:
        Arc<dyn Fn(PathBuf) -> BoxFuture<'static, anyhow::Result<HostCertificate>> + Send + Sync>,
    create_host_server: Arc<dyn Fn(HostServerDeps) -> Arc<dyn HostServer> + Send + Sync>,
    create_discovery_responder:
        Arc<dyn Fn(DiscoveryResponderDeps) -> Arc<dyn DiscoveryResponder> + Send + Sync>,
    discover_hosts:
        Arc<dyn Fn(DiscoverOptions) -> BoxFuture<'static, Vec<FoundHost>> + Send + Sync>,
    create_stream_launch_server:
        Arc<dyn Fn(StreamLaunchServerDeps) -> Arc<dyn StreamLaunchServer> + Send + Sync>,
    ensure_launch_token:
        Arc<dyn Fn(PathBuf) -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>,
    upnp: Arc<dyn UpnpClient>,
    create_sunshine: Arc<dyn Fn(SunshineDeps) -> Arc<dyn Sunshine> + Send + Sync>,
    create_moonlight: Arc<dyn Fn(MoonlightDeps) -> Arc<dyn Moonlight> + Send + Sync>,
    host_client: Arc<dyn HostClient>,
    local_addresses: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    internal_client: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// This PC's internet address as the internet sees it (a lookup service), or None.
    public_ip: Arc<dyn Fn() -> BoxFuture<'static, Option<String>> + Send + Sync>,
    /// How long Moonlight must run before the session counts as streaming.
    streaming_after_ms: u64,
    new_pin: Arc<dyn Fn() -> String + Send + Sync>,
    sleep: Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>,
}

/// The kinds of [`HostArt`].
pub type HostArtKind = ArtKind;

/// An image of a host's game, in this PC's host cache, to copy into one of this PC's games.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostArt {
    pub kind: HostArtKind,
    pub file: PathBuf,
    /// Screenshots: their place.
    pub index: Option<i64>,
}

/// What `import_from_host` fills a game of this PC with.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportFromHostUpdate {
    pub metadata: GameMetadata,
    pub art: Vec<HostArt>,
}

/// How `launch_kept` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchKeptResult {
    Ok,
    Failed { message: String },
}

/// This PC's primary screen in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenSize {
    pub width: u32,
    pub height: u32,
}

/// `StreamingServiceDeps.igdb_login`.
#[derive(Clone)]
pub struct StreamingServiceDepsIgdbLogin {
    pub status: Arc<dyn Fn(&str, &str) -> IgdbLoginStatus + Send + Sync>,
    pub verify: Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    pub adopt: Arc<dyn Fn(IgdbCredentials) + Send + Sync>,
}

/// `StreamingServiceDeps.steam_achievements`.
#[derive(Clone)]
pub struct StreamingServiceDepsSteamAchievements {
    pub identity: Arc<dyn Fn() -> BoxFuture<'static, Option<String>> + Send + Sync>,
    pub reads: Arc<dyn Fn(i64) -> BoxFuture<'static, SteamReads> + Send + Sync>,
    pub take:
        Arc<dyn Fn(Vec<SteamRead>, Option<String>) -> BoxFuture<'static, usize> + Send + Sync>,
}

/// `StreamingServiceDeps.library_tabs`.
#[derive(Clone)]
pub struct StreamingServiceDepsLibraryTabs {
    pub file: PathBuf,
    pub apply: Arc<dyn Fn(Vec<LibraryTabDef>) + Send + Sync>,
    /// How long after a change here the hosts get it (default TABS_AFTER_CHANGE_MS; tests).
    pub after_change_ms: Option<u64>,
}

/// `StreamingServiceDeps.playtime`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamingServiceDepsPlaytime {
    pub file: PathBuf,
    /// How long after a game ends here the hosts get its session (default PLAYTIME_AFTER_GAME_MS; tests).
    pub after_game_ms: Option<u64>,
}

/// The parts of [`StreamingLibrary`] a library may do without: the exchange that needs one is then off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptionalLibraryPart {
    /// Absent: favourites are not synced.
    SetSyncedFavorite,
    /// Absent: the play time is not synced.
    AllSessions,
    /// Absent: the play time is not synced.
    AddSyncedSessions,
    /// Absent: the last played dates of the games no session can cross for are neither sent nor taken (as a client; a
    /// host passes them on without it).
    SetSyncedLastPlayed,
}

/// The library as the streaming service uses it ([`LibraryService`]).
pub trait StreamingLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;

    fn has(&self, _part: OptionalLibraryPart) -> bool {
        true
    }

    /// The metadata cloud's fields for a game (LibraryService::cloud_fields): the offer lays them over the scraped
    /// metadata. This PC's own (private, unapproved) metadata edits are never offered: a client stores the offer's
    /// metadata as its scraped layer (import_from_host) and lays its own cloud and edits over it.
    fn cloud_fields(&self, _game: &Game) -> Option<MetadataEdit> {
        None
    }

    /// A host-only game as this PC shows it (LibraryService::view_remote): the cloud's fields and the user's own edit of
    /// it laid over the host's metadata. Default: shown as the host offers it.
    fn view_remote(&self, game: Game) -> Game {
        game
    }

    /// Called when view_remote's answers may have changed (an edit saved, the cloud): the remote library is built again.
    fn on_remote_view_change(&self, _listener: Arc<dyn Fn() + Send + Sync>) -> Unsubscribe {
        Box::new(|| {})
    }

    /// A downloaded host ROM (this PC's record now) takes the user's edit of the host's copy (LibraryService).
    fn adopt_remote_metadata_edit(&self, _local_id: &str, _host_game_id: Option<&str>) -> bool {
        false
    }

    /// Write a game's title (LibraryService::apply_metadata): a recompilation-only game's original downloaded from a
    /// host takes the host's title when its file name does not say it, so this PC's recompilation match finds it.
    fn apply_metadata(
        &self,
        _id: &str,
        _update: ApplyMetadataUpdate,
        _options: ApplyMetadataOptions,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// The favourites sync (favorites_sync.rs): set a game's favourite taken from a paired PC, with that change's time
    /// (LibraryService::set_synced_favorite; never counts as the user's change here).
    fn set_synced_favorite(&self, _id: &str, _favorite: bool, _at_ms: i64) -> bool {
        false
    }

    /// Called when the user turns a favourite on or off here (LibraryService::on_user_favorite).
    fn on_user_favorite(&self, _listener: Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe {
        Box::new(|| {})
    }

    /// The play time sync (playtime_sync.rs): every play session kept here (LibraryService::all_sessions).
    fn all_sessions(&self) -> Vec<PlaySession> {
        Vec::new()
    }

    /// Sessions played on a paired PC (`from`), counted in their games' play time; one already kept is skipped
    /// (LibraryService::add_synced_sessions). Returns how many were added.
    fn add_synced_sessions(&self, _sessions: &[SyncedSession], _from: &str) -> usize {
        0
    }

    /// When games of this PC were last played on a paired PC (recency_relay.rs: the store games no session can cross
    /// for): each game's last played is raised to `at_ms` (this PC's clock) when that is later, nothing else of it
    /// changes (LibraryService::set_synced_last_played). Returns how many changed.
    fn set_synced_last_played(&self, _entries: &[SyncedLastPlayed]) -> usize {
        0
    }
}

impl StreamingLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn cloud_fields(&self, game: &Game) -> Option<MetadataEdit> {
        LibraryService::cloud_fields(self, game)
    }

    fn view_remote(&self, game: Game) -> Game {
        LibraryService::view_remote(self, &game)
    }

    fn on_remote_view_change(&self, listener: Arc<dyn Fn() + Send + Sync>) -> Unsubscribe {
        LibraryService::on_remote_view_change(self, move || listener())
    }

    fn adopt_remote_metadata_edit(&self, local_id: &str, host_game_id: Option<&str>) -> bool {
        LibraryService::adopt_remote_metadata_edit(self, local_id, host_game_id)
    }

    fn apply_metadata(
        &self,
        id: &str,
        update: ApplyMetadataUpdate,
        options: ApplyMetadataOptions,
    ) -> anyhow::Result<()> {
        LibraryService::apply_metadata(self, id, update, options).map(|_| ())
    }

    fn set_synced_favorite(&self, id: &str, favorite: bool, at_ms: i64) -> bool {
        LibraryService::set_synced_favorite(self, id, favorite, at_ms)
    }

    fn on_user_favorite(&self, listener: Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe {
        LibraryService::on_user_favorite(self, move |id: &str| listener(id))
    }

    fn all_sessions(&self) -> Vec<PlaySession> {
        LibraryService::all_sessions(self)
    }

    fn add_synced_sessions(&self, sessions: &[SyncedSession], from: &str) -> usize {
        LibraryService::add_synced_sessions(self, sessions, from)
    }

    fn set_synced_last_played(&self, entries: &[SyncedLastPlayed]) -> usize {
        LibraryService::set_synced_last_played(self, entries)
    }
}

/// The library scan (`ScanService.run`); `ids` None: every source.
#[async_trait]
pub trait StreamingScan: Send + Sync {
    async fn run(&self, ids: Option<Vec<SourceId>>) -> anyhow::Result<()>;
}

#[async_trait]
impl StreamingScan for ScanService {
    async fn run(&self, ids: Option<Vec<SourceId>>) -> anyhow::Result<()> {
        ScanService::run(self, ids, None).await.map(|_| ())
    }
}

/// This PC's achievements (`AchievementsService.get`).
#[async_trait]
pub trait StreamingAchievements: Send + Sync {
    async fn get(&self, game_id: &str) -> Option<AchievementsInfo>;
}

#[async_trait]
impl StreamingAchievements for AchievementsService {
    async fn get(&self, game_id: &str) -> Option<AchievementsInfo> {
        AchievementsService::get(self, game_id).await
    }
}

pub struct StreamingServiceDeps {
    pub settings: Arc<dyn LibraryTabsSettings>,
    /// As a client: take a paired host's logins for the metadata and RetroAchievements services this PC has none for
    /// (host_logins.rs logins_to_fill's patch, written to Settings). None: logins are not taken.
    pub fill_logins: Option<Arc<dyn Fn(ScrapersSettingsPatch) + Send + Sync>>,
    /// The IGDB login kept the same both ways with the paired PCs (igdb_login_sync.rs): what this PC knows of a pair
    /// (igdb_login.rs), one Twitch token request with this PC's own pair (records whether it works), and how a winning
    /// pair from another PC replaces this PC's (Settings, with that PC's stamp). None: the IGDB login is filled like the
    /// other logins.
    pub igdb_login: Option<StreamingServiceDepsIgdbLogin>,
    /// The IGDB review scores kept with the paired PCs (review_scores_sync.rs): a game of this PC takes another PC's
    /// IGDB score when it has none (none read, or a miss) and the user set none; the games that took one. None: not
    /// synced.
    pub fill_review_scores: Option<Arc<dyn Fn(Vec<SyncedIgdbFill>) -> Vec<String> + Send + Sync>>,
    /// The Steam achievements scan's answers kept with the paired PCs (steam_achievements_sync.rs): this PC's Steam
    /// account (SteamID64), its answers read after a time, and taking another PC's (AchievementsService). None: not
    /// shared.
    pub steam_achievements: Option<StreamingServiceDepsSteamAchievements>,
    /// The Library tabs sync with the paired PCs (library_tabs_sync.rs): its document's file
    /// (userData/library-tabs-sync.json), and how a winning copy from another PC replaces this PC's tabs (settings
    /// ui.library_tabs). None: tabs are not synced.
    pub library_tabs: Option<StreamingServiceDepsLibraryTabs>,
    /// This is PlayOut's first start on this PC (its settings file did not exist): first_start_hosts looks for hosts.
    pub first_start: Option<bool>,
    pub library: Arc<dyn StreamingLibrary>,
    /// The play time sync with the paired PCs (playtime_sync.rs): the file of this PC's cursors with each host
    /// (userData/playtime-sync.json). None (or the library without all_sessions / add_synced_sessions): not synced.
    pub playtime: Option<StreamingServiceDepsPlaytime>,
    /// How long after a favourite change here the hosts get it (default FAVORITES_AFTER_CHANGE_MS; tests).
    pub favorites_after_change_ms: Option<u64>,
    /// This PC's achievements (AchievementsService::get): a paired client showing one of this PC's games as a host-only
    /// game asks for its list (host_achievements.rs). None: none are given.
    pub achievements: Option<Arc<dyn StreamingAchievements>>,
    /// A ROM's RetroAchievements hash when this PC worked it out (AchievementsService::ra_hash_of): offered to the
    /// clients, which match the ROM with their own RetroAchievements account. None: none offered.
    pub ra_hash: Option<Arc<dyn Fn(&Game) -> Option<String> + Send + Sync>>,
    /// A host-only ROM as this PC's own RetroAchievements account sees it (AchievementsService::remote_retro): its
    /// counts replace the host's on the card, or its "none" hides the stat. None answered: not read here (the host's
    /// counts stay).
    pub remote_retro: Option<Arc<dyn Fn(&str) -> Option<RemoteRetroAnswer> + Send + Sync>>,
    /// A host-only Steam game's Workshop answer this PC asked Steam for when its page opened
    /// (SteamTagsService::remote_workshop): laid over the card when the host sent none. None answered: not asked here.
    pub remote_workshop: Option<Arc<dyn Fn(&str) -> Option<bool> + Send + Sync>>,
    /// A host-only game's recompilations, matched with this PC's catalogs (recomp recomp_for_game): its
    /// metadata.recomp here, for Filters > Recompilations (a host's own match is not taken from its offer).
    /// `Some(None)`: it has none; None: not known yet.
    pub recomp_for: Option<Arc<dyn Fn(&Game) -> Option<Option<GameRecompInfo>> + Send + Sync>>,
    /// Start the recompilation of a ROM card whose disc image went to the Recycle Bin for it (Game.rom_removed), as Play
    /// does on this PC (recomp launch_recomp): a client's stream of that card. Without it such a stream cannot start.
    pub launch_kept:
        Option<Arc<dyn Fn(&Game) -> BoxFuture<'static, LaunchKeptResult> + Send + Sync>>,
    pub launcher: Arc<dyn LauncherService>,
    pub scan: Arc<dyn StreamingScan>,
    pub events: EventBus,
    pub log: Logger,
    /// userData/streaming.
    pub data_dir: PathBuf,
    pub app_version: String,
    /// What Sunshine runs for its PlayOut app: `"<PlayOut exe>" --stream-launch`.
    pub app_command: String,
    pub pipe_name: String,
    /// userData/streaming/stream-launch.token: shared with the `--stream-launch` process.
    pub launch_token_file: PathBuf,
    pub window: Arc<dyn WindowController>,
    /// This PC's primary screen in physical pixels, for Moonlight's 'auto' resolution.
    pub screen_size: Arc<dyn Fn() -> Option<ScreenSize> + Send + Sync>,
    /// The image-cache file behind a `media://cache/...` URL of this PC (what the host serves), or None.
    pub media_file: Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>,
    /// The name other PCs see (default: the computer name).
    pub host_name: Option<String>,
    /// Fill a game of this PC from its copy on a host: metadata fields it lacks, and the art files (already in this PC's
    /// host cache) for kinds it lacks. Nothing it has is replaced.
    pub import_from_host: Option<
        Arc<
            dyn Fn(&str, ImportFromHostUpdate) -> BoxFuture<'static, anyhow::Result<()>>
                + Send
                + Sync,
        >,
    >,
    /// This PC's Emulation folder (Settings > Library's, or the default), kept the same as the paired PCs' by the
    /// Emulation folder sync. None: no sync (tests).
    pub emulation_dir: Option<Arc<dyn Fn() -> PathBuf + Send + Sync>>,
    /// Files of the Emulation folder the sync changed on this PC (paths inside it): downloaded from a host, deleted as
    /// the host deleted them, or (as the host) uploaded or deleted by a client. The favourites lists in it are read
    /// again.
    pub on_emulation_files_changed: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    /// Reads a slice of a CHD's image (the Xbox helper's `read`), so a CHD game's serial is found for its texture packs.
    /// None: a CHD game's texture packs are found by its file name only.
    pub read_chd: Option<ChdReader>,
    /// How long a game's serial / id lookup for its texture packs may take (default GAME_ID_TIMEOUT_MS; tests).
    pub game_id_timeout_ms: Option<u64>,
    /// The ROM systems of the hosts' games, so this PC's Filters > Platform and tabs know them (none of its own ROMs).
    pub register_system_platforms: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    /// Windows Firewall rules for the host's ports (firewall.rs): without them other PCs see this one offline and keep
    /// its last saved game list. None: not checked (tests, other platforms).
    pub firewall: Option<Arc<dyn HostFirewall>>,
    /// The install queue shared with store installs: a ROM download waits while another game downloads.
    pub install_queue: Arc<InstallQueue>,
    /// How long a new download of a game waits at most for the stopped older one to end (tests shorten it).
    pub older_download_wait_ms: Option<u64>,
    pub io: Option<PartialStreamingIo>,
}

// ---------------------------------------------------------------------------------------------------------------------
// Times and limits
// ---------------------------------------------------------------------------------------------------------------------

const REFRESH_MS: u64 = 5 * 60_000;
/// A changed IGDB login goes to the hosts this long after the change (the settings wait already let both fields land).
const IGDB_PUSH_DELAY_MS: i64 = 1000;
/// After the user changes this PC's IGDB login, how long it is kept out of the exchange with the other PCs unless Twitch
/// gives it a token sooner (a Client ID typed before its secret is a half pair, refused by Twitch).
pub const IGDB_EDIT_QUIET_MS: i64 = 10 * 60_000;
/// Longest wait for Twitch's answer about this PC's own IGDB login before deciding without it.
const IGDB_VERIFY_MS: u64 = 8000;
/// A host that could not be reached is tried again sooner than the regular refresh, for as long as it stays unreachable:
/// 30 s, doubling up to RETRY_MAX_MS. Both PCs often restart together (an update), and the host's server is up a few
/// seconds or minutes (a sign-in, Windows finishing updates) after the client's first try; the client must not show it
/// offline for another five minutes. A host that newly stops answering starts again at 30 s.
pub const RETRY_FIRST_MS: u64 = 30_000;
pub const RETRY_MAX_MS: u64 = 2 * 60_000;
const LEASE_SECONDS: u32 = 3600;
const RENEW_MS: u64 = 30 * 60_000;
const ARM_MS: i64 = 2 * 60_000;
/// Moonlight finishes its side of the pairing a moment after the host reports it done.
const PAIR_SETTLE_MS: u64 = 2_000;
const ROM_SET_CACHE_MS: i64 = 5 * 60_000;
/// The systems whose games' updates and DLC a game already downloaded fetches when they are missing.
const UPDATES_SYSTEMS: [&str; 3] = ["ps3", "switch", "xbox360"];
/// How often each such game is checked against its host (a check lists its files, cheap when nothing is missing).
const UPDATES_CHECK_MS: i64 = 6 * 60 * 60_000;
/// A check that failed (the host went offline, no room) is tried again after this long.
const UPDATES_RETRY_MS: i64 = 10 * 60_000;
/// Games checked per refresh at most (each check has the host list the game's files).
const UPDATES_CHECKS_PER_RUN: u32 = 20;
/// A game being deleted from this PC is not fetched for this long.
const UPDATES_HOLD_MS: i64 = 10 * 60_000;
/// A set whose game id lookup was cut short (the deadline, the CHD helper not answering) is built again sooner.
const ROM_SET_INCOMPLETE_CACHE_MS: i64 = 60_000;
/// A download resumed after a restart waits this long at most for the hosts' first answer before it looks the game up.
const RESUME_WAIT_MS: u64 = 60_000;
/// Any download waits this long at most for the hosts' saved game lists (read at start) before it looks the game up.
const OFFERS_WAIT_MS: u64 = 30_000;
/// A new download of a game waits this long at most for the stopped older download of it to end.
const OLDER_JOB_WAIT_MS: u64 = 15_000;
/// A ROM download whose connection broke off while the host answered is tried this many times in all.
pub const HOST_TRANSFER_ATTEMPTS: u32 = 3;
/// The pause before such a download is tried again.
const HOST_TRANSFER_RETRY_MS: u64 = 3_000;
/// While a host answers but cannot reach its games' files yet, a queued download asks for them this often...
pub const HOST_FILES_RETRY_MS: u64 = 15_000;
/// ...and, once it was asked this many times, only every HOST_FILES_SLOW_MS: a drive that stays away.
pub const HOST_FILES_QUICK_TRIES: u32 = 20;
pub const HOST_FILES_SLOW_MS: u64 = 2 * 60_000;
/// What a host answers (503) while its ROM folder is not there: a drive not connected yet after a restart, a network
/// share offline. Its game list stays as it was meanwhile (providers/rom.rs). A host up to 0.9.139 answers 404.
pub const ROMS_NOT_READY: &str = "roms-not-ready";
/// The same for one game: the folder it is in is linked to a drive that is not there.
pub const GAME_NOT_READY: &str = "game-not-ready";
/// What a host answers (404) when it offers a game whose files it cannot send and will not: they are gone, or too many.
pub const FILES_GONE: &str = "files-gone";
/// After a game ends, the Emulation folder sync waits this long (the emulator has written its saves by then).
const EMULATION_AFTER_GAME_MS: u64 = 30_000;
/// After a Library tabs change on this PC, the hosts get it this long later (a burst of edits sends once).
pub const TABS_AFTER_CHANGE_MS: u64 = 2_000;
/// After a favourite change on this PC, the hosts get it this long later (a burst of changes sends once).
pub const FAVORITES_AFTER_CHANGE_MS: u64 = 2_000;
/// After a game ends on this PC, the hosts get its session this long later.
pub const PLAYTIME_AFTER_GAME_MS: u64 = 10_000;
const STATUS_THROTTLE_MS: u64 = 250;
const UNPAIR_WAIT_MS: u64 = 8_000;
const MAPPING_DELETE_WAIT_MS: u64 = 5_000;
/// How long the host keeps a client's launch failure for its /v1/stream/status.
const LAUNCH_ERROR_KEEP_MS: i64 = 2 * 60_000;
/// How long a client waits for the host's /v1/stream/status after Moonlight closed.
const STREAM_STATUS_WAIT_MS: u64 = 3_000;
/// A game's serial / id lookup for its texture packs (a few CHD reads of 15 s at most each, chd_read): past this its
/// image reads stop and the ids in its file and folder names decide its texture packs.
const GAME_ID_TIMEOUT_MS: u64 = 20_000;
/// The outer limit on a game id lookup past its own deadline (the reads it stops are no longer waited for).
const GAME_ID_BACKSTOP_MS: u64 = 10_000;
/// A file the host refused with 429 (its streams for this client all busy) is asked for this many times in all...
const BUSY_RETRIES: u32 = 5;
/// ...waiting this long times the attempt number in between.
const BUSY_RETRY_MS: u64 = 250;
/// Host images fetched at once while copying from the hosts (each is one small request).
const HOST_SYNC_PARALLEL: usize = 6;
/// A host image that did not come is asked for again after this long (not on every 5-minute refresh).
const ART_RETRY_MS: i64 = 60 * 60_000;
/// A client's Scan rescans the host at most this often (another client's Scan just now covers it).
const HOST_SCAN_GAP_MS: i64 = 30_000;
/// How long a client waits for a host's library scan before taking what the host has.
const HOST_SCAN_WAIT_MS: i64 = 10 * 60_000;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

static MEDIA_KIND: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(cover|hero|logo|icon|screenshot[0-9])$"));

/// Image types the media proxy keeps; anything else from a host is refused (it ends up in an <img> only).
const IMAGE_EXT: [(&str, &str); 8] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/webp", "webp"),
    ("image/gif", "gif"),
    ("image/avif", "avif"),
    ("image/x-icon", "ico"),
    ("image/vnd.microsoft.icon", "ico"),
    ("image/bmp", "bmp"),
];

// Functions, not constants: the text is read in PlayOut's language when it is shown.
fn moonlight_retry_text() -> String {
    tr!("mainStreaming.status.moonlightRetry")
}

/// Port forwarding worked on this router, but another router or the provider's shared address sits in front of it.
fn double_nat_text() -> String {
    tr!("mainStreaming.status.doubleNat")
}

/// The host port is forwarded, some of Sunshine's stream ports are not.
fn stream_ports_text() -> String {
    tr!("mainStreaming.status.streamPorts")
}

// ---------------------------------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------------------------------

/// The user (or quitting) stopped it.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("Cancelled")]
struct Cancelled;

/// reach() found no address of the host answering: it is offline, or the network between is down.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
struct HostUnreachableError(String);

/// A host that answers did not give the file list of a game it offers, and did not say that it never will: what a host
/// up to 0.9.139 does while its ROM folder is not there yet (404), or one whose drive is too slow to answer in time.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
struct FilesRefusedError(String);

/// The error of asking a host for the file list of a game it offers.
fn listing_error(err: anyhow::Error) -> anyhow::Error {
    match err.downcast_ref::<HostRequestError>() {
        Some(refused) if refused.status == 404 && refused.code != FILES_GONE => {
            FilesRefusedError(refused.message.clone()).into()
        }
        None if is_host_unreachable(&err) => FilesRefusedError(message(&err)).into(),
        _ => err,
    }
}

/// Whose files the host cannot send yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotReady {
    /// All of its games' (it said so).
    Host,
    /// This game's, as far as it is known.
    Game,
}

/// The host answered, but the game's files may come later.
fn not_ready_of(err: &anyhow::Error) -> Option<NotReady> {
    if err.downcast_ref::<FilesRefusedError>().is_some() {
        return Some(NotReady::Game);
    }
    match err.downcast_ref::<HostRequestError>()?.code.as_str() {
        ROMS_NOT_READY => Some(NotReady::Host),
        GAME_NOT_READY => Some(NotReady::Game),
        _ => None,
    }
}

/// The host will not send the files of a game it offers (FILES_GONE).
fn is_gone_there(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HostRequestError>()
        .is_some_and(|refused| refused.code == FILES_GONE)
}

/// The error of a job several callers wait for.
#[derive(Debug, Clone)]
struct SharedError(Arc<anyhow::Error>);

impl std::fmt::Display for SharedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SharedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

fn message(err: &anyhow::Error) -> String {
    err.to_string()
}

/// Socket and DNS failures: the host or the network between went away (not the game, not this PC's disk).
const NETWORK_CODES: [&str; 12] = [
    "ECONNREFUSED",
    "ECONNRESET",
    "ECONNABORTED",
    "EPIPE",
    "ETIMEDOUT",
    "EHOSTUNREACH",
    "ENETUNREACH",
    "ENETDOWN",
    "EHOSTDOWN",
    "ENOTFOUND",
    "EAI_AGAIN",
    "ERR_STREAM_PREMATURE_CLOSE",
];

/// Node's name for a system error of a socket, a name lookup or a file; None for an error it has no name for.
fn system_code(err: &std::io::Error) -> Option<&'static str> {
    use std::io::ErrorKind;
    // The lookup of a computer name: no kind of its own (WSAHOST_NOT_FOUND, WSATRY_AGAIN, WSANO_DATA on Windows).
    match err.raw_os_error() {
        Some(11001 | 11004) if cfg!(windows) => return Some("ENOTFOUND"),
        Some(11002) if cfg!(windows) => return Some("EAI_AGAIN"),
        _ => {}
    }
    if err
        .to_string()
        .starts_with("failed to lookup address information")
    {
        return Some("ENOTFOUND");
    }
    let code = match err.kind() {
        ErrorKind::ConnectionRefused => "ECONNREFUSED",
        ErrorKind::ConnectionReset => "ECONNRESET",
        ErrorKind::ConnectionAborted => "ECONNABORTED",
        ErrorKind::BrokenPipe => "EPIPE",
        ErrorKind::TimedOut => "ETIMEDOUT",
        ErrorKind::HostUnreachable => "EHOSTUNREACH",
        ErrorKind::NetworkUnreachable => "ENETUNREACH",
        ErrorKind::NetworkDown => "ENETDOWN",
        ErrorKind::AddrInUse => "EADDRINUSE",
        ErrorKind::UnexpectedEof => "ERR_STREAM_PREMATURE_CLOSE",
        _ => error_code(err),
    };
    (!code.is_empty()).then_some(code)
}

/// `err.code`: the system's name for what went wrong, when a system error is behind `err`.
fn error_code_of(err: &anyhow::Error) -> Option<&'static str> {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .find_map(system_code)
}

static NO_ANSWER: LazyLock<Regex> = LazyLock::new(|| re("(?i)did not answer in time"));
static CONNECTION_CLOSED: LazyLock<Regex> = LazyLock::new(|| re("(?i)closed the connection"));

/// A download failed on the network (offline, network error, no answer in time), so it is worth trying again; any other
/// failure (the host refused, the game is not offered, the disk is full, the ROM folder is gone) is the game's own and
/// ends the download. Only reach() failing (HostUnreachableError) holds the host's downloads until it is back; a network
/// error after the host answered retries that download a few times (HOST_TRANSFER_ATTEMPTS).
pub fn is_host_unreachable(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<HostUnreachableError>().is_some() {
        return true;
    }
    if err.downcast_ref::<HostRequestError>().is_some()
        || err.downcast_ref::<CertificateMismatchError>().is_some()
    {
        return false;
    }
    if let Some(code) = error_code_of(err) {
        return NETWORK_CODES.contains(&code);
    }
    let text = message(err);
    NETWORK_CODES.iter().any(|c| text.contains(c))
        || NO_ANSWER.is_match(&text)
        || CONNECTION_CLOSED.is_match(&text)
        || text.to_lowercase().contains("socket hang up")
}

/// Shown (once) for a queued download kept waiting because its host cannot be reached. The event also carries
/// `host_offline: true`, which is what the renderer goes by, so the words can be translated.
pub fn host_offline_message(host_name: &str) -> String {
    tr!("mainStreaming.hostOffline", "host" => host_name)
}

/// A connection failure in words a user can act on: the system's socket errors ("connect ECONNREFUSED
/// 192.168.1.20:47900", "No such host is known. (os error 11001)") are for the log only. Other messages (ours, already
/// worded) pass through.
pub fn friendly_net_error(err: &anyhow::Error) -> String {
    static RAW: LazyLock<Regex> =
        LazyLock::new(|| re(r"^[a-z]+ E[A-Z_]+(?-u:\b)|^E[A-Z_]{3,}(?-u:\b)"));
    let code = error_code_of(err);
    let text = message(err);
    let has = |any: &[&str]| any.iter().any(|c| code == Some(c) || text.contains(c));
    if has(&["ECONNREFUSED"]) {
        return tr!("mainStreaming.net.refused");
    }
    if has(&["ENOTFOUND", "EAI_AGAIN"]) {
        return tr!("mainStreaming.net.notFound");
    }
    if has(&["ETIMEDOUT", "EHOSTUNREACH", "ENETUNREACH", "EHOSTDOWN"]) || NO_ANSWER.is_match(&text)
    {
        return tr!("mainStreaming.net.noAnswer");
    }
    if has(&["ECONNRESET", "EPIPE"]) || CONNECTION_CLOSED.is_match(&text) {
        return tr!("mainStreaming.net.cut");
    }
    // PORT-NOTE: a system error's own text does not carry its code here, so the code alone also tells one.
    if RAW.is_match(&text) || code.is_some_and(|code| NETWORK_CODES.contains(&code)) {
        return tr!("mainStreaming.net.failed");
    }
    text
}

// ---------------------------------------------------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------------------------------------------------

/// A plain IPv4 address (not a computer or internet name).
fn is_ipv4(address: &str) -> bool {
    static IPV4: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]{1,3}(\.[0-9]{1,3}){3}$"));
    IPV4.is_match(js_trim(address))
}

/// Whether an address is on the local network: private and link-local IPv4 ranges, loopback, and plain computer names (no
/// dots, or .local / .lan / .home), which only resolve on the LAN. IPv6 never counts: the host service, Sunshine and the
/// Moonlight command line are IPv4 only, so parse_host_address refuses IPv6.
pub fn is_lan_address(address: &str) -> bool {
    let a = js_trim(address).to_lowercase();
    let a = a.strip_prefix('[').unwrap_or(&a);
    let a = a.strip_suffix(']').unwrap_or(a);
    if is_ipv4(a) {
        let mut parts = a.split('.').filter_map(|n| n.parse::<u32>().ok());
        let (x, y) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
        return match x {
            10 | 127 => true,
            172 => (16..=31).contains(&y),
            192 => y == 168,
            169 => y == 254,
            100 => (64..=127).contains(&y),
            _ => false,
        };
    }
    if a.contains(':') {
        return false;
    }
    let ending = [".local", ".lan", ".home", ".internal"];
    a == "localhost" || !a.contains('.') || ending.iter().any(|end| a.ends_with(end))
}

/// An address and port as [`parse_host_address`] reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAddress {
    pub address: String,
    pub port: u16,
}

/// `host` or `host:port` as typed by the user. Only characters an address or computer name can hold: the result goes into
/// URLs and onto Moonlight's command line. IPv6 (bare or `[v6]:port`) is refused with a clear message: the host service
/// listens on IPv4 only, Sunshine runs IPv4 only and Moonlight's command line would need brackets.
pub fn parse_host_address(input: &str, default_port: i64) -> anyhow::Result<HostAddress> {
    static BRACKETED: LazyLock<Regex> = LazyLock::new(|| re(r"^\[[0-9a-fA-F:.]+\](?::[0-9]+)?$"));
    static NAME: LazyLock<Regex> = LazyLock::new(|| re("^[A-Za-z0-9._-]+$"));
    let text = js_trim(input);
    let ipv6 = || anyhow!(tr!("mainStreaming.address.ipv4"));
    if BRACKETED.is_match(text) {
        return Err(ipv6());
    }
    let mut address = text;
    let mut port = Some(default_port);
    if text.matches(':').count() == 1 {
        let (host, typed) = text.split_once(':').unwrap_or((text, ""));
        address = host;
        if typed.is_empty() || !typed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(anyhow!(tr!("mainStreaming.address.portNumber")));
        }
        port = typed.parse().ok();
    }
    if address.contains(':') {
        return Err(ipv6());
    }
    if !NAME.is_match(address) || address.starts_with('-') {
        return Err(anyhow!(tr!("mainStreaming.address.enter")));
    }
    let port = port
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port > 0)
        .ok_or_else(|| anyhow!(tr!("mainStreaming.address.badPort")))?;
    Ok(HostAddress {
        address: address.to_string(),
        port,
    })
}

/// This PC's public IPv4 address, from a plain lookup service (nothing is sent but the request itself).
async fn lookup_public_ip() -> Option<String> {
    let client = reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        .timeout(Duration::from_millis(5000))
        .build()
        .ok()?;
    let res = client.get("https://api.ipify.org").send().await.ok()?;
    if !res.status().is_success() {
        return None;
    }
    let ip = js_trim(&res.text().await.ok()?).to_string();
    is_ipv4(&ip).then_some(ip)
}

// ---------------------------------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------------------------------

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    iso_of_ms(ms)
}

fn whole_ms(ms: f64) -> i64 {
    ms.round() as i64
}

/// A number as JSON.stringify writes it: whole ones without a fraction.
fn js_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        Value::from(n as i64)
    } else {
        Value::from(n)
    }
}

/// `text.slice(0, units)`; a character the cut would halve is left out.
fn js_slice(text: &str, units: usize) -> String {
    let mut used = 0;
    text.chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= units
        })
        .collect()
}

fn sha1_hex(text: &str) -> String {
    hex::encode(Sha1::digest(text.as_bytes()))
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn with_timeout<T>(
    task: impl std::future::Future<Output = anyhow::Result<T>>,
    ms: u64,
    what: &str,
) -> anyhow::Result<T> {
    match timeout(Duration::from_millis(ms), task).await {
        Ok(result) => result,
        Err(_) => Err(anyhow!("{what} took too long")),
    }
}

/// Settles when `task` does, or after `ms` at most.
async fn within(task: impl std::future::Future, ms: u64) {
    let _ = timeout(Duration::from_millis(ms), task).await;
}

/// A timer that runs (`setTimeout`, `setInterval`).
type Timer = Option<JoinHandle<()>>;

/// Put `next` in a timer's place; the one before it no longer fires.
fn set_timer(timer: &mut Timer, next: Timer) {
    if let Some(before) = std::mem::replace(timer, next) {
        before.abort();
    }
}

/// A job several callers may wait for; it runs on its own, whoever waits.
type SharedJob<T> = Shared<BoxFuture<'static, Result<T, SharedError>>>;
type SharedDone = Shared<BoxFuture<'static, ()>>;

fn done() -> SharedDone {
    futures::future::ready(()).boxed().shared()
}

fn port_forwarding(
    state: StreamingHostStatusPortForwardingState,
) -> StreamingHostStatusPortForwarding {
    StreamingHostStatusPortForwarding {
        state,
        external_ip: None,
        error: None,
    }
}

fn tool_status(state: StreamingToolStatusState) -> StreamingToolStatus {
    StreamingToolStatus {
        state,
        version: None,
        percent: None,
        error: None,
    }
}

/// `os.hostname()`: this PC's name as the network knows it.
fn os_hostname() -> String {
    static NAME: LazyLock<String> = LazyLock::new(crate::host::os::host_name);
    NAME.clone()
}

/// A game as offered to clients: its scraped metadata with the metadata cloud's fields laid over it, without this PC's own
/// metadata edits (user.metadata_edits; the title override stays the display name it always was).
pub fn offered_metadata(game: &Game, cloud: Option<&MetadataEdit>) -> Game {
    let mut raw = game.clone();
    raw.user.metadata_edits = None;
    effective_game(&raw, cloud).into_owned()
}

// ---------------------------------------------------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------------------------------------------------

/// A host's offer as received.
type Offer = Arc<Vec<Value>>;

/// What this PC knows of a paired host in this run.
#[derive(Default)]
struct HostRuntime {
    online: bool,
    /// The host's offer as received at the last refresh; None before the first one (its games are then not shown).
    offer: Option<Offer>,
    error: Option<String>,
    /// Moonlight could not pair with this host yet (retried when streaming).
    stream_error: Option<String>,
    /// The address that answered last.
    preferred: Option<String>,
    /// The last "cannot be reached" warning logged: the same one again (a retry every 2 min) goes to debug.
    last_warn: Option<String>,
    /// The host's clock minus this PC's (ms), measured when its offer was last fetched (kept with the saved offer).
    /// None: the host sent no clock (an older PlayOut), and its games show no last played.
    skew_ms: Option<f64>,
}

/// The game a client asked to stream, until Sunshine starts it.
#[derive(Clone)]
struct Armed {
    game_id: String,
    client_id: String,
    client_name: String,
    expires_at: i64,
}

/// An armed game the host could not start, for its client's next /v1/stream/status.
struct ClientLaunchError {
    game_id: String,
    message: String,
    at: i64,
}

/// The host switch and port the host side was last set to.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct AppliedHost {
    enabled: bool,
    port: i64,
}

/// A router mapping hosting made.
#[derive(Clone, Copy)]
struct RouterMapping {
    protocol: PortProtocol,
    external_port: u32,
    permanent: bool,
}

/// A built set, with the PS3 HDD folder it was read from (a set read before the move is not reused after).
#[derive(Clone)]
struct CachedRomSet {
    set: Arc<RomFileSet>,
    at: i64,
    hdd: Option<PathBuf>,
    ttl: i64,
}

struct HostState {
    state: StreamingHostStatusState,
    error: Option<String>,
    port_forwarding: StreamingHostStatusPortForwarding,
    controller_driver: bool,
    streaming: Option<StreamingHostStatusStreaming>,
}

/// How far the Steam achievements exchange with a host got.
#[derive(Clone, Default)]
struct SteamExchange {
    /// This PC's answers up to this were taken by the host.
    sent: Option<i64>,
    /// The host's answers up to this were taken here.
    since: Option<i64>,
    /// Both read the same Steam account (None: not known yet).
    same: Option<bool>,
}

struct State {
    identity: String,
    started: bool,
    disposed: bool,
    suspended: bool,
    sunshine_status: StreamingToolStatus,
    moonlight_status: StreamingToolStatus,
    status_timer: Timer,
    last_status_at: Option<Instant>,
    offs: Vec<Unsubscribe>,

    // The host side.
    host: HostState,
    certificate: Option<HostCertificate>,
    server: Option<Arc<dyn HostServer>>,
    responder: Option<Arc<dyn DiscoveryResponder>>,
    pipe: Option<Arc<dyn StreamLaunchServer>>,
    gateway: Option<UpnpGateway>,
    /// The router mappings hosting made: the host port, then Sunshine's stream ports.
    mappings: Vec<RouterMapping>,
    renew_timer: Timer,
    applied: AppliedHost,
    host_gen: u64,
    host_task: SharedDone,
    armed: Option<Armed>,
    /// The paired client whose stream the host runs (set by on_run): only it may stop that stream.
    streaming_client_id: Option<String>,
    /// Per client: the armed game the host could not start, for its next /v1/stream/status.
    launch_errors: HashMap<String, ClientLaunchError>,
    pin_timer: Timer,
    /// Built sets by game.
    rom_sets: HashMap<String, CachedRomSet>,
    /// Sets being built, by game and PS3 HDD folder: callers meanwhile share the one build.
    rom_set_builds: HashMap<String, SharedJob<Arc<RomFileSet>>>,
    last_seen_written: HashMap<String, i64>,
    host_scan_running: bool,
    host_scan_ended_at: Option<i64>,

    // The client side: the hosts and their games.
    runtimes: HashMap<String, Arc<Mutex<HostRuntime>>>,
    remote: Arc<RemoteLibrary>,
    /// The host-only games of `remote` by id as their hosts offer them (before the library's view_remote).
    remote_base: HashMap<String, Game>,
    refreshing: Option<SharedDone>,
    refresh_timer: Timer,
    /// The sooner retry while a host is unreachable (RETRY_FIRST_MS, doubling to RETRY_MAX_MS), and its next delay.
    retry_timer: Timer,
    retry_ms: u64,
    /// The hosts unreachable at the last refresh: one newly among them starts the retries over at RETRY_FIRST_MS.
    offline_hosts: HashSet<String>,
    rebuild_timer: Timer,
    remote_achievements_timer: Timer,
    next_job: u64,
    /// The offers being written: dispose() waits for them.
    offer_saves: HashMap<u64, SharedDone>,
    /// The first start's look for hosts (first_start_hosts), made once.
    first_start_lookup: Option<Shared<BoxFuture<'static, Vec<DiscoveredHost>>>>,

    // What is kept the same with the hosts.
    passes: HashMap<Exchange, Pass>,
    tabs_loaded: bool,
    playtime_loaded: bool,
    /// The review scores a host was already sent in this run (host|game|score).
    scores_sent: HashSet<String>,
    steam_achievements: HashMap<String, SteamExchange>,
    /// Pairs already tried with Twitch in this run (hashes).
    igdb_verified: HashSet<String>,
    igdb_push_timer: Timer,
    /// When the user last changed this PC's IGDB login (not a pair taken from another PC): Settings saves the Client ID
    /// and the Client Secret one at a time, often minutes apart (the secret is made at dev.twitch.tv in between), so a
    /// half-typed pair must neither leave this PC nor be replaced under the user (igdb_editing).
    igdb_edited_at: i64,
    /// The pair as last seen in Settings, and the last pair taken from another PC (hashes).
    igdb_seen_key: String,
    igdb_adopted_key: Option<String>,

    // The Emulation folder sync.
    /// Moves of the Emulation folder under way (hold_emulation_sync).
    emu_holds: u32,
    /// Its state with each host (client side), for Settings.
    emu_status: HashMap<String, EmulationSyncStatus>,
    emu_running: bool,
    emu_again: bool,
    emu_abort: Option<CancellationToken>,
    /// The host the running pass is with, and when its part of the pass is over.
    emu_host_id: Option<String>,
    emu_host_done: CancellationToken,
    emu_timer: Timer,

    // Copying from the hosts.
    /// Pairs of (this PC's game, host game) already filled in this run.
    copied: HashSet<String>,
    /// Host images (host|game|kind) that did not come, and when: asked again only after ART_RETRY_MS.
    failed_art: HashMap<String, i64>,
    syncing: bool,
    sync_again: bool,
    media_jobs: HashMap<String, Shared<BoxFuture<'static, Option<PathBuf>>>>,
    updates_memory: Option<UpdatesMemory>,
    updates_memory_save: SharedDone,
    updates_run: Option<SharedDone>,
    updates_fetch: Option<Arc<UpdatesFetch>>,
    /// Games being deleted from this PC (stop_updates_fetch): not fetched for a while, so nothing comes back meanwhile.
    updates_held: HashMap<String, i64>,
    /// Games whose catch-up failure was already shown this run (one notice each; the log has the rest).
    updates_failure_shown: HashSet<String>,

    // Streams and downloads.
    stream: Option<Arc<ActiveStream>>,
    stream_end_timer: Timer,
    moonlight_pairs: HashMap<String, SharedDone>,
    /// The current download job of each game (a stopped older one may still be ending: see `jobs`).
    downloads: HashMap<String, Arc<DownloadJob>>,
    /// Every download job not ended yet, current or stopped (dispose stops them all).
    jobs: Vec<Arc<DownloadJob>>,
    /// Hosts a download could not reach: their queued downloads keep their place but wait (the queue's `ready`) until
    /// the host answers again (any successful reach: a refresh, discovery, pairing), which pokes the queue.
    unreachable_hosts: HashSet<String>,
    /// Queued downloads whose host answers but cannot send their files yet (watch_files looks again), by game id.
    awaited_files: HashMap<String, AwaitedFiles>,
}

impl State {
    fn new(igdb_seen_key: String, now: i64) -> Self {
        State {
            identity: String::new(),
            started: false,
            disposed: false,
            suspended: false,
            sunshine_status: tool_status(StreamingToolStatusState::Missing),
            moonlight_status: tool_status(StreamingToolStatusState::Missing),
            status_timer: None,
            last_status_at: None,
            offs: Vec::new(),
            host: HostState {
                state: StreamingHostStatusState::Off,
                error: None,
                port_forwarding: port_forwarding(StreamingHostStatusPortForwardingState::Off),
                controller_driver: false,
                streaming: None,
            },
            certificate: None,
            server: None,
            responder: None,
            pipe: None,
            gateway: None,
            mappings: Vec::new(),
            renew_timer: None,
            applied: AppliedHost::default(),
            host_gen: 0,
            host_task: done(),
            armed: None,
            streaming_client_id: None,
            launch_errors: HashMap::new(),
            pin_timer: None,
            rom_sets: HashMap::new(),
            rom_set_builds: HashMap::new(),
            last_seen_written: HashMap::new(),
            host_scan_running: false,
            host_scan_ended_at: None,
            runtimes: HashMap::new(),
            remote: Arc::new(RemoteLibrary {
                updated_at: iso(now),
                ..Default::default()
            }),
            remote_base: HashMap::new(),
            refreshing: None,
            refresh_timer: None,
            retry_timer: None,
            retry_ms: RETRY_FIRST_MS,
            offline_hosts: HashSet::new(),
            rebuild_timer: None,
            remote_achievements_timer: None,
            next_job: 0,
            offer_saves: HashMap::new(),
            first_start_lookup: None,
            passes: HashMap::new(),
            tabs_loaded: false,
            playtime_loaded: false,
            scores_sent: HashSet::new(),
            steam_achievements: HashMap::new(),
            igdb_verified: HashSet::new(),
            igdb_push_timer: None,
            igdb_edited_at: 0,
            igdb_seen_key,
            igdb_adopted_key: None,
            emu_holds: 0,
            emu_status: HashMap::new(),
            emu_running: false,
            emu_again: false,
            emu_abort: None,
            emu_host_id: None,
            emu_host_done: CancellationToken::new(),
            emu_timer: None,
            copied: HashSet::new(),
            failed_art: HashMap::new(),
            syncing: false,
            sync_again: false,
            media_jobs: HashMap::new(),
            updates_memory: None,
            updates_memory_save: done(),
            updates_run: None,
            updates_fetch: None,
            updates_held: HashMap::new(),
            updates_failure_shown: HashSet::new(),
            stream: None,
            stream_end_timer: None,
            moonlight_pairs: HashMap::new(),
            downloads: HashMap::new(),
            jobs: Vec::new(),
            unreachable_hosts: HashSet::new(),
            awaited_files: HashMap::new(),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------------------------------

struct Inner {
    /// Without `io`, which is taken out.
    deps: StreamingServiceDeps,
    io: StreamingIo,
    log: Logger,
    host_name: String,
    pairing: PinPairing,
    sunshine: Arc<dyn Sunshine>,
    moonlight: Arc<dyn Moonlight>,
    /// The Emulation folder sync (Settings > Streaming), both its host and client side.
    emulation_sync: Option<EmulationSync>,
    /// The Library tabs sync (Settings > Streaming), loaded by start().
    tabs_sync: Option<LibraryTabsSync>,
    /// The play time sync's cursors with each host (Settings > Streaming), loaded by start().
    playtime_state: Option<PlaytimeSyncState>,
    /// As a host: when its clients last played the store games it does not offer, passed on to its other clients
    /// (recency_relay.rs), beside the play time sync's file.
    recency_relay: RecencyRelay,
    /// ROM games' serials / ids for their texture packs, cached per file (disc_id.rs).
    game_ids: GameIdReader,
    waiter: WaitEndedFn,
    /// One IGDB login decision at a time (a host answering two clients, a refresh and a push at once).
    igdb_turn: tokio::sync::Mutex<()>,
    /// One build of the remote library at a time.
    rebuild_turn: ReentrantMutex<()>,
    /// The secrets and this PC's id are read: every call waits for that.
    ready_once: tokio::sync::OnceCell<()>,
    /// Cancelled once the hosts' saved game lists were read and the remote library built (start), or a refresh ran.
    offers_loaded: CancellationToken,
    /// Cancelled after the first refresh of the hosts' games this run (a download resumed after a restart waits for it).
    first_refresh: CancellationToken,
    /// Where the service's own tasks run: a listener may be called from a thread outside of it.
    handle: OnceLock<Handle>,
    state: Mutex<State>,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }

    fn store(&self) -> &dyn SecretsStore {
        &*self.io.secrets
    }

    fn now(&self) -> i64 {
        (self.io.now)()
    }

    fn settings(&self) -> Settings {
        self.deps.settings.get()
    }

    /// This PC's ROM folder, when one is set.
    fn roms_root(&self) -> Option<PathBuf> {
        let root = self.settings().library.roms_root;
        root.filter(|root| !root.is_empty()).map(PathBuf::from)
    }

    fn playtime_after_game_ms(&self) -> u64 {
        let playtime = self.deps.playtime.as_ref();
        playtime
            .and_then(|p| p.after_game_ms)
            .unwrap_or(PLAYTIME_AFTER_GAME_MS)
    }

    fn emulation_files_changed(&self, paths: Vec<String>) {
        if let Some(changed) = &self.deps.on_emulation_files_changed {
            changed(paths);
        }
    }

    /// Quitting, or the PC sleeps: nothing new starts.
    fn asleep(&self) -> bool {
        let st = self.state();
        st.disposed || st.suspended
    }

    // --- tasks --------------------------------------------------------------------------------------------------------

    fn runtime_handle(&self) -> Option<Handle> {
        if let Some(handle) = self.handle.get() {
            return Some(handle.clone());
        }
        let handle = Handle::try_current().ok()?;
        Some(self.handle.get_or_init(|| handle).clone())
    }

    fn spawn_task(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        let handle = self.runtime_handle();
        if handle.is_none() {
            self.log.error("streaming: no runtime to work on yet");
        }
        Some(handle?.spawn(crate::main_process::log_panic(self.log.clone(), task)))
    }

    fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        drop(self.spawn_task(task));
    }

    /// Runs `task` on its own, for any number of callers to wait for. A job that broke off answers the default.
    fn share_plain<T: Clone + Default + Send + Sync + 'static>(
        &self,
        task: impl std::future::Future<Output = T> + Send + 'static,
    ) -> Shared<BoxFuture<'static, T>> {
        match self.runtime_handle() {
            Some(handle) => {
                let running = spawn_awaited_on(&handle, task);
                async move { running.await.unwrap_or_default() }
                    .boxed()
                    .shared()
            }
            // Without a runtime it runs as it is waited for.
            None => task.boxed().shared(),
        }
    }

    fn share_done(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> SharedDone {
        self.share_plain(task)
    }

    /// As [`Inner::share_plain`], for a task that can fail.
    fn share<T: Clone + Send + Sync + 'static>(
        &self,
        task: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
    ) -> SharedJob<T> {
        let task = task.map(|result| result.map_err(|err| SharedError(Arc::new(err))));
        match self.runtime_handle() {
            Some(handle) => {
                let running = spawn_awaited_on(&handle, task);
                async move {
                    running
                        .await
                        .unwrap_or_else(|err| Err(SharedError(Arc::new(err.into()))))
                }
                .boxed()
                .shared()
            }
            None => task.boxed().shared(),
        }
    }

    /// Calls `then` after `ms` (`setTimeout`); not once the service is gone.
    fn after(self: &Arc<Self>, ms: u64, then: impl FnOnce(Arc<Inner>) + Send + 'static) -> Timer {
        let weak = Arc::downgrade(self);
        self.spawn_task(async move {
            sleep_ms(ms).await;
            if let Some(inner) = weak.upgrade() {
                then(inner);
            }
        })
    }

    // --- start --------------------------------------------------------------------------------------------------------

    /// Secrets and this PC's id first: every call waits for them. A failure here leaves an empty, in-memory state rather
    /// than a service that rejects everything.
    async fn ready(&self) {
        self.runtime_handle();
        self.ready_once
            .get_or_init(|| async {
                if let Err(err) = self.store().load().await {
                    self.log
                        .error_with("streaming secrets could not be read", err);
                }
                let identity = match self.load_identity().await {
                    Ok(identity) => identity,
                    Err(err) => {
                        self.log
                            .error_with("streaming identity could not be saved", err);
                        Uuid::new_v4().to_string()
                    }
                };
                self.state().identity = identity;
            })
            .await;
    }

    async fn load_identity(&self) -> anyhow::Result<String> {
        #[derive(Serialize)]
        struct Identity<'a> {
            id: &'a str,
        }
        let file = self.deps.data_dir.join("identity.json");
        let saved: Option<Value> = read_json(&file).await;
        let saved = saved.as_ref().and_then(|saved| saved.get("id")?.as_str());
        if let Some(id) = saved.filter(|id| HOST_ID.is_match(id)) {
            return Ok(id.to_string());
        }
        let id = Uuid::new_v4().to_string();
        tokio::fs::create_dir_all(&self.deps.data_dir).await?;
        tokio::fs::write(&file, serde_json::to_string_pretty(&Identity { id: &id })?).await?;
        Ok(id)
    }

    // --- status -------------------------------------------------------------------------------------------------------

    fn build_status(&self) -> StreamingStatus {
        let s = self.settings().streaming;
        let secrets = self.store().get();
        let pin = self.pairing.current();
        let locked = self.pairing.locked_until();
        let lan_addresses = (self.io.local_addresses)();
        let hosts = secrets.hosts.iter().map(|h| self.paired_host(h)).collect();
        let clients = secrets
            .clients
            .into_iter()
            .map(|c| PairedComputer {
                id: c.id,
                name: c.name,
                paired_at: c.paired_at,
                last_seen: c.last_seen,
                address: c.address,
            })
            .collect();
        let st = self.state();
        StreamingStatus {
            host: StreamingHostStatus {
                enabled: s.host_enabled,
                state: st.host.state,
                listening: st.server.is_some(),
                error: st.host.error.clone(),
                sunshine: st.sunshine_status.clone(),
                port_forwarding: st.host.port_forwarding.clone(),
                lan_addresses,
                port: st
                    .server
                    .as_ref()
                    .map_or(s.host_port, |server| i64::from(server.port())),
                pairing: pin.map(|pin| StreamingHostStatusPairing {
                    pin: pin.pin,
                    expires_at: iso(pin.expires_at),
                }),
                locked_until: locked.filter(|at| *at != 0).map(iso),
                clients,
                controller_driver: st.host.controller_driver,
                streaming: st.host.streaming.clone(),
            },
            client: StreamingClientStatus {
                moonlight: st.moonlight_status.clone(),
                hosts,
            },
        }
    }

    fn paired_host(&self, h: &StoredHost) -> PairedHost {
        let (rt, emulation_sync) = {
            let st = self.state();
            (
                st.runtimes.get(&h.id).cloned(),
                st.emu_status.get(&h.id).cloned(),
            )
        };
        let rt = rt.as_ref().map(|rt| rt.lock());
        let rt = rt.as_deref();
        PairedHost {
            id: h.id.clone(),
            name: h.name.clone(),
            paired_at: h.paired_at.clone(),
            last_seen: h.last_seen.clone(),
            address: rt.and_then(|rt| rt.preferred.clone()),
            online: rt.is_some_and(|rt| rt.online),
            lan_address: h.lan_address.clone(),
            wan_address: h.wan_address.clone(),
            port: i64::from(h.port),
            games: rt
                .and_then(|rt| rt.offer.as_ref())
                .map(|offer| offer.len() as i64),
            error: rt.and_then(|rt| rt.error.clone().or_else(|| rt.stream_error.clone())),
            emulation_sync,
        }
    }

    /// Status changes come in bursts (download progress, each start-up step): at most four events a second.
    fn emit_status(self: &Arc<Self>) {
        {
            let mut st = self.state();
            if st.disposed {
                return;
            }
            let at = Instant::now();
            let wait = st.last_status_at.map_or(Duration::ZERO, |last| {
                (last + Duration::from_millis(STATUS_THROTTLE_MS)).saturating_duration_since(at)
            });
            if !wait.is_zero() {
                if st.status_timer.is_none() {
                    let ms = wait.as_micros().div_ceil(1000) as u64;
                    st.status_timer = self.after(ms, |inner| {
                        {
                            let mut st = inner.state();
                            st.status_timer = None;
                            if st.disposed {
                                return;
                            }
                            st.last_status_at = Some(Instant::now());
                        }
                        inner.show_status();
                    });
                }
                return;
            }
            st.last_status_at = Some(at);
        }
        self.show_status();
    }

    fn show_status(&self) {
        let status = self.build_status();
        self.deps.events.emit(PlayOutEvent::StreamingStatus(status));
    }

    fn runtime(&self, id: &str) -> Arc<Mutex<HostRuntime>> {
        let mut st = self.state();
        st.runtimes.entry(id.to_string()).or_default().clone()
    }

    /// Whether the host answered when it was last asked.
    fn is_online(&self, id: &str) -> bool {
        let rt = self.state().runtimes.get(id).cloned();
        rt.is_some_and(|rt| rt.lock().online)
    }

    fn stored_host(&self, id: &str) -> Option<StoredHost> {
        self.store().get().hosts.into_iter().find(|h| h.id == id)
    }
}

/// Sunshine's password, kept with the other secrets.
struct SunshinePassword(Arc<dyn SecretsStore>);

#[async_trait]
impl SecretSlot for SunshinePassword {
    async fn get(&self) -> anyhow::Result<Option<String>> {
        Ok(self.0.get().sunshine_password)
    }

    async fn set(&self, value: &str) -> anyhow::Result<()> {
        let value = value.to_string();
        self.0
            .update(Box::new(move |d| d.sunshine_password = Some(value)))
            .await
    }
}

/// `given` with the real ones in the places it leaves out.
fn real_io(given: PartialStreamingIo, deps: &StreamingServiceDeps) -> StreamingIo {
    let log = &deps.log;
    StreamingIo {
        secrets: given.secrets.unwrap_or_else(|| {
            let file = deps.data_dir.join("secrets.json");
            Arc::new(create_secrets_store(file, log.clone(), None))
        }),
        certificate: given.certificate.unwrap_or_else(|| {
            Arc::new(|dir: PathBuf| async move { ensure_host_certificate(dir).await }.boxed())
        }),
        create_host_server: given
            .create_host_server
            .unwrap_or_else(|| Arc::new(create_host_server)),
        create_discovery_responder: given
            .create_discovery_responder
            .unwrap_or_else(|| Arc::new(create_discovery_responder)),
        discover_hosts: given
            .discover_hosts
            .unwrap_or_else(|| Arc::new(|options| discover_hosts(options).boxed())),
        create_stream_launch_server: given
            .create_stream_launch_server
            .unwrap_or_else(|| Arc::new(create_stream_launch_server)),
        ensure_launch_token: given.ensure_launch_token.unwrap_or_else(|| {
            Arc::new(|file: PathBuf| async move { ensure_stream_launch_token(file).await }.boxed())
        }),
        upnp: given.upnp.unwrap_or_else(|| {
            with_nat_pmp_fallback(
                create_upnp_client(UpnpDeps {
                    log: Some(log.clone()),
                    ..Default::default()
                }),
                create_nat_pmp_client(NatPmpDeps {
                    create_socket: None,
                    gateways: None,
                    log: Some(log.clone()),
                }),
                Some(log.clone()),
            )
        }),
        create_sunshine: given
            .create_sunshine
            .unwrap_or_else(|| Arc::new(create_sunshine)),
        create_moonlight: given
            .create_moonlight
            .unwrap_or_else(|| Arc::new(create_moonlight)),
        host_client: given
            .host_client
            .unwrap_or_else(|| Arc::new(create_host_client(HostClientDeps::default()))),
        local_addresses: given
            .local_addresses
            .unwrap_or_else(|| Arc::new(|| local_ipv4_addresses(None))),
        internal_client: given
            .internal_client
            .unwrap_or_else(|| Arc::new(|gateway: &str| pick_internal_client(gateway, None))),
        now: given
            .now
            .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
        public_ip: given
            .public_ip
            .unwrap_or_else(|| Arc::new(|| lookup_public_ip().boxed())),
        streaming_after_ms: given.streaming_after_ms.unwrap_or(4_000),
        new_pin: given.new_pin.unwrap_or_else(|| Arc::new(new_pin)),
        sleep: given
            .sleep
            .unwrap_or_else(|| Arc::new(|ms| sleep_ms(ms).boxed())),
    }
}

/// The streaming service (see the top of this file); its methods are in `api.rs`.
#[derive(Clone)]
pub struct StreamingService {
    inner: Arc<Inner>,
}

pub fn create_streaming_service(mut deps: StreamingServiceDeps) -> StreamingService {
    let io = real_io(deps.io.take().unwrap_or_default(), &deps);
    let log = deps.log.clone();
    let named = deps.host_name.clone().unwrap_or_else(os_hostname);
    let host_name = Some(js_slice(&named, 64))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "PlayOut PC".to_string());
    let igdb_key = client::igdb_pair_key(&deps.settings.get());
    let state = State::new(igdb_key, (io.now)());

    let inner = Arc::new_cyclic(|weak: &Weak<Inner>| {
        let sunshine = (io.create_sunshine)(SunshineDeps {
            secret: Some(Arc::new(SunshinePassword(io.secrets.clone()))),
            on_status: Some(Arc::new({
                let weak = weak.clone();
                move |status| {
                    if let Some(inner) = weak.upgrade() {
                        inner.state().sunshine_status = status;
                        inner.emit_status();
                    }
                }
            })),
            on_exit: Some(Arc::new({
                let weak = weak.clone();
                move || {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    // The stream ended with the Sunshine that carried it. Its launcher usually dies with it and the pipe
                    // closes; one that outlives it would keep this PC "streaming" (busy for every other client, no
                    // Emulation sync) for good. So the launcher is dropped like a viewer that left (the game closes) and
                    // the stream is forgotten now.
                    let (streaming, pipe) = {
                        let st = inner.state();
                        (st.streaming_client_id.is_some(), st.pipe.clone())
                    };
                    if streaming {
                        inner
                            .log
                            .warn("Sunshine closed during a stream: ending the stream");
                    }
                    if let Some(pipe) = pipe {
                        pipe.drop_client();
                    }
                    inner.clear_streaming();
                }
            })),
            ..SunshineDeps::new(deps.data_dir.join("sunshine"), log.clone())
        });
        let moonlight = (io.create_moonlight)(MoonlightDeps {
            root: deps.data_dir.join("moonlight"),
            log: log.clone(),
            spawn: None,
            fetch: None,
            tool: None,
            on_status: Some(Arc::new({
                let weak = weak.clone();
                move |status| {
                    if let Some(inner) = weak.upgrade() {
                        inner.state().moonlight_status = status;
                        inner.emit_status();
                    }
                }
            })),
        });
        let emulation_sync = deps.emulation_dir.is_some().then(|| {
            create_emulation_sync(EmulationSyncDeps {
                state_dir: deps.data_dir.join("emulation-sync"),
                log: log.clone(),
                now: None,
                settle_ms: None,
                free_bytes: None,
            })
        });
        let tabs_sync = deps.library_tabs.as_ref().map(|tabs| {
            let weak = weak.clone();
            create_library_tabs_sync(LibraryTabsSyncDeps {
                file: tabs.file.clone(),
                settings: deps.settings.clone(),
                apply: tabs.apply.clone(),
                device_id: Arc::new(move || {
                    let inner = weak.upgrade();
                    inner.map_or_else(String::new, |inner| inner.state().identity.clone())
                }),
                log: log.clone(),
                now: Some(io.now.clone()),
            })
        });
        let playtime = deps
            .playtime
            .as_ref()
            .filter(|_| sync::library_has_sessions(&*deps.library));
        let playtime_state = playtime.map(|playtime| {
            create_playtime_sync_state(CreatePlaytimeSyncStateOptions {
                file: playtime.file.clone(),
                log: log.clone(),
            })
        });
        let recency_relay = create_recency_relay(CreateRecencyRelayOptions {
            file: deps
                .playtime
                .as_ref()
                .map(|playtime| playtime.file.with_file_name("recency-relay.json")),
            log: log.clone(),
        });
        let launcher = deps.launcher.clone();
        Inner {
            log: log.clone(),
            host_name,
            pairing: create_pin_pairing(PinPairingOptions {
                now: Some(io.now.clone()),
                ..Default::default()
            }),
            sunshine,
            moonlight,
            emulation_sync,
            tabs_sync,
            playtime_state,
            recency_relay,
            game_ids: create_game_id_reader(deps.read_chd.clone(), Some(io.now.clone())),
            waiter: session_end_waiter(SessionEndSources {
                events: deps.events.clone(),
                running: Arc::new(move || launcher.running().map(|running| running.game_id)),
            }),
            igdb_turn: tokio::sync::Mutex::new(()),
            rebuild_turn: ReentrantMutex::new(()),
            ready_once: tokio::sync::OnceCell::new(),
            offers_loaded: CancellationToken::new(),
            first_refresh: CancellationToken::new(),
            handle: OnceLock::new(),
            state: Mutex::new(state),
            deps,
            io,
        }
    });

    let weak = Arc::downgrade(&inner);
    let off = inner
        .deps
        .settings
        .on_change(Arc::new(move |next: &Settings| {
            if let Some(inner) = weak.upgrade() {
                inner.note_settings_igdb(next);
            }
        }));
    inner.keep(off);
    inner.deps.install_queue.register(
        InstallQueueEntryKind::HostRom,
        Arc::new(HostRomRunner(Arc::downgrade(&inner))),
    );
    // Read now when there is a runtime to read on, else at the first call.
    if inner.runtime_handle().is_some() {
        let reading = inner.clone();
        inner.spawn(async move { reading.ready().await });
    }
    StreamingService { inner }
}
