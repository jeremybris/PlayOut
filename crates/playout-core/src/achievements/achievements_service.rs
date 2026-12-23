// Achievements for the whole library (ARCHITECTURE.md §4.10): Steam games from the Steam Web API, ROMs from
// RetroAchievements. Steam games are read in the background once when they join the library and again only after
// they were played since their last read (the Steam scan below); a pass after every ROM scan fills the ROMs. The
// counts show on the cards and the game detail screen; a game's full list is fetched when it is opened.
//
// PORT-NOTE: the TS service was one closure over some forty `let` variables. Here they are the fields of `State`
// (one lock, never held across an await), the scan records are the shared tables of scan_scheduler.rs (locked between
// awaits only), and everything TS started without awaiting (`void x()`) is a tokio task: the service is made and used
// inside a tokio runtime.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{SecondsFormat, TimeZone, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::{IndexMap, IndexSet};
use parking_lot::{Mutex, MutexGuard};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use playout_shared::api::Unsubscribe;
use playout_shared::ra_consoles::{ra_console_for, ra_hash_trusted, RA_CONSOLE, RA_NONE};
use playout_shared::recomp_play::{recomp_achievements_for, RECOMP_ACHIEVEMENTS_SOURCE};
use playout_shared::steam_achievements::{
    known_without_steam_achievements, STEAM_ACHIEVEMENTS_NONE, STEAM_ACHIEVEMENTS_SOURCE,
};
use playout_shared::store_achievements::{
    epic_sandbox_of, store_achievements_source, EPIC_ACHIEVEMENTS_SOURCE, GOG_ACHIEVEMENTS_SOURCE,
    STORE_ACHIEVEMENTS_NONE,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    AchievementsInfo, Game, GameMetadata, GameMetadataAchievements, LibraryChangedPayload,
    LibraryChangedReason, PlayOutEvent, RetroAchievementsStatus, RetroAchievementsStatusState,
    SourceId,
};

use crate::events::EventBus;
use crate::i18n::{main_language, t_main};
use crate::logger::Logger;
use crate::recomp::achievements::RecompAchievementsReader;
use crate::scrapers::http::HttpError;
use crate::scrapers::steam_store::{describe_error, steam_app_id_of};
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};
use crate::store::settings_store::SettingsStore;
use crate::streaming::remote_library::RemoteRetroAnswer;

use super::epic::{
    epic_store_url, read_epic_achievements, EpicCredentialFn, EpicRead, EpicReadDeps,
};
pub use super::gog::GogAccountFn;
use super::gog::{
    forget_gog_tokens, read_gog_achievements, GogAuthError, GogPriority, GogRead, GogReadDeps,
};
use super::ra_hash::{can_hash, match_title, ra_hash_rom};
use super::retroachievements::{
    ra_completion_progress, ra_game_list, ra_game_progress, ra_profile, ra_ready,
    ra_recently_played, CallOptions, RaAuthError, RaCredentials, RaGame, RaProfile, RaProgress,
    RaRecentGame,
};
use super::scan_scheduler::{
    asked_wait, create_scan_record, create_scan_runner, date_parse_ms, fail_entries,
    last_session_times, played_after, read_entry, scan_due, shared_failure, unpark,
    CreateScanRecordOptions, ScanEntries, ScanEntry, ScanEntryLike, ScanRecord, ScanRunner,
    ScanRunnerOptions, ScanTable,
};
use super::steam::{
    steam_achievement_count, steam_achievements_progress, steam_game_achievements, SteamAuthError,
    SteamCredential, SteamKeyCredential, SteamProgress, KEY_PROGRESS_BATCH, PROGRESS_BATCH,
};
use super::store_scan::{
    create_store_scan, StoreAchievementsProvider, StoreRead, StoreReadPriority, StoreScan,
    StoreScanCounts, StoreScanCountsExtra, StoreScanDeps,
};

/// A game's list is fetched again after this long.
const LIVE_TTL_MS: i64 = 10 * 60 * 1000;
/// RetroAchievements game lists (with hashes) are refreshed weekly; new sets appear slowly.
const RA_LIST_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// A cached list counts as whole (a ROM missing from it has no achievements) only this fresh: a set published since may
/// have the ROM's hash.
const RA_LIST_WHOLE_MS: i64 = 24 * 60 * 60 * 1000;
/// The Steam scan waits this long after the app starts before its first pass (the start-up work goes first).
const STEAM_START_DELAY_MS: i64 = 60 * 1000;
/// Library changes and play sessions settle this long before the Steam scan looks at them.
const STEAM_KICK_DELAY_MS: i64 = 5 * 1000;
/// Between two one-game Steam requests of the scan: a few a second at most.
const STEAM_SCAN_GAP_MS: i64 = 400;
/// The store scans (GOG, Epic) start after the Steam scan's start-up wait. No extra wait between two games: gog.rs and
/// epic.rs already pace every request of their store (about one a second, a page open's first).
const STORE_START_DELAY_MS: i64 = 90 * 1000;
const STORE_SCAN_GAP_MS: i64 = 0;
/// A failed Steam scan step waits this long, doubled each failure in a row (scan_scheduler.rs).
const STEAM_BACKOFF_MS: i64 = 2 * 60 * 1000;
/// The one-game reads of a pass write their marks and the record this often (games, or ms), not after every game.
const STEAM_FLUSH_EVERY: usize = 25;
const STEAM_FLUSH_MS: i64 = 5 * 1000;
/// A paired PC's read with the same answer this close after this PC's own is not taken (an echo, not news).
const ECHO_WINDOW_MS: i64 = 10 * 60 * 1000;
/// A page open's keyless check that found achievements is not repeated for this long (unless the game is played).
const KEYLESS_CHECK_TTL_MS: i64 = 6 * 60 * 60 * 1000;
/// A Settings edit settles before the account is checked again.
const RA_SETTINGS_DELAY_MS: i64 = 800;
/// RetroAchievements: a ROM scan or a play session settles this long before the scan looks at it.
const RA_KICK_DELAY_MS: i64 = 5 * 1000;
/// A failed RetroAchievements step waits this long, doubled each failure in a row (scan_scheduler.rs).
const RA_BACKOFF_MS: i64 = 2 * 60 * 1000;
/// The start-up read of the installed recompilations' achievements waits this long (the start-up work goes first).
const RECOMP_START_DELAY_MS: i64 = 30 * 1000;
/// This PC's ROMs are hashed for its paired clients this long after the app starts (the start-up work goes first).
const RA_HASH_START_DELAY_MS: i64 = 60 * 1000;
/// A ROM file that could not be read for its hash is tried again after this long.
const HASH_RETRY_MS: i64 = 6 * 60 * 60 * 1000;
/// Hashed ROMs are checked for a changed file (size, date) at most this often; new ROMs are hashed on every pass.
const HASH_RECHECK_MS: i64 = 60 * 60 * 1000;
/// Up to this many games are read one request each; more take the one completion-progress request instead.
const RA_PER_GAME_MAX: usize = 5;
/// The `metadata.sources` key of a ROM's RetroAchievements game id.
pub const RA_SOURCE: &str = "retroachievements";

pub struct AchievementsDeps {
    pub settings: Arc<SettingsStore>,
    pub library: Arc<LibraryService>,
    pub events: Arc<EventBus>,
    pub log: Logger,
    /// RetroAchievements' game lists and the ROM hash cache live in `<cacheDir>`, and so does the Steam scan's record
    /// (steam-scans.json: when each Steam game was last read).
    pub cache_dir: PathBuf,
    /// A game is running: the Steam scan holds its requests until it ends.
    pub game_running: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Whether this PC's ROMs are hashed for paired clients (it hosts: Settings > Streaming). Default: yes. A ROM is
    /// still hashed when this PC's own RetroAchievements account matches it.
    pub hash_for_clients: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// `AchievementsOptions.steamProgress` (TS: `typeof steamAchievementsProgress`).
pub type SteamProgressFn = Arc<
    dyn Fn(
            Vec<i64>,
            SteamCredential,
        ) -> BoxFuture<'static, anyhow::Result<IndexMap<i64, SteamProgress>>>
        + Send
        + Sync,
>;
/// `AchievementsOptions.steamGame` (TS: `typeof steamGameAchievements`).
pub type SteamGameFn = Arc<
    dyn Fn(i64, SteamCredential) -> BoxFuture<'static, anyhow::Result<Option<AchievementsInfo>>>
        + Send
        + Sync,
>;
/// `AchievementsOptions.steamCount` (TS: `typeof steamAchievementCount`).
pub type SteamCountFn =
    Arc<dyn Fn(i64) -> BoxFuture<'static, anyhow::Result<Option<i64>>> + Send + Sync>;
/// `AchievementsOptions.raProfile` (TS: `typeof raProfile`; the service never passes its call options).
pub type RaProfileFn = Arc<
    dyn Fn(RaCredentials) -> BoxFuture<'static, anyhow::Result<Option<RaProfile>>> + Send + Sync,
>;
/// `AchievementsOptions.raGameList` (TS: `typeof raGameList`).
pub type RaGameListFn = Arc<
    dyn Fn(u32, RaCredentials) -> BoxFuture<'static, anyhow::Result<Vec<RaGame>>> + Send + Sync,
>;
/// `AchievementsOptions.raCompletion` (TS: `typeof raCompletionProgress`).
pub type RaCompletionFn =
    Arc<dyn Fn(RaCredentials) -> BoxFuture<'static, anyhow::Result<Vec<RaProgress>>> + Send + Sync>;
/// `AchievementsOptions.raGame` (TS: `typeof raGameProgress`).
pub type RaGameFn = Arc<
    dyn Fn(i64, RaCredentials) -> BoxFuture<'static, anyhow::Result<Option<AchievementsInfo>>>
        + Send
        + Sync,
>;
/// `AchievementsOptions.raRecent` (TS: `typeof raRecentlyPlayed`; the service never passes a count).
pub type RaRecentFn = Arc<
    dyn Fn(RaCredentials) -> BoxFuture<'static, anyhow::Result<Vec<RaRecentGame>>> + Send + Sync,
>;
/// `AchievementsOptions.hashRom` (TS: `typeof raHashRom`).
pub type HashRomFn =
    Arc<dyn Fn(PathBuf, u32) -> BoxFuture<'static, anyhow::Result<Option<String>>> + Send + Sync>;
/// `AchievementsOptions.gogRead` / `epicRead`: one store game's achievements by the store's id.
pub type StoreReadFn = Arc<
    dyn Fn(String, StoreReadPriority) -> BoxFuture<'static, anyhow::Result<StoreRead>>
        + Send
        + Sync,
>;

/// Network calls, injectable for tests.
#[derive(Clone, Default)]
pub struct AchievementsOptions {
    pub steam_progress: Option<SteamProgressFn>,
    pub steam_game: Option<SteamGameFn>,
    pub steam_count: Option<SteamCountFn>,
    pub ra_profile: Option<RaProfileFn>,
    pub ra_game_list: Option<RaGameListFn>,
    pub ra_completion: Option<RaCompletionFn>,
    pub ra_game: Option<RaGameFn>,
    pub ra_recent: Option<RaRecentFn>,
    /// How long kickRetro waits for more changes.
    pub ra_kick_delay_ms: Option<i64>,
    /// The first wait after a failed RetroAchievements step.
    pub ra_backoff_ms: Option<i64>,
    /// The first hashing of this PC's ROMs for its clients after start (0: at the first RetroAchievements pass).
    pub ra_hash_start_delay_ms: Option<i64>,
    /// The start-up read of installed recompilations without counts yet waits this long (0: none).
    pub recomp_start_delay_ms: Option<i64>,
    pub hash_rom: Option<HashRomFn>,
    pub settings_delay_ms: Option<i64>,
    /// The Steam scan's first pass after start (0: none until syncSteam or kickSteam).
    pub steam_start_delay_ms: Option<i64>,
    /// How long kickSteam waits for more changes.
    pub steam_kick_delay_ms: Option<i64>,
    /// Between two one-game Steam requests of the scan.
    pub steam_scan_gap_ms: Option<i64>,
    /// The first wait after a failed Steam scan step.
    pub steam_backoff_ms: Option<i64>,
    /// One GOG game's achievements (tests; default: gog.rs with the GOG account).
    pub gog_read: Option<StoreReadFn>,
    /// One Epic game's achievements (tests; default: epic.rs with the Epic account).
    pub epic_read: Option<StoreReadFn>,
    /// The store scans' first pass after start (0: none until syncStore or kick).
    pub store_start_delay_ms: Option<i64>,
    /// Between two one-game store requests.
    pub store_scan_gap_ms: Option<i64>,
}

/// The signed-in Steam account's credential; `refresh` mints a new access token first.
pub type SteamAccountCredential =
    Arc<dyn Fn(bool) -> BoxFuture<'static, anyhow::Result<Option<SteamCredential>>> + Send + Sync>;
/// The signed-in Epic account; `refresh`: a new access token first (useEpicAccount).
pub type EpicAccountFn = EpicCredentialFn;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct HashCacheEntry {
    size: u64,
    mtime_ms: f64,
    console_id: u32,
    hash: Option<String>,
    /// Reading the file failed then (locked, a sleeping drive): not tried again for HASH_RETRY_MS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed_at: Option<i64>,
}

/// A console's games with achievements; `whole` while the list is fresh enough that a ROM missing from it has none.
/// `failed`: its download failed (the games are an older list's, or none); `fetchedAt`: when the list was downloaded
/// (0: none).
#[derive(Clone)]
struct ConsoleList {
    games: Arc<Vec<RaGame>>,
    whole: bool,
    failed: bool,
    fetched_at: i64,
}

/// What matching found: the ROMs' games, and the ROMs that could not be told (their console's list failed).
#[derive(Default)]
struct MatchResult {
    matches: IndexMap<String, RaGame>,
    /// Not matched because the console's list could not be downloaded: matched again later, not recorded as read.
    unsure: IndexSet<String>,
    /// When the list each ROM was matched against was downloaded.
    list_at: HashMap<String, i64>,
    /// A game started meanwhile (`stopIf`): the rest is matched once it ends.
    stopped: bool,
}

fn is_rom(g: &Game) -> bool {
    g.source == SourceId::Rom && g.rom_path.as_deref().is_some_and(|p| !p.is_empty())
}

/// A paired host's game (streaming remote_library.rs remote_game_id).
fn is_remote_id(id: &str) -> bool {
    id.starts_with("remote:")
}

fn source_of<'a>(game: &'a Game, key: &str) -> Option<&'a str> {
    game.metadata
        .sources
        .as_ref()
        .and_then(|sources| sources.get(key))
        .map(String::as_str)
}

/// JS truthiness of `game.metadata.sources?.[key]`.
fn has_source(game: &Game, key: &str) -> bool {
    source_of(game, key).is_some_and(|v| !v.is_empty())
}

/// A paired host's ROM this PC matches with its own RetroAchievements account: a ROM of a system RetroAchievements
/// covers whose counts are not the host's recompilation's. A host ROM card without a file (`downloadable` false: the
/// host's recompilation-only card, or a disc image the host deleted once its recompilation played, remote_library.rs
/// noRomFile) plays a recompilation, not the ROM, so RetroAchievements' sets do not apply to it: the host's counts stay.
pub fn is_remote_rom(g: &Game) -> bool {
    g.remote.as_ref().is_some_and(|remote| remote.downloadable)
        && g.source == SourceId::Rom
        && !has_source(g, RECOMP_ACHIEVEMENTS_SOURCE)
        && ra_console_for(&g.platform_id).is_some()
}

/// A ROM to match: one of this PC's (hashed from its file) or a paired host's (its hash from the host's offer).
#[derive(Debug, Clone)]
struct RomCandidate {
    id: String,
    platform_id: String,
    title: String,
    /// This PC's file, hashed when matched.
    path: Option<String>,
    /// The hash known already (a host's ROM: `Some(None)` when the host sent none, so only titles match).
    hash: Option<Option<String>>,
    /// The file's name without its extension, and the extension (lower case, with the dot).
    file: String,
    ext: String,
}

/// Node's `path.extname` of a file name (no directory part): from the last dot, unless that dot starts the name or
/// the name is "..".
fn extname(name: &str) -> &str {
    match name.rfind('.') {
        Some(dot) if dot > 0 && name != ".." => &name[dot..],
        _ => "",
    }
}

/// Node's `path.basename`: what follows the last separator (trailing ones dropped); `\` separates on Windows only.
fn basename(path: &str) -> &str {
    let is_sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let trimmed = path.trim_end_matches(is_sep);
    trimmed.rsplit(is_sep).next().unwrap_or("")
}

/// The last part of a ROM's external id (`<system>/<relative path>`, either separator).
fn external_name(external_id: &str) -> &str {
    external_id.rsplit(['\\', '/']).next().unwrap_or("")
}

fn split_name(name: &str) -> (String, String) {
    let ext = extname(name);
    let file = if ext.is_empty() {
        name
    } else {
        &name[..name.len() - ext.len()]
    };
    (file.to_string(), ext.to_lowercase())
}

fn local_candidate(game: &Game) -> RomCandidate {
    let path = game.rom_path.clone().filter(|p| !p.is_empty());
    let name = match &path {
        Some(path) => basename(path),
        None => external_name(&game.external_id),
    };
    let (file, ext) = split_name(name);
    RomCandidate {
        id: game.id.clone(),
        platform_id: game.platform_id.clone(),
        title: game.title.clone(),
        path,
        hash: None,
        file,
        ext,
    }
}

fn remote_candidate(game: &Game) -> RomCandidate {
    let (file, ext) = split_name(external_name(&game.external_id));
    RomCandidate {
        id: game.id.clone(),
        platform_id: game.platform_id.clone(),
        title: game.title.clone(),
        path: None,
        hash: Some(game.remote.as_ref().and_then(|r| r.ra_hash.clone())),
        file,
        ext,
    }
}

/// What a ROM was matched from: another file (or host hash) since = matched again.
fn from_of(c: &RomCandidate) -> String {
    match &c.path {
        Some(path) => path.clone(),
        None => format!(
            "{}|{}|{}{}",
            c.platform_id,
            c.hash.clone().flatten().unwrap_or_default(),
            c.file,
            c.ext
        ),
    }
}

/// Unlocked / total as the cards hold them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counts {
    unlocked: i64,
    total: i64,
}

fn clamp_counts(unlocked: i64, total: i64) -> Counts {
    Counts {
        unlocked: unlocked.max(0).min(total),
        total,
    }
}

/// A ROM's line in ra-scans.json (scan_scheduler.rs ScanEntry).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct RaScanEntry {
    #[serde(flatten)]
    scan: ScanEntry,
    /// The RetroAchievements user (lower case) it was read with; another one = never read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    /// What it was matched from (from_of).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    /// The RetroAchievements game it matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ra_id: Option<i64>,
    /// RetroAchievements has no achievements for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    none: Option<bool>,
    /// Matched with no game and no "none": when the console's list it was matched against was downloaded. A newer list
    /// in hand since (downloaded for another ROM, or a page open) makes it due again (a set may have been added).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    list_at: Option<i64>,
    /// A paired host's ROM: this account's counts (this PC's own ROMs keep theirs on the card).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unlocked: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total: Option<i64>,
}

impl AsRef<ScanEntry> for RaScanEntry {
    fn as_ref(&self) -> &ScanEntry {
        &self.scan
    }
}

impl AsMut<ScanEntry> for RaScanEntry {
    fn as_mut(&mut self) -> &mut ScanEntry {
        &mut self.scan
    }
}

struct RomFound {
    ra_id: i64,
    counts: Option<Counts>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetroMode {
    Full,
    Due,
}

/// A paired host's ROM as this PC's RetroAchievements account sees it (streaming-service rebuild).
pub type RemoteRetroCounts = RemoteRetroAnswer;

/// A paired host's ROM's list as this PC's RetroAchievements account reads it (getRemote).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind")]
pub enum RemoteRomRead {
    #[serde(rename = "list")]
    List { info: AchievementsInfo },
    /// This PC cannot read it (not signed in, not a ROM it matches, unknown to RetroAchievements): the host's list.
    #[serde(rename = "host")]
    Host,
    /// This PC's account found it has no achievements (its card shows none either).
    #[serde(rename = "none")]
    None,
}

/// The paired hosts' games (the streaming service is created after this one).
#[async_trait]
pub trait RemoteGamesSource: Send + Sync {
    async fn games(&self) -> anyhow::Result<Vec<Game>>;
    /// How many hosts are paired (0: none, so an empty games list is final). `None`: this source cannot tell (TS: the
    /// method is optional).
    async fn paired_hosts(&self) -> Option<anyhow::Result<i64>> {
        None
    }
    /// This PC's counts of the hosts' ROMs changed: the remote library is shown again.
    fn changed(&self);
}

/// `SteamRead.kind`: counts, no achievements ('none'), or achievements this account has no progress in ('empty').
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SteamReadKind {
    #[serde(rename = "counts")]
    Counts,
    #[serde(rename = "none")]
    None,
    #[serde(rename = "empty")]
    Empty,
}

impl SteamReadKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SteamReadKind::Counts => "counts",
            SteamReadKind::None => "none",
            SteamReadKind::Empty => "empty",
        }
    }
}

impl std::str::FromStr for SteamReadKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "counts" => Ok(SteamReadKind::Counts),
            "none" => Ok(SteamReadKind::None),
            "empty" => Ok(SteamReadKind::Empty),
            other => Err(anyhow::anyhow!("unknown Steam read kind {other}")),
        }
    }
}

/// One Steam scan answer as paired PCs share it: the game (`steam:<app id>` on both PCs), the app id it was read by,
/// when (epoch ms), and what Steam said: counts, no achievements ('none'), or achievements this account has no
/// progress in ('empty').
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamRead {
    pub game_id: String,
    pub app_id: i64,
    pub at: i64,
    pub kind: SteamReadKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlocked: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
}

/// What `steam_reads` answers: the reads, and `upTo`: the stamp to ask "after" next time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamReads {
    pub reads: Vec<SteamRead>,
    pub up_to: i64,
}

/// A Steam game's line in steam-scans.json: when the Steam scan last read it (scan_scheduler.rs ScanEntry).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SteamScanEntry {
    #[serde(flatten)]
    scan: ScanEntry,
    /// Steam's playtime (minutes) then: more since = played through Steam since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store_minutes: Option<i64>,
    /// The app id it was read by (another one since = a new match, read again).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    app_id: Option<i64>,
    /// Steam said then that the game has no achievements (the mark is put back if a new match dropped it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    none: Option<bool>,
    /// When this PC wrote the read (steam_stamp, this PC's clock, never twice the same): what paired PCs ask "newer
    /// than", so a read saved after an exchange, or taken from one PC to pass on to another, still goes. `at` stays
    /// the read's own time (newer wins, when the game is next due).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changed_at: Option<i64>,
    /// That read followed a PlayOut session: Steam's playtime growing next only catches up with that session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_session: Option<bool>,
    /// When a pass asked for its counts and got none; Steam's own list is still to be asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    count_only_at: Option<i64>,
    /// When Steam's own list (no credential) was read for the installed game while no Steam credential worked, and it
    /// listed achievements (or the store did not know the app): not asked again that way. Its counts are still read
    /// once a credential works (`at` is not set by this).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keyless_at: Option<i64>,
    /// That keyless read listed achievements (not just "the store did not know the app").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keyless_listed: Option<bool>,
}

impl AsRef<ScanEntry> for SteamScanEntry {
    fn as_ref(&self) -> &ScanEntry {
        &self.scan
    }
}

impl AsMut<ScanEntry> for SteamScanEntry {
    fn as_mut(&mut self) -> &mut ScanEntry {
        &mut self.scan
    }
}

// --- small helpers ----------------------------------------------------------------

#[cfg(test)]
thread_local! {
    // Per thread: every `#[tokio::test]` (current-thread runtime) runs on its own thread.
    static CLOCK_FOR_TESTS: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Fix the service's `Date.now()` for the tests of the calling thread (`vi.spyOn(Date, 'now').mockReturnValue(ms)`);
/// `None` puts the real clock back.
#[cfg(test)]
pub(super) fn set_clock_for_tests(now: Option<i64>) {
    CLOCK_FOR_TESTS.with(|clock| clock.set(now));
}

/// `Date.now()`.
fn now_ms() -> i64 {
    #[cfg(test)]
    if let Some(now) = CLOCK_FOR_TESTS.with(std::cell::Cell::get) {
        return now;
    }
    Utc::now().timestamp_millis()
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `new Date(ms).toISOString()`.
fn iso_of(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

async fn pause(ms: i64) {
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms as u64)).await;
    }
}

/// JS `Number(text)` when that gives a positive integer (a RetroAchievements game id kept in `metadata.sources`).
fn positive_integer(text: Option<&str>) -> Option<i64> {
    let text = text?.trim();
    let n = if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).ok()? as f64
    } else {
        // Rust also reads "inf" and "nan", which JS does not: neither is a finite number, so both are refused below.
        text.parse::<f64>().ok()?
    };
    (n.is_finite() && n.fract() == 0.0 && n > 0.0 && n < 9.0e15).then_some(n as i64)
}

/// JS `String(value)` of a value of `game.extra`, as far as a store id can be one.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.to_string(),
            None => match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f.abs() < 1.0e21 => format!("{f:.0}"),
                _ => n.to_string(),
            },
        },
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_string(),
        Value::Array(_) | Value::Object(_) => "[object Object]".to_string(),
    }
}

/// A failure many waiters share (a console's list download, a host ROM's read): the first error, kept for all.
#[derive(Debug, Clone)]
struct SharedError(Arc<anyhow::Error>);

impl SharedError {
    fn new(err: anyhow::Error) -> Self {
        SharedError(Arc::new(err))
    }

    /// The failure as each waiter gets it. TS gave them all the one error object: a failure callers tell apart by its
    /// type (an HttpError's status, a refused key) keeps that type here.
    fn into_error(self) -> anyhow::Error {
        if let Some(http) = self.0.downcast_ref::<HttpError>() {
            return http.clone().into();
        }
        if let Some(auth) = self.0.downcast_ref::<RaAuthError>() {
            return auth.clone().into();
        }
        anyhow::Error::new(self)
    }
}

impl std::fmt::Display for SharedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", describe_error(&self.0))
    }
}

impl std::error::Error for SharedError {}

fn is_ra_auth_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<RaAuthError>().is_some()
}

fn is_steam_auth_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<SteamAuthError>().is_some()
}

/// Runs `f` when dropped (TS: `finally`), also when the task around it is cancelled or panics.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// `stats.mtimeMs` as Node computes it (seconds and nanoseconds apart): rom-hashes.json of an existing install holds
/// Node's numbers, and all the nanoseconds in one f64 round to another one for a good part of the files.
fn mtime_ms(meta: &std::fs::Metadata) -> Option<f64> {
    let ms = |d: Duration| d.as_secs() as f64 * 1000.0 + f64::from(d.subsec_nanos()) / 1.0e6;
    let modified = meta.modified().ok()?;
    Some(match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => ms(after),
        Err(before) => -ms(before.duration()),
    })
}

/// Whether a file's time is the one in the hash cache.
///
/// PORT-NOTE: TS compared with `===`. serde_json reads some numbers of this size back one rounding step (0.00024 ms)
/// off what was written, and the ROM would be hashed again on every start: a difference under a microsecond is none.
fn same_mtime(known: f64, now: f64) -> bool {
    (known - now).abs() < 0.001
}

// --- the JSON writer --------------------------------------------------------------

type WriteDone = Shared<BoxFuture<'static, ()>>;

const STEAM_SCANS_FILE: &str = "steam-scans.json";
const RA_SCANS_FILE: &str = "ra-scans.json";

/// The cache files being written, each with the end of the last write asked for.
///
/// PORT-NOTE: TS kept these per service. They are the process's here: a service made while a disposed one's last write
/// is still on its way (a rename alone can take 20 ms on Windows) waits for it instead of reading the file without it
/// (load_record), and two services never write one temp file at once.
static WRITES: LazyLock<Mutex<HashMap<PathBuf, WriteDone>>> = LazyLock::new(Mutex::default);

/// Wait for the writes of `file` asked for so far.
async fn written(file: &Path) {
    let last = WRITES.lock().get(file).cloned();
    if let Some(last) = last {
        last.await;
    }
}

/// One write at a time per file: a sync and a game open can both save the same cache.
struct JsonWriter {
    cache_dir: PathBuf,
    temp_seq: AtomicU64,
}

impl JsonWriter {
    fn new(cache_dir: PathBuf) -> Self {
        JsonWriter {
            cache_dir,
            temp_seq: AtomicU64::new(0),
        }
    }

    /// Queue `value` for `file`: written after the writes of the file asked for before this one. The text is the
    /// value as it is at the call (TS: JSON.stringify before the wait).
    fn write(
        self: &Arc<Self>,
        file: PathBuf,
        value: &(impl Serialize + ?Sized),
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        let text = match serde_json::to_string(value) {
            Ok(text) => text,
            Err(err) => return async move { Err(anyhow::Error::from(err)) }.boxed(),
        };
        let (finished, wait) = tokio::sync::oneshot::channel::<()>();
        let done: WriteDone = async move {
            let _ = wait.await;
        }
        .boxed()
        .shared();
        let previous = WRITES.lock().insert(file.clone(), done.clone());
        let this = self.clone();
        async move {
            if let Some(previous) = previous {
                previous.await;
            }
            let result = this.write_now(&file, text, finished).await;
            {
                let mut writes = WRITES.lock();
                if writes
                    .get(&file)
                    .is_some_and(|current| current.ptr_eq(&done))
                {
                    writes.remove(&file);
                }
            }
            result
        }
        .boxed()
    }

    /// PORT-NOTE: TS awaited the folder, the temp file and the rename one by one. Here they are one trip to the
    /// blocking pool: a record follows the counts it belongs to sooner, and a caller that goes away leaves no
    /// half-done write. `finished` is dropped at the write's end, done or given up: the file's next write goes on
    /// either way.
    async fn write_now(
        &self,
        file: &Path,
        text: String,
        finished: tokio::sync::oneshot::Sender<()>,
    ) -> anyhow::Result<()> {
        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut temp = file.as_os_str().to_os_string();
        temp.push(format!(".{}.{}.tmp", std::process::id(), seq));
        let temp = PathBuf::from(temp);
        let file = file.to_path_buf();
        let cache_dir = self.cache_dir.clone();
        crate::main_process::spawn_blocking(move || -> std::io::Result<()> {
            let _finished = finished;
            std::fs::create_dir_all(&cache_dir)?;
            std::fs::write(&temp, text)?;
            std::fs::rename(&temp, &file)
        })
        .await??;
        Ok(())
    }
}

// --- the service ------------------------------------------------------------------

struct CacheEntry {
    at: i64,
    key: String,
    info: AchievementsInfo,
}

type InfoTask = Shared<BoxFuture<'static, Option<Option<AchievementsInfo>>>>;
type RemoteTask = Shared<BoxFuture<'static, Option<Result<RemoteRomRead, SharedError>>>>;
type RetroTask = Shared<BoxFuture<'static, Option<RetroAchievementsStatus>>>;
type ListTask = Shared<BoxFuture<'static, Option<Result<ConsoleList, SharedError>>>>;
type BoolFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// What the Steam pass under way still has to set a timer for (see [`Inner::arm_steam_timers`]).
#[derive(Default)]
struct SteamNextTry {
    /// When the first of the games whose read failed may be read again.
    retry_at: Option<i64>,
    pause: Option<SteamPause>,
}

/// A failure the whole Steam scan waits out.
struct SteamPause {
    /// `State::steam_generation` when it happened.
    generation: u64,
    /// How long Steam asked to wait (0: it did not say).
    asked: i64,
    limited: bool,
    error: String,
}

/// The TS closure's `let` variables.
struct State {
    steam_account: Option<SteamAccountCredential>,
    recomp_reader: Option<Arc<dyn RecompAchievementsReader>>,
    /// Bumped by steamSignedOut: Steam work that started before it writes nothing.
    steam_generation: u64,
    /// Whether an Epic account is signed in to PlayOut (useEpicAccount; unknown: taken as signed in).
    epic_signed_in: Option<BoolFn>,
    cache: HashMap<String, CacheEntry>,
    inflight: HashMap<String, InfoTask>,

    /// Steam refused every credential: nothing is read until the credential changes (or an import / sign-in).
    steam_auth_blocked: bool,
    /// A pass stopped for a running game: the next session change (or play) picks it up.
    steam_deferred: bool,
    /// An owned import or sign-in asked: parked games get one more try.
    steam_unpark_pending: bool,
    steam_next_try: SteamNextTry,
    /// Page opens whose keyless check found achievements this account has no progress in: app id -> when.
    keyless_checked: HashMap<i64, i64>,
    last_steam_stamp: i64,
    stamp_seeded: bool,
    /// Games a paired PC's answer covered since the current pass started: the pass does not ask Steam for them.
    taken_from_peers: HashSet<String>,

    /// Credential changes seen so far; the run in progress reports the one it started with.
    revision: i64,
    run_revision: i64,
    status: RetroAchievementsStatus,
    profile: Option<RaProfile>,
    // ROM hashes, keyed by path and invalidated by size / mtime: hashing a library of ROMs takes a while.
    hashes: Option<IndexMap<String, HashCacheEntry>>,
    hashes_dirty: bool,
    /// One download per console at a time: a game open during a sync waits for the sync's list.
    list_inflight: HashMap<u32, ListTask>,
    /// When each console's list in hand was downloaded (from this run's reads of it).
    list_fetched_at: HashMap<u32, i64>,
    /// When hashRoms last checked every hashed ROM for a changed file.
    hashes_checked_at: i64,
    /// A hashing pass stopped for a game: the game's end picks it up.
    hash_deferred: bool,
    /// RetroAchievements' recently played list was read this run for this account (once per start).
    recent_read_for: String,
    /// A pass held back while a game ran.
    retro_deferred: bool,
    /// The paired hosts' games as last seen (None: not asked yet).
    remote_ids: Option<HashSet<String>>,
    remote_source: Option<Arc<dyn RemoteGamesSource>>,
    retro_run: Option<RetroTask>,
    retro_again: Option<RetroMode>,
    synced_for: String,

    last_creds: String,
    last_steam_key: String,
    /// The settle timers of a Settings edit: their number (a timer that fires knows whether it is still the one) and
    /// their task.
    settings_timer: Option<(u64, tokio::task::AbortHandle)>,
    steam_timer: Option<(u64, tokio::task::AbortHandle)>,
    timers: u64,
    off_settings: Option<Unsubscribe>,

    gog_account: Option<GogAccountFn>,
    epic_account: Option<EpicAccountFn>,
    remote_inflight: HashMap<String, RemoteTask>,
    // Recompilations read once that gave no achievements (no list yet, or none): not read again on every start, only
    // when `recomp:changed` names them or they are played. recomp-achievements-tried.json: game id -> recompilation id.
    recomp_tried: Option<IndexMap<String, String>>,
    /// The start-up read waits for a game to end.
    recomp_start_pending: bool,
}

struct Inner {
    settings: Arc<SettingsStore>,
    library: Arc<LibraryService>,
    events: Arc<EventBus>,
    log: Logger,
    cache_dir: PathBuf,
    game_running_fn: Option<BoolFn>,
    hash_for_clients: Option<BoolFn>,
    /// The runtime the service was made in: where its tasks run when a caller is outside one (a Settings listener).
    runtime: Option<tokio::runtime::Handle>,

    fetch_steam_progress: SteamProgressFn,
    fetch_steam_game: SteamGameFn,
    fetch_steam_count: SteamCountFn,
    fetch_ra_profile: RaProfileFn,
    fetch_ra_game_list: RaGameListFn,
    fetch_ra_completion: RaCompletionFn,
    fetch_ra_game: RaGameFn,
    fetch_ra_recent: RaRecentFn,
    hash_rom: HashRomFn,

    steam_scan_gap_ms: i64,
    steam_backoff_ms: i64,
    ra_backoff_ms: i64,
    settings_delay_ms: i64,
    recomp_start_delay_ms: i64,

    disposed: Arc<AtomicBool>,
    writer: Arc<JsonWriter>,
    state: Mutex<State>,

    steam_record: ScanRecord<SteamScanEntry>,
    steam_runner: ScanRunner,
    ra_record: ScanRecord<RaScanEntry>,
    retro_runner: ScanRunner,
    hash_runner: ScanRunner,
    gog_scan: StoreScan,
    epic_scan: StoreScan,
}

/// The achievements of the whole library: see the methods (TS: the `AchievementsService` interface).
#[derive(Clone)]
pub struct AchievementsService {
    inner: Arc<Inner>,
}

fn announce_to(events: &EventBus, disposed: &AtomicBool, game_ids: Vec<String>) {
    if !game_ids.is_empty() && !disposed.load(Ordering::SeqCst) {
        events.emit(PlayOutEvent::LibraryChanged(LibraryChangedPayload {
            reason: LibraryChangedReason::Metadata,
            game_ids: Some(game_ids),
            moved_to: None,
        }));
    }
}

fn write_counts_to(
    library: &LibraryService,
    game_id: &str,
    counts: Counts,
    sources: Option<IndexMap<String, String>>,
) -> bool {
    let Some(game) = library.get_game(game_id) else {
        return false;
    };
    let same_source = sources.as_ref().is_none_or(|sources| {
        sources
            .iter()
            .all(|(k, v)| source_of(&game, k) == Some(v.as_str()))
    });
    if game
        .metadata
        .achievements
        .as_ref()
        .is_some_and(|current| current.unlocked == counts.unlocked && current.total == counts.total)
        && same_source
    {
        return false;
    }
    apply_metadata(
        library,
        game_id,
        GameMetadata {
            achievements: Some(GameMetadataAchievements {
                unlocked: counts.unlocked,
                total: counts.total,
                updated_at: now_iso(),
            }),
            sources,
            ..Default::default()
        },
    );
    true
}

/// The counts went with the account: every game is read again, except those Steam said have none.
fn forget_steam_scans(library: &LibraryService, table: &mut ScanEntries<SteamScanEntry>) {
    table.retain(|id, entry| {
        library
            .get_game(id)
            .is_some_and(|game| entry.none == Some(true) || known_without_steam_achievements(&game))
    });
}

/// A ROM's line in the record with this account's answer; None when it is another account's.
fn entry_for<'a>(
    table: &'a ScanEntries<RaScanEntry>,
    id: &str,
    account: &str,
) -> Option<&'a RaScanEntry> {
    table
        .get(id)
        .filter(|entry| entry.account.as_deref() == Some(account))
}

fn credential_key(creds: Option<&RaCredentials>) -> String {
    match creds {
        Some(creds) => format!("{}\n{}", creds.username.to_lowercase(), creds.api_key),
        None => String::new(),
    }
}

fn status_of(state: RetroAchievementsStatusState) -> RetroAchievementsStatus {
    RetroAchievementsStatus {
        state,
        user: None,
        avatar: None,
        points: None,
        softcore_points: None,
        matched: None,
        roms: None,
        synced_at: None,
        message: None,
        revision: 0,
    }
}

pub fn create_achievements_service(
    deps: AchievementsDeps,
    options: Option<AchievementsOptions>,
) -> AchievementsService {
    let options = options.unwrap_or_default();
    let AchievementsDeps {
        settings,
        library,
        events,
        log,
        cache_dir,
        game_running,
        hash_for_clients,
    } = deps;
    let disposed = Arc::new(AtomicBool::new(false));
    let writer = Arc::new(JsonWriter::new(cache_dir.clone()));
    let write: super::scan_scheduler::ScanWrite = {
        let writer = writer.clone();
        Arc::new(move |file, value| writer.write(file, &value))
    };
    let steam_backoff_ms = options.steam_backoff_ms.unwrap_or(STEAM_BACKOFF_MS);
    let ra_backoff_ms = options.ra_backoff_ms.unwrap_or(RA_BACKOFF_MS);
    let ra_kick_delay_ms = options.ra_kick_delay_ms.unwrap_or(RA_KICK_DELAY_MS);
    let steam_kick_delay_ms = options.steam_kick_delay_ms.unwrap_or(STEAM_KICK_DELAY_MS);
    let game_running_for_scans: BoolFn = {
        let game_running = game_running.clone();
        Arc::new(move || game_running.as_ref().is_some_and(|running| running()))
    };

    let inner = Arc::new_cyclic(|weak: &Weak<Inner>| {
        // --- the Steam scan ---------------------------------------------------------------
        // Each Steam game (a store game with a Steam app id) is read once when it joins the library, then again only
        // once it was played after its last read (scan_scheduler.rs). Never on a timer otherwise: a failed read waits
        // out a growing pause and, after SCAN_PARK_AFTER failures in a row, waits for a play, an owned import or
        // sign-in, or the next start; games waiting for a Steam account (or for one Steam accepts) wait for the next
        // sign-in, owned import or Settings key. Nothing is read while a game runs.
        let steam_record = create_scan_record::<SteamScanEntry>(CreateScanRecordOptions {
            file: cache_dir.join(STEAM_SCANS_FILE),
            keep: {
                let library = library.clone();
                Arc::new(move |id| library.get_game(id).is_some())
            },
            write: write.clone(),
            on_save_error: {
                let log = log.clone();
                Arc::new(move |err| {
                    log.warn(format!(
                        "steam: could not save the achievements scan record: {}",
                        describe_error(err)
                    ))
                })
            },
        });
        let steam_runner = create_scan_runner(ScanRunnerOptions {
            start_delay_ms: options.steam_start_delay_ms.unwrap_or(STEAM_START_DELAY_MS),
            kick_delay_ms: steam_kick_delay_ms,
            backoff_ms: steam_backoff_ms,
            pass: {
                let weak = weak.clone();
                Arc::new(move || {
                    let weak = weak.clone();
                    async move {
                        match weak.upgrade() {
                            Some(inner) => {
                                let ended = inner.run_steam_scan().await;
                                inner.arm_steam_timers();
                                ended
                            }
                            None => Ok(()),
                        }
                    }
                    .boxed()
                })
            },
            on_error: {
                let log = log.clone();
                Arc::new(move |err| {
                    log.warn(format!(
                        "steam: achievements scan failed: {}",
                        describe_error(err)
                    ))
                })
            },
        });

        // --- the RetroAchievements scan -------------------------------------------------------
        // Like the Steam scan: a ROM is matched and read once when it joins the library (or a paired host offers it),
        // then again only once it was played after its last read (here, on a paired PC, or in RetroAchievements'
        // recently played list, read once per start, which also catches play on other devices). The full pass
        // (syncRetro) stays for a new account and Settings' Sync now. ra-scans.json keeps when each ROM was read, and
        // the counts of the hosts' ROMs.
        let ra_record = create_scan_record::<RaScanEntry>(CreateScanRecordOptions {
            file: cache_dir.join(RA_SCANS_FILE),
            // A paired host's ROMs stay while the hosts' games are not in hand.
            keep: {
                let library = library.clone();
                let weak = weak.clone();
                Arc::new(move |id| {
                    if library.get_game(id).is_some() {
                        return true;
                    }
                    if !is_remote_id(id) {
                        return false;
                    }
                    match weak.upgrade() {
                        Some(inner) => inner
                            .st()
                            .remote_ids
                            .as_ref()
                            .is_none_or(|ids| ids.contains(id)),
                        None => true,
                    }
                })
            },
            write: write.clone(),
            on_save_error: {
                let log = log.clone();
                Arc::new(move |err| {
                    log.warn(format!(
                        "retroachievements: could not save the scan record: {}",
                        describe_error(err)
                    ))
                })
            },
        });
        let retro_runner = create_scan_runner(ScanRunnerOptions {
            start_delay_ms: 0,
            kick_delay_ms: ra_kick_delay_ms,
            backoff_ms: ra_backoff_ms,
            pass: {
                let weak = weak.clone();
                Arc::new(move || {
                    let weak = weak.clone();
                    async move {
                        if let Some(inner) = weak.upgrade() {
                            inner.retro_pass().await;
                        }
                        Ok(())
                    }
                    .boxed()
                })
            },
            on_error: {
                let log = log.clone();
                Arc::new(move |err| {
                    log.warn(format!(
                        "retroachievements: scan failed: {}",
                        describe_error(err)
                    ))
                })
            },
        });
        let hash_runner = create_scan_runner(ScanRunnerOptions {
            start_delay_ms: options
                .ra_hash_start_delay_ms
                .unwrap_or(RA_HASH_START_DELAY_MS),
            kick_delay_ms: ra_kick_delay_ms,
            backoff_ms: ra_backoff_ms,
            pass: {
                let weak = weak.clone();
                Arc::new(move || {
                    let weak = weak.clone();
                    async move {
                        if let Some(inner) = weak.upgrade() {
                            if inner.game_running() {
                                inner.st().hash_deferred = true;
                            } else {
                                inner.hash_roms().await;
                            }
                        }
                        Ok(())
                    }
                    .boxed()
                })
            },
            on_error: {
                let log = log.clone();
                Arc::new(move |err| {
                    log.warn(format!(
                        "retroachievements: hashing ROMs failed: {}",
                        describe_error(err)
                    ))
                })
            },
        });

        let store_deps = StoreScanDeps {
            library: library.clone(),
            log: log.clone(),
            cache_dir: cache_dir.clone(),
            write: write.clone(),
            write_counts: {
                let library = library.clone();
                Arc::new(
                    move |game_id: &str, counts: StoreScanCounts, extra: StoreScanCountsExtra| {
                        write_counts_to(
                            &library,
                            game_id,
                            Counts {
                                unlocked: counts.unlocked,
                                total: counts.total,
                            },
                            extra.sources,
                        )
                    },
                )
            },
            announce: {
                let events = events.clone();
                let disposed = disposed.clone();
                Arc::new(move |game_ids: Vec<String>| announce_to(&events, &disposed, game_ids))
            },
            game_running: game_running_for_scans.clone(),
            start_delay_ms: options.store_start_delay_ms.unwrap_or(STORE_START_DELAY_MS),
            kick_delay_ms: steam_kick_delay_ms,
            gap_ms: options.store_scan_gap_ms.unwrap_or(STORE_SCAN_GAP_MS),
            backoff_ms: steam_backoff_ms,
        };
        // --- GOG -------------------------------------------------------------------------
        // A GOG game's achievements, read with the GOG account signed in to PlayOut (gog.rs), scheduled like the Steam
        // scan (store_scan.rs). A GOG game PlayOut knows a Steam app id of keeps Steam's
        // (shared/store_achievements.rs).
        let gog_scan = create_store_scan(
            Arc::new(GogProvider {
                inner: weak.clone(),
                read: options.gog_read.clone(),
            }),
            store_deps.clone(),
        );
        // --- Epic ------------------------------------------------------------------------
        // An Epic game's achievements, read the way Legendary and Heroic read them (epic.rs): the public definitions
        // by the game's sandbox id, the unlocks with the Epic account signed in to PlayOut. Scheduled like GOG's
        // (store_scan.rs). An Epic game PlayOut knows a Steam app id of shows Epic's too while Epic is signed in: Play
        // starts the Epic copy, whose achievements the play earns (epic_owns); the Steam scan leaves it alone then.
        // Signed out of Epic, it keeps Steam's.
        let epic_scan = create_store_scan(
            Arc::new(EpicProvider {
                inner: weak.clone(),
                read: options.epic_read.clone(),
            }),
            store_deps,
        );

        let ra_creds = ra_credentials_of(&settings);
        let state = State {
            steam_account: None,
            recomp_reader: None,
            steam_generation: 0,
            epic_signed_in: None,
            cache: HashMap::new(),
            inflight: HashMap::new(),
            steam_auth_blocked: false,
            steam_deferred: false,
            steam_unpark_pending: false,
            steam_next_try: SteamNextTry::default(),
            keyless_checked: HashMap::new(),
            last_steam_stamp: 0,
            stamp_seeded: false,
            taken_from_peers: HashSet::new(),
            revision: 0,
            run_revision: 0,
            status: status_of(RetroAchievementsStatusState::SignedOut),
            profile: None,
            hashes: None,
            hashes_dirty: false,
            list_inflight: HashMap::new(),
            list_fetched_at: HashMap::new(),
            hashes_checked_at: 0,
            hash_deferred: false,
            recent_read_for: String::new(),
            retro_deferred: false,
            remote_ids: None,
            remote_source: None,
            retro_run: None,
            retro_again: None,
            synced_for: String::new(),
            last_creds: credential_key(ra_creds.as_ref()),
            last_steam_key: steam_key_of(&settings),
            settings_timer: None,
            steam_timer: None,
            timers: 0,
            off_settings: None,
            gog_account: None,
            epic_account: None,
            remote_inflight: HashMap::new(),
            recomp_tried: None,
            recomp_start_pending: false,
        };

        Inner {
            settings: settings.clone(),
            library: library.clone(),
            events: events.clone(),
            log: log.clone(),
            cache_dir: cache_dir.clone(),
            game_running_fn: game_running.clone(),
            hash_for_clients: hash_for_clients.clone(),
            runtime: tokio::runtime::Handle::try_current().ok(),
            fetch_steam_progress: options
                .steam_progress
                .clone()
                .unwrap_or_else(default_steam_progress),
            fetch_steam_game: options
                .steam_game
                .clone()
                .unwrap_or_else(default_steam_game),
            fetch_steam_count: options
                .steam_count
                .clone()
                .unwrap_or_else(default_steam_count),
            fetch_ra_profile: options
                .ra_profile
                .clone()
                .unwrap_or_else(default_ra_profile),
            fetch_ra_game_list: options
                .ra_game_list
                .clone()
                .unwrap_or_else(default_ra_game_list),
            fetch_ra_completion: options
                .ra_completion
                .clone()
                .unwrap_or_else(default_ra_completion),
            fetch_ra_game: options.ra_game.clone().unwrap_or_else(default_ra_game),
            fetch_ra_recent: options.ra_recent.clone().unwrap_or_else(default_ra_recent),
            hash_rom: options.hash_rom.clone().unwrap_or_else(default_hash_rom),
            steam_scan_gap_ms: options.steam_scan_gap_ms.unwrap_or(STEAM_SCAN_GAP_MS),
            steam_backoff_ms,
            ra_backoff_ms,
            settings_delay_ms: options.settings_delay_ms.unwrap_or(RA_SETTINGS_DELAY_MS),
            recomp_start_delay_ms: options
                .recomp_start_delay_ms
                .unwrap_or(RECOMP_START_DELAY_MS),
            disposed: disposed.clone(),
            writer: writer.clone(),
            state: Mutex::new(state),
            steam_record,
            steam_runner,
            ra_record,
            retro_runner,
            hash_runner,
            gog_scan,
            epic_scan,
        }
    });

    // A new username or key (typed in Settings > Emulators) is checked once the typing settles; a new Steam Web API
    // key (Settings > Metadata) fills the Steam games the same way.
    let off_settings = settings.on_change({
        let weak = Arc::downgrade(&inner);
        move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.settings_changed();
            }
        }
    });
    inner.st().off_settings = Some(off_settings);

    AchievementsService { inner }
}

/// The Web API key from Settings > Metadata: the full achievement list with unlock times.
fn key_credential_of(settings: &SettingsStore) -> Option<SteamCredential> {
    let steam = settings.get().scrapers.steam;
    let (api_key, steam_id64) = (steam.api_key.trim(), steam.steam_id64.trim());
    (!api_key.is_empty() && !steam_id64.is_empty())
        .then(|| steam_key_credential(steam_id64, api_key))
}

fn steam_key_of(settings: &SettingsStore) -> String {
    let steam = settings.get().scrapers.steam;
    let (api_key, steam_id64) = (steam.api_key.trim(), steam.steam_id64.trim());
    if !api_key.is_empty() && !steam_id64.is_empty() {
        format!("{steam_id64}\n{api_key}")
    } else {
        String::new()
    }
}

fn ra_credentials_of(settings: &SettingsStore) -> Option<RaCredentials> {
    let stored = settings.get().scrapers.retroachievements;
    let creds = new_ra_credentials(stored.username.trim(), stored.api_key.trim());
    ra_ready(Some(&creds)).then_some(creds)
}

impl Inner {
    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }

    fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    /// `void task()`: started and not waited for.
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        match tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone())
        {
            Some(runtime) => {
                runtime.spawn(crate::main_process::log_panic(self.log.clone(), task));
            }
            None => self
                .log
                .debug("achievements: no runtime to run a background task in"),
        }
    }

    /// A task that runs whether or not its answer is awaited (a JS promise), shared by everyone who asks meanwhile.
    /// `None`: the task was cancelled (the runtime shut down) or panicked.
    fn spawn_shared<T>(
        &self,
        task: impl Future<Output = T> + Send + 'static,
    ) -> Shared<BoxFuture<'static, Option<T>>>
    where
        T: Clone + Send + Sync + 'static,
    {
        match tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone())
        {
            Some(runtime) => {
                let handle = crate::main_process::spawn_awaited_on(&runtime, task);
                async move { handle.await.ok() }.boxed().shared()
            }
            // Outside a runtime the task runs as its first waiter is polled.
            None => async move { Some(task.await) }.boxed().shared(),
        }
    }

    fn game_running(&self) -> bool {
        self.game_running_fn
            .as_ref()
            .is_some_and(|running| running())
    }

    /// An Epic game whose achievements Epic's own scan reads: one with its sandbox id while Epic is signed in to
    /// PlayOut. Play starts the Epic copy, so Epic's achievements are the ones the play earns, also for a game PlayOut
    /// knows a Steam app id of. While Epic is signed out, such a game keeps Steam's (the Steam scan reads it).
    fn epic_owns(&self, game: &Game) -> bool {
        if game.remote.is_some()
            || !store_achievements_source(game).is_some_and(|s| s == EPIC_ACHIEVEMENTS_SOURCE)
        {
            return false;
        }
        let signed_in = self.st().epic_signed_in.clone();
        signed_in.is_none_or(|signed_in| signed_in())
    }

    // --- Steam ------------------------------------------------------------------

    fn key_credential(&self) -> Option<SteamCredential> {
        key_credential_of(&self.settings)
    }

    /// Run `f` with the Settings key when there is one (and it belongs to the signed-in account, when there is one),
    /// else (or when Steam refuses the key, or `f` gets nothing with it) with the signed-in account's token, minting
    /// a new token once if Steam refuses the stored one. None when there is no credential at all. With `prefer_token`
    /// the token goes first and the key is the fallback (the library pass: a token reads a hundred games per request,
    /// a key one).
    async fn with_steam<T, F>(&self, f: F, prefer_token: bool) -> anyhow::Result<Option<T>>
    where
        T: Send,
        F: Fn(SteamCredential) -> BoxFuture<'static, anyhow::Result<Option<T>>> + Send + Sync,
    {
        let key = self.key_credential();
        let steam_account = self.st().steam_account.clone();
        let account = match &steam_account {
            Some(steam_account) => steam_account(false).await?,
            None => None,
        };
        // The account the library was imported with wins over a key for another SteamID64.
        let token = account
            .clone()
            .filter(|account| !steam_credential_is_key(account));
        let use_key = key.filter(|key| {
            token
                .as_ref()
                .is_none_or(|token| steam_id_of(token) == steam_id_of(key))
        });
        if prefer_token {
            if let (Some(token), Some(key)) = (&token, &use_key) {
                match self.with_token(&f, token.clone()).await {
                    Ok(Some(result)) => return Ok(Some(result)),
                    Ok(None) => {}
                    Err(err) => {
                        if !is_steam_auth_error(&err) {
                            return Err(err);
                        }
                        self.log.warn(
                            "steam: the signed-in account was refused; trying the Web API key from Settings",
                        );
                    }
                }
                return f(key.clone()).await;
            }
        }
        if let Some(key) = &use_key {
            match f(key.clone()).await {
                Ok(result) => {
                    if result.is_some() || token.is_none() {
                        return Ok(result);
                    }
                }
                Err(err) => {
                    if !is_steam_auth_error(&err) || token.is_none() {
                        return Err(err);
                    }
                    self.log.warn(
                        "steam: the Web API key from Settings was refused; trying the signed-in account",
                    );
                }
            }
        }
        // Without a stored token, the account is the Settings key itself: nothing else to try.
        let Some(token) = token else {
            return match account {
                Some(account) if use_key.is_none() => f(account).await,
                _ => Ok(None),
            };
        };
        self.with_token(&f, token).await
    }

    /// `f` with the signed-in account's token, minting a new one once if Steam refuses it.
    async fn with_token<T, F>(&self, f: &F, token: SteamCredential) -> anyhow::Result<Option<T>>
    where
        T: Send,
        F: Fn(SteamCredential) -> BoxFuture<'static, anyhow::Result<Option<T>>> + Send + Sync,
    {
        match f(token).await {
            Ok(result) => return Ok(result),
            Err(err) => {
                if !is_steam_auth_error(&err) {
                    return Err(err);
                }
            }
        }
        let steam_account = self.st().steam_account.clone();
        let fresh = match &steam_account {
            Some(steam_account) => steam_account(true).await?,
            None => None,
        };
        match fresh {
            Some(fresh) if !steam_credential_is_key(&fresh) => f(fresh).await,
            _ => Ok(None),
        }
    }

    fn write_counts(
        &self,
        game_id: &str,
        counts: Counts,
        sources: Option<IndexMap<String, String>>,
    ) -> bool {
        write_counts_to(&self.library, game_id, counts, sources)
    }

    fn announce(&self, game_ids: Vec<String>) {
        announce_to(&self.events, &self.disposed, game_ids);
    }

    /// A scan's record; its first read comes after the writes of its file already under way.
    async fn load_record<E: ScanEntryLike>(
        &self,
        record: &ScanRecord<E>,
        file: &str,
    ) -> ScanTable<E> {
        if record.loaded().is_none() {
            written(&self.cache_dir.join(file)).await;
        }
        record.load().await
    }

    async fn load_ra_scans(&self) -> ScanTable<RaScanEntry> {
        self.load_record(&self.ra_record, RA_SCANS_FILE).await
    }

    // --- the Steam scan ---------------------------------------------------------------

    async fn load_scans(&self) -> ScanTable<SteamScanEntry> {
        let table = self.load_record(&self.steam_record, STEAM_SCANS_FILE).await;
        let newest = {
            let entries = table.lock();
            entries
                .values()
                .filter_map(|entry| entry.changed_at)
                .max()
                .unwrap_or(0)
        };
        {
            let mut st = self.st();
            if !st.stamp_seeded {
                // Stamps go on from the newest saved one: a clock set back across a restart never stamps a read below
                // a paired PC's cursor, where it would never be sent.
                st.stamp_seeded = true;
                if newest > st.last_steam_stamp {
                    st.last_steam_stamp = newest;
                }
            }
        }
        table
    }

    async fn save_scans(&self) {
        self.steam_record.save().await;
    }

    /// The Steam app id the scan reads a game by; None for ROMs, a paired host's games and games without one.
    fn scan_app_id(&self, game: &Game) -> Option<i64> {
        if game.source == SourceId::Rom || game.remote.is_some() {
            return None;
        }
        // An Epic game shows Epic's achievements while Epic is signed in (the Epic scan reads it), even with a Steam
        // app id.
        if self.epic_owns(game) {
            return None;
        }
        steam_app_id(game)
    }

    /// When each game's newest play session reached this PC (epoch ms, this PC's clock).
    fn last_sessions(&self, game_id: Option<&str>) -> HashMap<String, i64> {
        match game_id {
            Some(game_id) => last_session_times(&self.library.get_sessions(game_id)),
            None => last_session_times(&self.library.all_sessions().to_vec()),
        }
    }

    /// Played after `since` (scan_scheduler.rs played_after), or Steam's playtime grew (not when that only caught up
    /// with the PlayOut session the last read already followed).
    fn played_since(
        game: &Game,
        entry: &SteamScanEntry,
        since: i64,
        last_session: Option<i64>,
    ) -> bool {
        if played_after(game, &entry.scan, since, last_session) {
            return true;
        }
        entry.after_session != Some(true)
            && game.store_playtime_minutes.unwrap_or(0) > entry.store_minutes.unwrap_or(0)
    }

    /// Never read, read for another app id (a new match), a failed read whose wait is over, or played after its last
    /// read (here, on a paired PC or through Steam). A parked game waits for a play.
    fn steam_due(
        &self,
        game: &Game,
        entry: Option<&SteamScanEntry>,
        now: i64,
        last_session: Option<i64>,
    ) -> bool {
        let Some(entry) = entry else {
            return true;
        };
        if entry.app_id.is_some() && entry.app_id != self.scan_app_id(game) {
            return true;
        }
        scan_due(Some(&entry.scan), now, |since| {
            Self::played_since(game, entry, since, last_session)
        })
    }

    /// The last stamp handed out (steam_stamp): later writes get a larger one, whatever the clock does.
    fn steam_stamp(&self) -> i64 {
        let mut st = self.st();
        st.last_steam_stamp = now_ms().max(st.last_steam_stamp + 1);
        st.last_steam_stamp
    }

    /// Steam answered for these games at `at` (a session that ended after it still makes them due).
    fn record_scan(
        &self,
        table: &mut ScanEntries<SteamScanEntry>,
        ids: &[String],
        at: i64,
        none: bool,
    ) {
        for id in ids {
            let Some(game) = self.library.get_game(id) else {
                continue;
            };
            let previous = table.get(id);
            let played_at = previous.and_then(|entry| entry.scan.played_at);
            let entry = SteamScanEntry {
                scan: read_entry(&game, previous.map(|entry| &entry.scan), at),
                store_minutes: Some(game.store_playtime_minutes.unwrap_or(0)),
                app_id: self.scan_app_id(&game).filter(|app_id| *app_id != 0),
                none: none.then_some(true),
                changed_at: Some(self.steam_stamp()),
                // This read followed a PlayOut session: Steam's playtime catching up with it later is no new play.
                after_session: played_at
                    .is_some_and(|played_at| played_at != 0 && played_at <= at)
                    .then_some(true),
                ..Default::default()
            };
            table.insert(id.clone(), entry);
        }
    }

    /// A scan step failed. Steam refusing the credential stops the scan until the credential changes (no game is held
    /// back for it). Otherwise its games wait, longer after each failure in a row, and after SCAN_PARK_AFTER failures
    /// wait for a play (or an import, a sign-in, the next start); with `everyone` (a batch request, a rate limit, no
    /// network) the whole scan pauses too, as long as Steam asked when it said.
    fn scan_failed(
        &self,
        table: &mut ScanEntries<SteamScanEntry>,
        ids: &[String],
        err: &anyhow::Error,
        everyone: bool,
    ) {
        if is_steam_auth_error(err) {
            self.st().steam_auth_blocked = true;
            self.log.warn(format!(
                "steam: achievements scan stopped ({}); it goes on once the Steam account or key changes",
                describe_error(err)
            ));
            return;
        }
        let now = now_ms();
        let retry = fail_entries(table, ids, self.steam_backoff_ms, err, Some(now));
        let limited = http_status(err) == Some(429);
        if !everyone && !shared_failure(err) {
            self.log.warn(format!(
                "steam: achievements of {} could not be read: {}",
                ids.join(", "),
                describe_error(err)
            ));
            // Only these games wait; the scan reads them once their wait is over.
            if retry.is_finite() {
                let retry = retry as i64;
                let mut st = self.st();
                let next = &mut st.steam_next_try;
                next.retry_at = Some(next.retry_at.map_or(retry, |first| first.min(retry)));
            }
            return;
        }
        let mut st = self.st();
        st.steam_next_try.pause = Some(SteamPause {
            generation: st.steam_generation,
            asked: asked_wait(err),
            limited,
            error: describe_error(err),
        });
    }

    /// The end of a Steam pass, its last save done: the pause and the timers its failures asked for.
    // PORT-NOTE: a deliberate improvement. TypeScript set them where the failure was found, before the record was
    // saved: on a slow disk a short wait ran out during the save, and the next pass started right on the end of this
    // one.
    fn arm_steam_timers(&self) {
        let (next, generation) = {
            let mut st = self.st();
            (std::mem::take(&mut st.steam_next_try), st.steam_generation)
        };
        if let Some(pause) = next.pause {
            let what = if pause.limited {
                "rate limited"
            } else {
                "failed"
            };
            if pause.generation == generation {
                let wait = self.steam_runner.pause(Some(pause.asked));
                self.log.warn(format!(
                    "steam: achievements scan {what} ({}); next try in {} s",
                    pause.error,
                    (wait as f64 / 1000.0).round() as i64
                ));
            } else {
                // The credential changed during the save: the next one does not wait for this one's failure.
                self.log
                    .warn(format!("steam: achievements scan {what} ({})", pause.error));
            }
        }
        if let Some(retry_at) = next.retry_at {
            self.steam_runner.schedule(retry_at - now_ms());
        }
    }

    /// Steam said the game has no achievements: the mark goes on, Steam counts read before go (a recompilation's
    /// stay).
    fn mark_steam_none(&self, game_id: &str, changed: &mut Vec<String>) {
        let Some(game) = self.library.get_game(game_id) else {
            return;
        };
        if game.remote.is_some() {
            return;
        }
        if source_of(&game, STEAM_ACHIEVEMENTS_SOURCE) == Some(STEAM_ACHIEVEMENTS_NONE) {
            return;
        }
        if !has_source(&game, RECOMP_ACHIEVEMENTS_SOURCE) {
            self.library
                .clear_achievements(&[game_id.to_string()], None);
        }
        apply_source(
            &self.library,
            game_id,
            STEAM_ACHIEVEMENTS_SOURCE,
            STEAM_ACHIEVEMENTS_NONE,
        );
        changed.push(game_id.to_string());
    }

    /// The record says Steam answered "none" for the game's app id, but the mark is gone (a new metadata match
    /// replaced the game's sources): put it back without asking Steam again.
    fn restore_none(
        &self,
        game: &Game,
        entry: Option<&SteamScanEntry>,
        changed: &mut Vec<String>,
    ) -> bool {
        let Some(entry) = entry else {
            return false;
        };
        if entry.none != Some(true)
            || game.metadata.achievements.is_some()
            || known_without_steam_achievements(game)
        {
            return false;
        }
        if entry.app_id.is_some() && entry.app_id != self.scan_app_id(game) {
            return false;
        }
        self.mark_steam_none(&game.id, changed);
        true
    }

    /// Counts from Steam, replacing a "no achievements" mark (the game got achievements since).
    fn write_steam_counts(&self, game_id: &str, counts: Counts, changed: &mut Vec<String>) {
        let marked = self
            .library
            .get_game(game_id)
            .is_some_and(|game| has_source(&game, STEAM_ACHIEVEMENTS_SOURCE));
        if marked {
            self.library
                .clear_achievements(&[game_id.to_string()], Some(STEAM_ACHIEVEMENTS_SOURCE));
        }
        if self.write_counts(game_id, counts, None) || marked {
            changed.push(game_id.to_string());
        }
    }

    /// A page open read the game: the scan counts it as read then.
    async fn note_steam_read(&self, game_id: &str, at: i64, none: bool) {
        let table = self.load_scans().await;
        {
            let mut entries = table.lock();
            self.record_scan(&mut entries, &[game_id.to_string()], at, none);
        }
        self.save_scans().await;
    }

    // --- Steam scan answers shared with paired PCs (streaming/steam_achievements_sync.rs) ----------------------------

    async fn steam_identity(&self) -> Option<String> {
        let key = self.key_credential();
        let steam_account = self.st().steam_account.clone();
        let account = match &steam_account {
            Some(steam_account) => steam_account(false).await.ok().flatten(),
            None => None,
        };
        // with_steam's own choice: a signed-in account's token wins over a key for another SteamID64.
        let token = account
            .as_ref()
            .filter(|account| !steam_credential_is_key(account));
        if let Some(token) = token {
            if key
                .as_ref()
                .is_none_or(|key| steam_id_of(token) != steam_id_of(key))
            {
                return Some(steam_id_of(token).to_string());
            }
        }
        key.as_ref()
            .or(account.as_ref())
            .map(|credential| steam_id_of(credential).to_string())
    }

    async fn steam_reads(&self, since: i64) -> SteamReads {
        let table = self.load_scans().await;
        // Every read written so far has a stamp up to this; the next one written gets a larger one.
        let up_to = {
            let mut st = self.st();
            st.last_steam_stamp = st.last_steam_stamp.max(now_ms());
            st.last_steam_stamp
        };
        let mut reads = Vec::new();
        {
            let entries = table.lock();
            for (game_id, entry) in entries.iter() {
                let (Some(at), Some(app_id)) = (entry.scan.at, entry.app_id) else {
                    continue;
                };
                if entry.changed_at.unwrap_or(at) <= since {
                    continue;
                }
                let Some(game) = self.library.get_game(game_id) else {
                    continue;
                };
                if self.scan_app_id(&game) != Some(app_id) {
                    continue;
                }
                // A recompilation's counts on the card are not Steam's.
                let steam_counts = game
                    .metadata
                    .achievements
                    .as_ref()
                    .filter(|_| !has_source(&game, RECOMP_ACHIEVEMENTS_SOURCE));
                let (kind, unlocked, total) = if entry.none == Some(true) {
                    (SteamReadKind::None, None, None)
                } else if let Some(counts) = steam_counts {
                    (
                        SteamReadKind::Counts,
                        Some(counts.unlocked),
                        Some(counts.total),
                    )
                } else {
                    (SteamReadKind::Empty, None, None)
                };
                reads.push(SteamRead {
                    game_id: game_id.clone(),
                    app_id,
                    at,
                    kind,
                    unlocked,
                    total,
                });
            }
        }
        SteamReads { reads, up_to }
    }

    /// Whether a paired PC's read says what this PC's own record and card already say.
    fn same_steam_answer(game: &Game, mine: &SteamScanEntry, read: &SteamRead) -> bool {
        if read.kind == SteamReadKind::None || mine.none == Some(true) {
            return read.kind == SteamReadKind::None && mine.none == Some(true);
        }
        let steam_counts = game
            .metadata
            .achievements
            .as_ref()
            .filter(|_| !has_source(game, RECOMP_ACHIEVEMENTS_SOURCE));
        if read.kind == SteamReadKind::Empty {
            return steam_counts.is_none();
        }
        steam_counts.is_some_and(|counts| {
            Some(counts.unlocked) == read.unlocked && Some(counts.total) == read.total
        })
    }

    async fn take_steam_reads(&self, reads: &[SteamRead], their_steam_id: Option<&str>) -> usize {
        if self.is_disposed() || reads.is_empty() {
            return 0;
        }
        // Fenced from here: a sign-out or another account meanwhile (reset_steam) takes nothing.
        let generation = self.st().steam_generation;
        let mine = self.steam_identity().await;
        let table = self.load_scans().await;
        if self.is_disposed() || generation != self.st().steam_generation {
            return 0;
        }
        // Counts belong to an account: only from a PC reading the same one. "No achievements" is no account's.
        let same_account = mine.as_deref().is_some_and(|mine| !mine.is_empty())
            && mine.as_deref() == their_steam_id;
        let mut changed: Vec<String> = Vec::new();
        let mut taken = 0usize;
        {
            let mut entries = table.lock();
            for read in reads {
                if generation != self.st().steam_generation {
                    break;
                }
                if read.kind != SteamReadKind::None && !same_account {
                    continue;
                }
                let Some(game) = self.library.get_game(&read.game_id) else {
                    continue;
                };
                if game.remote.is_some() || self.scan_app_id(&game) != Some(read.app_id) {
                    continue;
                }
                let mine = entries.get(&game.id).cloned();
                if let Some(mine) = &mine {
                    if let Some(mine_at) = mine.scan.at {
                        if mine.app_id == Some(read.app_id) {
                            // This PC's own read of the same app is as new or newer.
                            if mine_at >= read.at {
                                continue;
                            }
                            // The same answer this PC already has, read about when its own was: most often its own
                            // read coming back from the other PC, its time moved a little by the clock correction.
                            // Taking it would stamp it again and send it back, over and over.
                            if read.at - mine_at < ECHO_WINDOW_MS
                                && Self::same_steam_answer(&game, mine, read)
                            {
                                continue;
                            }
                        }
                    }
                }
                if read.kind == SteamReadKind::None {
                    self.mark_steam_none(&game.id, &mut changed);
                } else if read.kind == SteamReadKind::Counts {
                    if let Some(total) = read.total.filter(|total| *total != 0) {
                        self.write_steam_counts(
                            &game.id,
                            Counts {
                                unlocked: read.unlocked.unwrap_or(0),
                                total,
                            },
                            &mut changed,
                        );
                    }
                }
                {
                    let mut st = self.st();
                    st.cache.remove(&game.id);
                    st.keyless_checked.remove(&read.app_id);
                }
                // Recorded as this PC's read at that time: a play after it (here, or Steam's last played moving past
                // it) still makes the game due, so the newest unlocks are read again.
                let last_played = date_parse_ms(game.last_played.as_deref().unwrap_or(""));
                let seen: Option<&str> = if last_played.is_some_and(|played| played > read.at) {
                    None
                } else {
                    game.last_played.as_deref()
                };
                let entry = SteamScanEntry {
                    scan: read_entry(&seen, mine.as_ref().map(|mine| &mine.scan), read.at),
                    store_minutes: Some(game.store_playtime_minutes.unwrap_or(0)),
                    app_id: Some(read.app_id),
                    none: (read.kind == SteamReadKind::None).then_some(true),
                    changed_at: Some(self.steam_stamp()),
                    ..Default::default()
                };
                entries.insert(game.id.clone(), entry);
                self.st().taken_from_peers.insert(game.id.clone());
                taken += 1;
            }
        }
        self.announce(changed);
        if taken > 0 {
            self.save_scans().await;
        }
        taken
    }

    /// While no Steam credential works (none, or Steam refuses every one): each installed Steam game not answered yet
    /// is checked once with Steam's own list, read without a credential (the check a page open makes). None: the game's
    /// "no achievements" mark goes on and it counts as read. Some (or the store does not know the app): noted and not
    /// asked that way again; its counts are read once a credential works. A game installed later is checked on the
    /// next pass (a scan kicks one). Stops for a running game or a sign-out; a rate limit or no network pauses the
    /// whole scan.
    async fn run_keyless_scan(&self, table: &ScanTable<SteamScanEntry>) {
        let generation = self.st().steam_generation;
        let current = || !self.is_disposed() && generation == self.st().steam_generation;
        let now = now_ms();
        let mut by_app: IndexMap<i64, Vec<String>> = IndexMap::new();
        {
            let entries = table.lock();
            for game in self.library.games() {
                if !game.installed {
                    continue;
                }
                let Some(app_id) = self.scan_app_id(&game).filter(|app_id| *app_id != 0) else {
                    continue;
                };
                if game.metadata.achievements.is_some() || known_without_steam_achievements(&game) {
                    continue;
                }
                if let Some(entry) = entries.get(&game.id) {
                    let same_app = entry.app_id.is_none() || entry.app_id == Some(app_id);
                    if same_app {
                        if entry.scan.at.is_some() || entry.keyless_at.is_some() {
                            continue;
                        }
                        if entry.scan.parked_at.is_some()
                            || entry
                                .scan
                                .retry_at
                                .is_some_and(|retry_at| retry_at != 0 && now < retry_at)
                        {
                            continue;
                        }
                    }
                }
                by_app.entry(app_id).or_default().push(game.id.clone());
            }
        }
        if by_app.is_empty() {
            return;
        }
        let mut marked: Vec<String> = Vec::new();
        let mut checked = 0usize;
        let mut none = 0usize;
        let mut first = true;
        for (app_id, ids) in &by_app {
            if !first {
                pause(self.steam_scan_gap_ms).await;
            }
            first = false;
            if !current() {
                return;
            }
            if self.game_running() {
                self.st().steam_deferred = true;
                break;
            }
            let asked = now_ms();
            let total = match (self.fetch_steam_count)(*app_id).await {
                Ok(total) => total,
                Err(err) => {
                    if !current() {
                        return;
                    }
                    {
                        let mut entries = table.lock();
                        self.scan_failed(&mut entries, ids, &err, false);
                    }
                    if shared_failure(&err) {
                        break;
                    }
                    continue;
                }
            };
            if !current() {
                return;
            }
            checked += 1;
            if total == Some(0) {
                none += 1;
                for id in ids {
                    self.mark_steam_none(id, &mut marked);
                }
                let mut entries = table.lock();
                self.record_scan(&mut entries, ids, asked, true);
            } else {
                // A clean line: what an earlier match's app left (its read, its "none", its failures) is not this
                // app's.
                let mut entries = table.lock();
                for id in ids {
                    let played_at = entries
                        .get(id)
                        .and_then(|entry| entry.scan.played_at)
                        .filter(|played_at| *played_at != 0);
                    entries.insert(
                        id.clone(),
                        SteamScanEntry {
                            scan: ScanEntry {
                                played_at,
                                ..Default::default()
                            },
                            app_id: Some(*app_id),
                            keyless_at: Some(asked),
                            keyless_listed: total.is_some_and(|total| total != 0).then_some(true),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        self.announce(marked);
        self.save_scans().await;
        if checked > 0 {
            self.log.info(format!(
                "steam: checked {checked} installed game(s) without a Steam credential: {none} without achievements"
            ));
        }
    }

    async fn run_steam_scan(&self) -> anyhow::Result<()> {
        self.st().taken_from_peers.clear();
        let table = self.load_scans().await;
        if self.is_disposed() {
            return Ok(());
        }
        let unpark_pending = std::mem::take(&mut self.st().steam_unpark_pending);
        if unpark_pending {
            for entry in table.lock().values_mut() {
                unpark(&mut entry.scan);
            }
        }
        if self.game_running() {
            self.st().steam_deferred = true;
            return Ok(());
        }
        self.st().steam_deferred = false;
        let paused = self.steam_runner.paused_for();
        if paused > 0 {
            self.steam_runner.schedule(paused);
            return Ok(());
        }
        let auth_blocked = self.st().steam_auth_blocked;
        if auth_blocked {
            // No counts without a credential Steam accepts, but an installed game without achievements still loses its
            // Achievements stat: Steam's own list, read without one (what a page open checks), once per game.
            self.log
                .debug("steam: achievements scan waits for a Steam account or key Steam accepts");
            self.run_keyless_scan(&table).await;
            return Ok(());
        }
        let now = now_ms();
        let sessions = self.last_sessions(None);
        let mut by_app: IndexMap<i64, Vec<String>> = IndexMap::new();
        // Apps whose counts the last pass already asked for (none came): only Steam's own list is left to ask.
        let mut count_only: IndexSet<i64> = IndexSet::new();
        let mut restored: Vec<String> = Vec::new();
        let mut record_changed = false;
        let mut next_retry: Option<i64> = None;
        {
            let mut entries = table.lock();
            for game in self.library.games() {
                let Some(app_id) = self.scan_app_id(&game).filter(|app_id| *app_id != 0) else {
                    continue;
                };
                let entry = entries.get(&game.id).cloned();
                if !self.steam_due(&game, entry.as_ref(), now, sessions.get(&game.id).copied()) {
                    if let Some(retry_at) = entry
                        .as_ref()
                        .and_then(|entry| entry.scan.retry_at)
                        .filter(|retry_at| *retry_at != 0 && *retry_at > now)
                    {
                        next_retry = Some(next_retry.map_or(retry_at, |next| next.min(retry_at)));
                    }
                    self.restore_none(&game, entry.as_ref(), &mut restored);
                    // Steam's playtime caught up with the PlayOut session the last read followed: that is the new
                    // baseline.
                    let minutes = game.store_playtime_minutes.unwrap_or(0);
                    if entry.as_ref().is_some_and(|entry| {
                        entry.after_session == Some(true)
                            && minutes > entry.store_minutes.unwrap_or(0)
                    }) {
                        if let Some(entry) = entries.get_mut(&game.id) {
                            entry.store_minutes = Some(minutes);
                            entry.after_session = None;
                            record_changed = true;
                        }
                    }
                    continue;
                }
                by_app.entry(app_id).or_default().push(game.id.clone());
                if entry
                    .as_ref()
                    .is_some_and(|entry| entry.count_only_at.is_some() && entry.scan.at.is_none())
                {
                    count_only.insert(app_id);
                }
            }
        }
        self.announce(restored);
        if record_changed {
            self.save_scans().await;
        }
        if !by_app.is_empty() && !self.scan_steam_apps(&table, &by_app, &count_only).await {
            return Ok(());
        }
        // A failed game's wait ends: it is read then (nothing else is on a timer).
        if let Some(next_retry) = next_retry {
            self.steam_runner.schedule(next_retry - now_ms());
        }
        Ok(())
    }

    /// The marks and the record of the one-game reads, written in batches (scan_steam_apps).
    async fn flush_steam(&self, marked: &mut Vec<String>, dirty: &mut bool, flushed_at: &mut i64) {
        self.announce(std::mem::take(marked));
        if *dirty {
            self.save_scans().await;
        }
        *dirty = false;
        *flushed_at = now_ms();
    }

    /// Read the due games: their counts a hundred apps per request, then, one at a time, Steam's own list for the apps
    /// that got no counts (`count_only`: those a stopped pass already asked counts for). false when the pass stopped
    /// (a failure, no account, a sign-out or a game started meanwhile).
    async fn scan_steam_apps(
        &self,
        table: &ScanTable<SteamScanEntry>,
        by_app: &IndexMap<i64, Vec<String>>,
        count_only: &IndexSet<i64>,
    ) -> bool {
        let generation = self.st().steam_generation;
        let current = || !self.is_disposed() && generation == self.st().steam_generation;
        let stop_for_game = || {
            if !self.game_running() {
                return false;
            }
            self.st().steam_deferred = true;
            true
        };
        let ids_of = |app_id: &i64| by_app.get(app_id).cloned().unwrap_or_default();
        // A paired PC's answer arrived for these meanwhile (take_steam_reads): nothing to ask Steam.
        let all_taken = |app_id: &i64| {
            let st = self.st();
            by_app
                .get(app_id)
                .is_none_or(|ids| ids.iter().all(|id| st.taken_from_peers.contains(id)))
        };
        let apps: Vec<i64> = by_app
            .keys()
            .copied()
            .filter(|app_id| !count_only.contains(app_id))
            .collect();
        let mut unanswered: Vec<i64> = count_only.iter().copied().collect();
        let mut counted = 0usize;
        let mut none = 0usize;
        let mut i = 0usize;
        while i < apps.len() {
            if !current() || stop_for_game() {
                return false;
            }
            while i < apps.len() && all_taken(&apps[i]) {
                i += 1;
            }
            if i >= apps.len() {
                break;
            }
            let next: Vec<i64> = apps[i..apps.len().min(i + PROGRESS_BATCH as usize)].to_vec();
            // A token reads a hundred apps per request; a Web API key one app per request (GetAchievementsProgress
            // refuses keys), so with a key a step is a few apps: a game starting, a sign-out or an exit stops the pass
            // soon.
            let batch: Mutex<Vec<i64>> = Mutex::new(next.clone());
            let at = now_ms();
            let fetch = self.fetch_steam_progress.clone();
            let answer = self
                .with_steam(
                    |credential| {
                        let apps: Vec<i64> = if steam_credential_is_key(&credential) {
                            next[..next.len().min(KEY_PROGRESS_BATCH as usize)].to_vec()
                        } else {
                            next.clone()
                        };
                        *batch.lock() = apps.clone();
                        let fetch = fetch.clone();
                        async move { Ok(Some(fetch(apps, credential).await?)) }.boxed()
                    },
                    true,
                )
                .await;
            let batch = batch.into_inner();
            let progress = match answer {
                Ok(progress) => progress,
                Err(err) => {
                    if current() {
                        let ids: Vec<String> = batch.iter().flat_map(ids_of).collect();
                        {
                            let mut entries = table.lock();
                            self.scan_failed(&mut entries, &ids, &err, true);
                        }
                        self.save_scans().await;
                        // Steam refused every credential: the installed games are still checked without one.
                        let auth_blocked = self.st().steam_auth_blocked;
                        if auth_blocked {
                            self.run_keyless_scan(table).await;
                        }
                    }
                    return false;
                }
            };
            if !current() {
                return false;
            }
            let Some(progress) = progress else {
                // No Settings key and no signed-in account: the games wait for one (a sign-in imports the library and
                // asks). Meanwhile the installed ones are checked without one, so those without achievements lose the
                // stat.
                self.log.debug(format!(
                    "steam: {} game(s) wait for a Steam account to read achievements",
                    by_app.len()
                ));
                self.run_keyless_scan(table).await;
                return false;
            };
            let mut changed: Vec<String> = Vec::new();
            {
                let mut entries = table.lock();
                for app_id in &batch {
                    let ids = ids_of(app_id);
                    let counts = progress
                        .get(app_id)
                        .filter(|p| p.total > 0)
                        .map(|p| Counts {
                            unlocked: p.unlocked,
                            total: p.total,
                        });
                    let Some(counts) = counts else {
                        unanswered.push(*app_id);
                        // Asked: a pass stopped before Steam's own list was read asks only that next time.
                        for id in &ids {
                            entries.entry(id.clone()).or_default().count_only_at = Some(at);
                        }
                        continue;
                    };
                    counted += 1;
                    for id in &ids {
                        self.write_steam_counts(id, counts, &mut changed);
                        self.st().cache.remove(id);
                    }
                    self.record_scan(&mut entries, &ids, at, false);
                }
            }
            self.announce(changed);
            self.save_scans().await;
            i += batch.len();
        }
        // No counts: Steam's own list (no credential needed) tells a game without achievements from one this account
        // has no progress in (another account owns it, a private profile), which is read again only once played. The
        // marks and the record are written in batches, not after every game.
        let mut marked: Vec<String> = Vec::new();
        let mut dirty = false;
        let mut flushed_at = now_ms();
        for (i, app_id) in unanswered.iter().enumerate() {
            if all_taken(app_id) {
                continue;
            }
            // Steam's own list was read for it while no credential worked, and listed achievements
            // (run_keyless_scan): this account has no progress in them, so it is read, without asking that list again.
            let ids = ids_of(app_id);
            let listed = !ids.is_empty() && {
                let entries = table.lock();
                ids.iter().all(|id| {
                    entries.get(id).is_some_and(|entry| {
                        entry.keyless_listed == Some(true) && entry.app_id == Some(*app_id)
                    })
                })
            };
            if listed {
                let mut entries = table.lock();
                self.record_scan(&mut entries, &ids, now_ms(), false);
                dirty = true;
                continue;
            }
            if i > 0 {
                pause(self.steam_scan_gap_ms).await;
            }
            if !current() || stop_for_game() {
                if current() {
                    self.flush_steam(&mut marked, &mut dirty, &mut flushed_at)
                        .await;
                }
                return false;
            }
            let asked = now_ms();
            let total = match (self.fetch_steam_count)(*app_id).await {
                Ok(total) => total,
                Err(err) => {
                    if !current() {
                        return false;
                    }
                    let everyone = shared_failure(&err);
                    {
                        let mut entries = table.lock();
                        self.scan_failed(&mut entries, &ids, &err, false);
                    }
                    dirty = true;
                    if everyone {
                        self.flush_steam(&mut marked, &mut dirty, &mut flushed_at)
                            .await;
                        return false;
                    }
                    continue;
                }
            };
            if !current() {
                return false;
            }
            if total == Some(0) {
                none += 1;
                for id in &ids {
                    self.mark_steam_none(id, &mut marked);
                }
            }
            {
                let mut entries = table.lock();
                self.record_scan(&mut entries, &ids, asked, total == Some(0));
            }
            dirty = true;
            if marked.len() >= STEAM_FLUSH_EVERY || now_ms() - flushed_at >= STEAM_FLUSH_MS {
                self.flush_steam(&mut marked, &mut dirty, &mut flushed_at)
                    .await;
            }
        }
        self.flush_steam(&mut marked, &mut dirty, &mut flushed_at)
            .await;
        // The whole pass went through: the next failure starts the pause over.
        self.steam_runner.passed();
        self.log.info(format!(
            "steam: achievements scan read {} game(s): {counted} with counts, {none} without achievements",
            by_app.len()
        ));
        true
    }

    /// An owned import or a sign-in: a refused credential and parked games get another try.
    fn sync_steam(&self) -> BoxFuture<'static, ()> {
        {
            let mut st = self.st();
            st.steam_auth_blocked = false;
            st.steam_unpark_pending = true;
        }
        self.steam_runner.run()
    }

    fn kick_steam(&self) {
        // A pause after a failure is not cut short.
        self.steam_runner.kick();
    }

    fn steam_played(self: &Arc<Self>, game_id: &str, ended_at: &str) {
        if self.is_disposed() {
            return;
        }
        let app_id = self
            .library
            .get_game(game_id)
            .and_then(|game| self.scan_app_id(&game))
            .filter(|app_id| *app_id != 0);
        let Some(app_id) = app_id else {
            // Another game ended: a pass held back while it ran goes on.
            let deferred = self.st().steam_deferred;
            if deferred {
                self.kick_steam();
            }
            return;
        };
        self.st().keyless_checked.remove(&app_id);
        let ended = date_parse_ms(ended_at);
        let this = self.clone();
        let game_id = game_id.to_string();
        // PORT-NOTE: TS logged a failure of this chain ("could not note a play session"); nothing in it can fail here
        // (a record that cannot be saved reports itself).
        self.spawn(async move {
            let table = this.load_scans().await;
            {
                let mut entries = table.lock();
                entries.entry(game_id).or_default().scan.played_at =
                    Some(ended.unwrap_or_else(now_ms));
            }
            this.save_scans().await;
            this.kick_steam();
        });
    }

    /// The credential the Steam counts were read with went away or changed: fence the work still running for it,
    /// take its counts off the cards and read them again with whatever credential is left (none: they stay empty).
    /// Steam's "no achievements" marks stay: they are no account's.
    fn reset_steam(&self) {
        {
            let mut st = self.st();
            st.steam_generation += 1;
            st.steam_auth_blocked = false;
            st.keyless_checked.clear();
            st.cache.retain(|_, entry| entry.key != "steam");
        }
        let ids: Vec<String> = self
            .library
            .games()
            .into_iter()
            .filter(|g| {
                g.source != SourceId::Rom
                    && steam_app_id(g).is_some_and(|app_id| app_id != 0)
                    && g.metadata.achievements.is_some()
                    && !self.epic_owns(g)
            })
            .map(|g| g.id)
            .collect();
        self.announce(self.library.clear_achievements(&ids, None));
        self.steam_runner.clear_pause();
        let library = self.library.clone();
        self.steam_record
            .change(move |table| forget_steam_scans(&library, table));
    }

    fn steam_signed_out(&self) {
        self.reset_steam();
        // The Settings key may still sign Steam in (for this account or another one): its own counts come back.
        if self.key_credential().is_some() {
            drop(self.steam_runner.run());
        }
    }

    // --- RetroAchievements --------------------------------------------------------

    fn set_status(&self, next: RetroAchievementsStatus) -> RetroAchievementsStatus {
        let status = {
            let mut st = self.st();
            st.status = RetroAchievementsStatus {
                revision: st.run_revision,
                ..next
            };
            st.status.clone()
        };
        if !self.is_disposed() {
            self.events
                .emit(PlayOutEvent::RetroachievementsStatus(status.clone()));
        }
        status
    }

    fn retro_status(&self) -> RetroAchievementsStatus {
        self.st().status.clone()
    }

    fn ra_credentials(&self) -> Option<RaCredentials> {
        ra_credentials_of(&self.settings)
    }

    fn hash_file(&self) -> PathBuf {
        self.cache_dir.join("rom-hashes.json")
    }

    async fn load_hashes(&self) {
        if self.st().hashes.is_some() {
            return;
        }
        let mut read: IndexMap<String, HashCacheEntry> = IndexMap::new();
        if let Ok(text) = tokio::fs::read_to_string(self.hash_file()).await {
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            if let Ok(Value::Object(lines)) = serde_json::from_str::<Value>(text) {
                for (path, line) in lines {
                    // PORT-NOTE: TS took every value as a line unchecked; one that is not a line never matched a file
                    // (the ROM was hashed again), so it is left out here.
                    if let Ok(entry) = serde_json::from_value::<HashCacheEntry>(line) {
                        read.insert(path, entry);
                    }
                }
            }
        }
        let mut st = self.st();
        if st.hashes.is_none() {
            st.hashes = Some(read);
        }
    }

    /// `retry_failed`: a file that could not be read lately is tried again now (Sync now, a page open).
    async fn rom_hash(&self, path: &str, console_id: u32, retry_failed: bool) -> Option<String> {
        self.rom_hash_written(path, console_id, retry_failed)
            .await
            .0
    }

    /// rom_hash, and whether it hashed the file now (a new line in the cache) rather than answering from the cache.
    async fn rom_hash_written(
        &self,
        path: &str,
        console_id: u32,
        retry_failed: bool,
    ) -> (Option<String>, bool) {
        if !can_hash(console_id) {
            return (None, false);
        }
        self.load_hashes().await;
        let Ok(info) = tokio::fs::metadata(path).await else {
            return (None, false);
        };
        let size = info.len();
        let Some(mtime_ms) = mtime_ms(&info) else {
            return (None, false);
        };
        {
            let st = self.st();
            if let Some(known) = st.hashes.as_ref().and_then(|hashes| hashes.get(path)) {
                if known.size == size
                    && same_mtime(known.mtime_ms, mtime_ms)
                    && known.console_id == console_id
                    && known.failed_at.is_none_or(|failed_at| {
                        !retry_failed && now_ms() - failed_at < HASH_RETRY_MS
                    })
                {
                    return (known.hash.clone(), false);
                }
            }
        }
        let hashed = (self.hash_rom)(PathBuf::from(path), console_id).await;
        let (hash, failed_at) = match hashed {
            Ok(hash) => (hash, None),
            Err(err) => {
                // A locked file or a sleeping drive: tried again later (not on every pass) instead of remembering "no
                // hash".
                self.log.debug(format!(
                    "retroachievements: could not hash {path}: {}",
                    describe_error(&err)
                ));
                (None, Some(now_ms()))
            }
        };
        let mut st = self.st();
        st.hashes.get_or_insert_with(IndexMap::new).insert(
            path.to_string(),
            HashCacheEntry {
                size,
                mtime_ms,
                console_id,
                hash: hash.clone(),
                failed_at,
            },
        );
        st.hashes_dirty = true;
        (hash, true)
    }

    /// One download per console at a time: a game open during a sync waits for the sync's list.
    async fn console_games(
        self: &Arc<Self>,
        console_id: u32,
        creds: &RaCredentials,
    ) -> anyhow::Result<ConsoleList> {
        let task = {
            let mut st = self.st();
            match st.list_inflight.get(&console_id) {
                Some(running) => running.clone(),
                None => {
                    let this = self.clone();
                    let creds = creds.clone();
                    let task: ListTask = self.spawn_shared(async move {
                        let _done = OnDrop(Some({
                            let this = this.clone();
                            move || {
                                this.st().list_inflight.remove(&console_id);
                            }
                        }));
                        this.load_console_games(console_id, &creds)
                            .await
                            .map_err(SharedError::new)
                    });
                    st.list_inflight.insert(console_id, task.clone());
                    task
                }
            }
        };
        match task.await {
            Some(Ok(list)) => Ok(list),
            Some(Err(err)) => Err(err.into_error()),
            None => Err(anyhow::anyhow!(
                "the game list of console {console_id} was not read"
            )),
        }
    }

    /// A console's games with their hashes: from the weekly cache, or RetroAchievements (stale cache on failure, then
    /// not `whole`: a ROM missing from it may be in the newer list).
    async fn load_console_games(
        &self,
        console_id: u32,
        creds: &RaCredentials,
    ) -> anyhow::Result<ConsoleList> {
        let file = self.cache_dir.join(format!("games-{console_id}.json"));
        let cached: Option<Value> = match tokio::fs::read_to_string(&file).await {
            Ok(text) => {
                serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(&text))
                    .ok()
                    .filter(|value| !value.is_null())
            }
            Err(_) => None,
        };
        let cached_at = cached
            .as_ref()
            .and_then(|cached| cached.get("fetchedAt"))
            .and_then(Value::as_f64)
            .filter(|at| at.is_finite())
            .map_or(0, |at| at as i64);
        // PORT-NOTE: TS took the cached array as it was; a list whose lines are not games is read as no list here.
        let cached_games: Option<Vec<RaGame>> = cached
            .as_ref()
            .and_then(|cached| cached.get("games"))
            .filter(|games| games.is_array())
            .and_then(|games| serde_json::from_value::<Vec<RaGame>>(games.clone()).ok());
        if let Some(games) = &cached_games {
            if now_ms() - cached_at < RA_LIST_TTL_MS {
                self.st().list_fetched_at.insert(console_id, cached_at);
                return Ok(ConsoleList {
                    games: Arc::new(games.clone()),
                    whole: now_ms() - cached_at < RA_LIST_WHOLE_MS,
                    failed: false,
                    fetched_at: cached_at,
                });
            }
        }
        match (self.fetch_ra_game_list)(console_id, creds.clone()).await {
            Ok(games) => {
                let fetched_at = now_ms();
                let written = self
                    .writer
                    .write(
                        file,
                        &serde_json::json!({ "fetchedAt": fetched_at, "games": &games }),
                    )
                    .await;
                if let Err(err) = written {
                    self.log.warn(format!(
                        "retroachievements: could not cache console {console_id}: {}",
                        describe_error(&err)
                    ));
                }
                self.st().list_fetched_at.insert(console_id, fetched_at);
                Ok(ConsoleList {
                    games: Arc::new(games),
                    whole: true,
                    failed: false,
                    fetched_at,
                })
            }
            Err(err) => {
                if is_ra_auth_error(&err) {
                    return Err(err);
                }
                self.log.warn(format!(
                    "retroachievements: game list {console_id} failed: {}",
                    describe_error(&err)
                ));
                Ok(ConsoleList {
                    games: Arc::new(cached_games.unwrap_or_default()),
                    whole: false,
                    failed: true,
                    fetched_at: cached_at,
                })
            }
        }
    }

    async fn save_hashes(&self) {
        let write = {
            let mut st = self.st();
            if !st.hashes_dirty {
                return;
            }
            let Some(hashes) = st.hashes.as_ref() else {
                return;
            };
            let write = self.writer.write(self.hash_file(), hashes);
            st.hashes_dirty = false;
            write
        };
        if let Err(err) = write.await {
            self.log.warn(format!(
                "retroachievements: could not save ROM hashes: {}",
                describe_error(&err)
            ));
        }
    }

    /// Hash this PC's ROMs without any account, for its paired clients: they match the ROMs this PC offers with their
    /// own RetroAchievements account by these hashes (ra_hash_of, remote_library.rs host_offer). Only while this PC
    /// hosts; new ROMs on every pass, and at most hourly a check of the hashed ones for a replaced file (one stat
    /// each). Stops when a game starts: nothing is read while one runs.
    async fn hash_roms(&self) {
        if !self
            .hash_for_clients
            .as_ref()
            .is_none_or(|hash_for_clients| hash_for_clients())
        {
            return;
        }
        self.load_hashes().await;
        let recheck = now_ms() - self.st().hashes_checked_at >= HASH_RECHECK_MS;
        let mut hashed = 0usize;
        let mut stopped = false;
        for game in self.library.games() {
            if self.is_disposed() {
                break;
            }
            if !is_rom(&game) {
                continue;
            }
            let Some(rom_path) = game.rom_path.as_deref() else {
                continue;
            };
            let Some(console_id) = ra_console_for(&game.platform_id) else {
                continue;
            };
            if !can_hash(console_id) {
                continue;
            }
            let known_current = self
                .st()
                .hashes
                .as_ref()
                .and_then(|hashes| hashes.get(rom_path))
                .is_some_and(|known| known.console_id == console_id && known.failed_at.is_none());
            if !recheck && known_current {
                continue;
            }
            if self.game_running() {
                stopped = true;
                break;
            }
            let (hash, written) = self.rom_hash_written(rom_path, console_id, false).await;
            if written && hash.as_deref().is_some_and(|hash| !hash.is_empty()) {
                hashed += 1;
            }
        }
        {
            let mut st = self.st();
            st.hash_deferred = stopped;
            if recheck && !stopped && !self.is_disposed() {
                st.hashes_checked_at = now_ms();
            }
        }
        if hashed > 0 {
            self.log.info(format!(
                "retroachievements: hashed {hashed} ROM(s) for the paired clients"
            ));
        }
        self.save_hashes().await;
    }

    /// A ROM's RetroAchievements hash when this PC worked it out already (no file is read here).
    fn ra_hash_of(&self, game: &Game) -> Option<String> {
        if !is_rom(game) {
            return None;
        }
        let rom_path = game.rom_path.as_deref()?;
        let console_id = ra_console_for(&game.platform_id)?;
        let st = self.st();
        let known = st.hashes.as_ref()?.get(rom_path)?;
        if known.console_id != console_id {
            return None;
        }
        known.hash.clone().filter(|hash| !hash.is_empty())
    }

    /// Find each ROM's RetroAchievements game: by hash, else by a title that only one game of the console has. `none`
    /// collects the ROMs certainly without achievements: hashed as RetroAchievements does (ra_hash_trusted), found in
    /// no game of a whole list (a list has only games with achievements) and matched by no title either. `stop_if`
    /// (the background scan): stop, and hash nothing more, once this says so (a game started).
    async fn match_roms(
        self: &Arc<Self>,
        roms: &[RomCandidate],
        creds: &RaCredentials,
        mut none: Option<&mut IndexSet<String>>,
        stop_if: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> anyhow::Result<MatchResult> {
        // Only the background scan leaves a file that could not be read lately alone (Sync now and a page open retry
        // it).
        let retry_failed = stop_if.is_none();
        let mut by_console: IndexMap<u32, Vec<&RomCandidate>> = IndexMap::new();
        for rom in roms {
            let Some(console_id) = ra_console_for(&rom.platform_id) else {
                continue;
            };
            by_console.entry(console_id).or_default().push(rom);
        }
        let mut result = MatchResult::default();
        for (console_id, console_roms) in &by_console {
            let console_id = *console_id;
            if self.is_disposed() {
                break;
            }
            let ConsoleList {
                games,
                whole,
                failed,
                fetched_at,
            } = self.console_games(console_id, creds).await?;
            for rom in console_roms {
                result.list_at.insert(rom.id.clone(), fetched_at);
            }
            // The list could not be downloaded: these ROMs cannot be told yet (a cached older list still matches
            // some).
            if games.is_empty() {
                if failed {
                    for rom in console_roms {
                        result.unsure.insert(rom.id.clone());
                    }
                }
                continue;
            }
            let mut by_hash: HashMap<&str, &RaGame> = HashMap::new();
            // None: the title belongs to more than one game.
            let mut by_title: HashMap<String, Option<&RaGame>> = HashMap::new();
            for game in games.iter() {
                for hash in &game.hashes {
                    by_hash.insert(hash.as_str(), game);
                }
                // Hacks, homebrew and test kits ("~Hack~ ...") never stand in for a retail ROM by name.
                if game.title.starts_with('~') {
                    continue;
                }
                for part in game.title.split(" | ") {
                    let key = match_title(part);
                    if key.is_empty() {
                        continue;
                    }
                    let next = match by_title.get(&key) {
                        Some(known) if known.is_none_or(|known| known.id != game.id) => None,
                        _ => Some(game),
                    };
                    by_title.insert(key, next);
                }
            }
            for rom in console_roms {
                if rom.hash.is_none()
                    && rom.path.is_some()
                    && stop_if.is_some_and(|stop_if| stop_if())
                {
                    result.stopped = true;
                    break;
                }
                let hash: Option<String> = match (&rom.hash, &rom.path) {
                    (Some(hash), _) => hash.clone(),
                    (None, Some(path)) => self.rom_hash(path, console_id, retry_failed).await,
                    (None, None) => None,
                };
                let hash = hash.filter(|hash| !hash.is_empty());
                let matched: Option<&RaGame> = hash
                    .as_deref()
                    .and_then(|hash| by_hash.get(hash).copied())
                    .or_else(|| by_title.get(&match_title(&rom.title)).copied().flatten())
                    .or_else(|| {
                        if rom.file.is_empty() {
                            None
                        } else {
                            by_title.get(&match_title(&rom.file)).copied().flatten()
                        }
                    });
                if let Some(matched) = matched {
                    result.matches.insert(rom.id.clone(), matched.clone());
                } else if failed {
                    result.unsure.insert(rom.id.clone());
                }
                // A zip's ROM is its first file that is not a manual or an image: another file in it may have given
                // the hash.
                else if hash.is_some()
                    && whole
                    && ra_hash_trusted(&rom.platform_id)
                    && (console_id == RA_CONSOLE.arcade || rom.ext != ".zip")
                {
                    if let Some(none) = none.as_deref_mut() {
                        none.insert(rom.id.clone());
                    }
                }
            }
            if result.stopped {
                break;
            }
        }
        self.save_hashes().await;
        Ok(result)
    }

    /// Mark a ROM as without RetroAchievements (RA_NONE), its counts dropped.
    fn mark_none(&self, game_id: &str, changed: &mut Vec<String>) {
        let Some(game) = self.library.get_game(game_id) else {
            return;
        };
        if source_of(&game, RA_SOURCE) == Some(RA_NONE) && game.metadata.achievements.is_none() {
            return;
        }
        self.library
            .clear_achievements(&[game_id.to_string()], Some(RA_SOURCE));
        apply_source(&self.library, game_id, RA_SOURCE, RA_NONE);
        changed.push(game_id.to_string());
    }

    /// ROMs that carry RetroAchievements counts; cleared when the account goes away (a recompilation's stay).
    fn clear_retro(&self) {
        let ids: Vec<String> = self
            .library
            .games()
            .into_iter()
            .filter(|g| {
                is_rom(g)
                    && !has_source(g, RECOMP_ACHIEVEMENTS_SOURCE)
                    && (g.metadata.achievements.is_some() || has_source(g, RA_SOURCE))
            })
            .map(|g| g.id)
            .collect();
        self.announce(self.library.clear_achievements(&ids, Some(RA_SOURCE)));
        // The paired hosts' ROMs: what the account found for them goes too.
        let Some(table) = self.ra_record.loaded() else {
            return;
        };
        let any_remote = table.lock().keys().any(|id| is_remote_id(id));
        if any_remote {
            self.ra_record
                .change(|table| table.retain(|id, _| !is_remote_id(id)));
            let remote_source = self.st().remote_source.clone();
            if let Some(remote_source) = remote_source {
                remote_source.changed();
            }
        }
    }

    /// The RetroAchievements scan's pass (retro_runner).
    async fn retro_pass(self: &Arc<Self>) {
        // Nothing is read (or hashed) while a game runs; its end picks the pass up.
        if self.game_running() {
            self.st().retro_deferred = true;
            return;
        }
        self.st().retro_deferred = false;
        let paused = self.retro_runner.paused_for();
        if paused > 0 {
            self.retro_runner.schedule(paused);
            return;
        }
        self.queue_retro(RetroMode::Due).await;
        // Hashing for the paired clients needs no account; it runs on its own, after the start-up work.
        self.hash_runner.kick();
    }

    /// The paired hosts' ROMs this PC can match: ROMs of a system RetroAchievements covers (is_remote_rom).
    async fn remote_roms(&self) -> Vec<Game> {
        let remote_source = self.st().remote_source.clone();
        let Some(remote_source) = remote_source else {
            return Vec::new();
        };
        let games = match remote_source.games().await {
            Ok(games) => games,
            Err(err) => {
                self.log.debug(format!(
                    "retroachievements: the hosts' games could not be read: {}",
                    describe_error(&err)
                ));
                return Vec::new();
            }
        };
        // An empty list may only mean the hosts' offers are not loaded yet: what was read for them stays, unless no
        // host is paired any more (then their ROMs leave the record).
        if !games.is_empty() {
            self.st().remote_ids = Some(games.iter().map(|g| g.id.clone()).collect());
        } else if matches!(remote_source.paired_hosts().await, Some(Ok(0))) {
            self.st().remote_ids = Some(HashSet::new());
        }
        games.into_iter().filter(is_remote_rom).collect()
    }

    /// One pass: `Full` matches and reads every ROM (a new account, Sync now); `Due` only the ROMs the scan has not
    /// read with this account yet or that were played since (and, once per start, RetroAchievements' recently played
    /// list).
    async fn run_retro_sync(self: &Arc<Self>, mode: RetroMode) -> RetroAchievementsStatus {
        // The background pass asks nothing for an account already found signed out or refused: a new username or key
        // (a higher revision) runs the full pass.
        if mode == RetroMode::Due {
            let (status, revision) = {
                let st = self.st();
                (st.status.clone(), st.revision)
            };
            if matches!(
                status.state,
                RetroAchievementsStatusState::SignedOut | RetroAchievementsStatusState::Invalid
            ) && status.revision == revision
                && (status.state == RetroAchievementsStatusState::Invalid
                    || self.ra_credentials().is_none())
            {
                return status;
            }
        }
        {
            let mut st = self.st();
            st.run_revision = st.revision;
        }
        let Some(creds) = self.ra_credentials() else {
            self.st().profile = None;
            self.clear_retro();
            {
                let mut st = self.st();
                st.synced_for.clear();
                st.recent_read_for.clear();
            }
            return self.set_status(status_of(RetroAchievementsStatusState::SignedOut));
        };
        let key = credential_key(Some(&creds));
        let synced_for = self.st().synced_for.clone();
        // A different account: the previous one's counts must not stay on the cards meanwhile.
        if !synced_for.is_empty() && synced_for != key {
            self.clear_retro();
        }
        let fresh = synced_for != key || self.st().profile.is_none();
        if mode == RetroMode::Full || fresh {
            // A re-check of the same account keeps showing it; a new one shows nobody until RetroAchievements answers.
            let checking = if synced_for == key {
                RetroAchievementsStatus {
                    state: RetroAchievementsStatusState::Checking,
                    message: None,
                    ..self.retro_status()
                }
            } else {
                status_of(RetroAchievementsStatusState::Checking)
            };
            self.set_status(checking);
            match (self.fetch_ra_profile)(creds.clone()).await {
                Ok(profile) => {
                    let found = profile.is_some();
                    self.st().profile = profile;
                    if !found {
                        return self.set_status(RetroAchievementsStatus {
                            message: Some(t_main(
                                "mainApp.ra.noUser",
                                Some(&translate_vars! { "user" => creds.username.as_str() }),
                            )),
                            ..status_of(RetroAchievementsStatusState::Invalid)
                        });
                    }
                }
                Err(err) => {
                    if is_ra_auth_error(&err) {
                        self.st().profile = None;
                        return self.set_status(RetroAchievementsStatus {
                            message: Some(t_main("mainApp.ra.keyRejected", None)),
                            ..status_of(RetroAchievementsStatusState::Invalid)
                        });
                    }
                    if mode == RetroMode::Due {
                        self.retro_runner.pause(Some(asked_wait(&err)));
                    }
                    return self.set_status(RetroAchievementsStatus {
                        message: Some(t_main(
                            "mainApp.ra.unreachable",
                            Some(&translate_vars! { "error" => describe_error(&err) }),
                        )),
                        ..status_of(RetroAchievementsStatusState::Error)
                    });
                }
            }
        }
        let profile = self.st().profile.clone();
        let Some(current) = profile else {
            // Unreachable while one pass runs at a time (TS asserted the profile).
            return self.retro_status();
        };
        let signed_in = RetroAchievementsStatus {
            user: Some(current.user.clone()),
            avatar: current.avatar.clone(),
            points: Some(current.points),
            softcore_points: Some(current.softcore_points),
            ..status_of(RetroAchievementsStatusState::SignedIn)
        };
        let roms: Vec<Game> = self.library.games().into_iter().filter(is_rom).collect();
        let rom_count = roms.len() as i64;
        let host_roms = self.remote_roms().await;
        let table = self.load_ra_scans().await;
        if self.is_disposed() {
            return self.retro_status();
        }
        let account = creds.username.to_lowercase();
        let now = now_ms();
        let sessions = last_session_times(&self.library.all_sessions().to_vec());
        let by_id: HashMap<&str, &Game> = roms
            .iter()
            .chain(host_roms.iter())
            .map(|g| (g.id.as_str(), g))
            .collect();
        let candidates: Vec<RomCandidate> = roms
            .iter()
            .map(local_candidate)
            .chain(host_roms.iter().map(remote_candidate))
            .collect();
        let list_fetched_at = self.st().list_fetched_at.clone();
        // Due: never read with this account, matched from another file since, played after its last read, or matched
        // with no game while a newer list of its console has come in since (a set may have been added; no request for
        // it).
        let due: Vec<&RomCandidate> = if mode == RetroMode::Full {
            candidates.iter().collect()
        } else {
            let entries = table.lock();
            let due: Vec<&RomCandidate> = candidates
                .iter()
                .filter(|c| {
                    let Some(entry) = entry_for(&entries, &c.id, &account) else {
                        return true;
                    };
                    if entry.from.as_deref() != Some(from_of(c).as_str()) {
                        return true;
                    }
                    if entry.ra_id.is_none_or(|ra_id| ra_id == 0)
                        && entry.none != Some(true)
                        && entry.scan.at.is_some()
                        && entry.scan.retry_at.is_none_or(|retry_at| retry_at == 0)
                    {
                        let newer = ra_console_for(&c.platform_id)
                            .and_then(|console_id| list_fetched_at.get(&console_id).copied());
                        if newer.is_some_and(|newer| newer > entry.list_at.unwrap_or(0)) {
                            return true;
                        }
                    }
                    let Some(game) = by_id.get(c.id.as_str()).copied() else {
                        return true;
                    };
                    scan_due(Some(&entry.scan), now, |since| {
                        played_after(game, &entry.scan, since, sessions.get(&c.id).copied())
                    })
                })
                .collect();
            due
        };
        // ROMs whose last read failed and still wait: the scan comes back for the first of them (a timer may fire a
        // little early, before its wait is over).
        let due_ids: HashSet<&str> = due.iter().map(|c| c.id.as_str()).collect();
        let mut waiting_until: Option<i64> = None;
        // Due ROMs already matched with this account: only their counts are read again.
        let mut known: IndexMap<String, i64> = IndexMap::new();
        let mut to_match: Vec<RomCandidate> = Vec::new();
        {
            let entries = table.lock();
            for c in &candidates {
                let retry_at = entry_for(&entries, &c.id, &account)
                    .and_then(|entry| entry.scan.retry_at)
                    .filter(|retry_at| *retry_at != 0);
                if let Some(retry_at) = retry_at {
                    if !due_ids.contains(c.id.as_str()) && retry_at > now {
                        waiting_until =
                            Some(waiting_until.map_or(retry_at, |until| until.min(retry_at)));
                    }
                }
            }
            for c in &due {
                let matched_before = entry_for(&entries, &c.id, &account)
                    .filter(|entry| {
                        mode == RetroMode::Due && entry.from.as_deref() == Some(from_of(c).as_str())
                    })
                    .and_then(|entry| entry.ra_id)
                    .filter(|ra_id| *ra_id != 0);
                match matched_before {
                    Some(ra_id) => {
                        known.insert(c.id.clone(), ra_id);
                    }
                    None => to_match.push((*c).clone()),
                }
            }
        }
        if let Some(waiting_until) = waiting_until {
            self.retro_runner.schedule(waiting_until - now_ms() + 1);
        }
        let read_recent = mode == RetroMode::Due && self.st().recent_read_for != key;
        if mode == RetroMode::Due && !fresh && due.is_empty() && !read_recent {
            return self.retro_status();
        }
        if mode == RetroMode::Full || fresh {
            self.set_status(RetroAchievementsStatus {
                state: RetroAchievementsStatusState::Checking,
                roms: Some(rom_count),
                ..signed_in.clone()
            });
        }
        let mut none: IndexSet<String> = IndexSet::new();
        let mut progress: HashMap<i64, Counts> = HashMap::new();
        // RetroAchievements games whose own read failed (that game only): their ROMs wait and are asked again.
        let mut failed_ra: HashSet<i64> = HashSet::new();
        let mut failure: Option<anyhow::Error> = None;
        let mut recent: Vec<RaRecentGame> = Vec::new();
        let mut recent_read = false;
        let asked = now_ms();
        let stop_for_game = || self.game_running();
        let outcome: anyhow::Result<MatchResult> = async {
            // The background pass stops when a game starts (no ROM is hashed while one runs); its end picks it up.
            let matched = self
                .match_roms(
                    &to_match,
                    &creds,
                    Some(&mut none),
                    if mode == RetroMode::Due {
                        Some(&stop_for_game)
                    } else {
                        None
                    },
                )
                .await?;
            if matched.stopped {
                return Ok(matched);
            }
            let wanted: IndexSet<i64> = matched
                .matches
                .values()
                .map(|game| game.id)
                .chain(known.values().copied())
                .collect();
            if !wanted.is_empty() && (mode == RetroMode::Full || wanted.len() > RA_PER_GAME_MAX) {
                for p in (self.fetch_ra_completion)(creds.clone()).await? {
                    progress.insert(
                        p.game_id,
                        Counts {
                            unlocked: p.unlocked,
                            total: p.total,
                        },
                    );
                }
            } else {
                // A few games (new, or played since): one request each gives their exact counts. One game's failure
                // is that game's: the others' answers are kept (a rate limit or no network stops the pass).
                for ra_id in &wanted {
                    match (self.fetch_ra_game)(*ra_id, creds.clone()).await {
                        Ok(info) => {
                            progress.insert(
                                *ra_id,
                                Counts {
                                    unlocked: info.as_ref().map_or(0, |info| info.unlocked),
                                    total: info.as_ref().map_or(0, |info| info.total),
                                },
                            );
                        }
                        Err(err) => {
                            if is_ra_auth_error(&err) || shared_failure(&err) {
                                return Err(err);
                            }
                            failed_ra.insert(*ra_id);
                            self.log.warn(format!(
                                "retroachievements: game {ra_id} could not be read: {}",
                                describe_error(&err)
                            ));
                            failure = Some(err);
                        }
                    }
                }
            }
            Ok(matched)
        }
        .await;
        let matched = match outcome {
            Ok(matched) => matched,
            Err(err) => {
                if is_ra_auth_error(&err) {
                    return self.set_status(RetroAchievementsStatus {
                        message: Some(t_main("mainApp.ra.keyRejected", None)),
                        ..status_of(RetroAchievementsStatusState::Invalid)
                    });
                }
                self.log.warn(format!(
                    "retroachievements: sync failed: {}",
                    describe_error(&err)
                ));
                // The due ROMs stay due; the scan waits a while (longer each failure in a row) before it asks again.
                if mode == RetroMode::Due {
                    self.retro_runner.pause(Some(asked_wait(&err)));
                }
                return self.set_status(RetroAchievementsStatus {
                    roms: Some(rom_count),
                    message: Some(t_main(
                        "mainApp.ra.syncFailed",
                        Some(&translate_vars! { "error" => describe_error(&err) }),
                    )),
                    ..signed_in
                });
            }
        };
        if matched.stopped {
            self.st().retro_deferred = true;
            return self.set_status(RetroAchievementsStatus {
                roms: Some(rom_count),
                ..signed_in
            });
        }
        // The recently played list on its own: its failure keeps what the pass found (it is asked again next pass).
        if read_recent {
            match (self.fetch_ra_recent)(creds.clone()).await {
                Ok(list) => {
                    recent = list;
                    recent_read = true;
                }
                Err(err) => {
                    if is_ra_auth_error(&err) {
                        return self.set_status(RetroAchievementsStatus {
                            message: Some(t_main("mainApp.ra.keyRejected", None)),
                            ..status_of(RetroAchievementsStatusState::Invalid)
                        });
                    }
                    self.log.warn(format!(
                        "retroachievements: the recently played list could not be read: {}",
                        describe_error(&err)
                    ));
                }
            }
        }
        // Signed out or switched accounts meanwhile: these answers belong to nobody on screen now.
        if self.is_disposed() || credential_key(self.ra_credentials().as_ref()) != key {
            return self.retro_status();
        }
        if recent_read {
            self.st().recent_read_for = key.clone();
        }
        let matches = &matched.matches;
        // ROMs that could not be told this pass: their game's read failed, or their console's list did.
        let mut failed_ids: IndexSet<String> = matched.unsure.clone();
        for (rom_id, game) in matches {
            if failed_ra.contains(&game.id) {
                failed_ids.insert(rom_id.clone());
            }
        }
        for (rom_id, ra_id) in &known {
            if failed_ra.contains(ra_id) {
                failed_ids.insert(rom_id.clone());
            }
        }
        let mut changed: Vec<String> = Vec::new();
        // What this pass found for each ROM: its RetroAchievements game, and its counts when read.
        let mut found: IndexMap<String, RomFound> = IndexMap::new();
        for (rom_id, game) in matches {
            if failed_ids.contains(rom_id) {
                continue;
            }
            let p = progress.get(&game.id);
            let total = p
                .map(|p| p.total)
                .filter(|total| *total != 0)
                .unwrap_or(game.achievements);
            if total <= 0 {
                none.insert(rom_id.clone());
                continue;
            }
            found.insert(
                rom_id.clone(),
                RomFound {
                    ra_id: game.id,
                    counts: Some(Counts {
                        unlocked: p.map_or(0, |p| p.unlocked).min(total),
                        total,
                    }),
                },
            );
        }
        for (rom_id, ra_id) in &known {
            if failed_ids.contains(rom_id) {
                continue;
            }
            let counts = progress
                .get(ra_id)
                .filter(|p| p.total > 0)
                .map(|p| clamp_counts(p.unlocked, p.total));
            found.insert(
                rom_id.clone(),
                RomFound {
                    ra_id: *ra_id,
                    counts,
                },
            );
        }
        // Played lately on any device: the counts of every ROM of that game the scan matched, not only the due ones.
        let recent_by_id: HashMap<i64, &RaRecentGame> =
            recent.iter().map(|r| (r.game_id, r)).collect();
        if !recent_by_id.is_empty() {
            let entries = table.lock();
            for c in &candidates {
                if found.contains_key(&c.id) || none.contains(&c.id) || failed_ids.contains(&c.id) {
                    continue;
                }
                let Some(entry) = entry_for(&entries, &c.id, &account) else {
                    continue;
                };
                let Some(ra_id) = entry.ra_id.filter(|ra_id| *ra_id != 0) else {
                    continue;
                };
                let Some(r) = recent_by_id.get(&ra_id).filter(|r| r.total > 0) else {
                    continue;
                };
                let played_at = r
                    .last_played
                    .as_deref()
                    .filter(|played| !played.is_empty())
                    .and_then(date_parse_ms);
                if let (Some(played_at), Some(at)) = (played_at, entry.scan.at) {
                    if played_at <= at {
                        continue;
                    }
                }
                found.insert(
                    c.id.clone(),
                    RomFound {
                        ra_id,
                        counts: Some(clamp_counts(r.unlocked, r.total)),
                    },
                );
            }
        }
        for (rom_id, f) in &found {
            if !is_remote_id(rom_id) {
                if let Some(counts) = f.counts {
                    let mut sources = IndexMap::new();
                    sources.insert(RA_SOURCE.to_string(), f.ra_id.to_string());
                    if self.write_counts(rom_id, counts, Some(sources)) {
                        changed.push(rom_id.clone());
                    }
                }
            }
            self.st().cache.remove(rom_id);
        }
        // What the sync found without achievements is marked (the game page leaves its section out). A mark stays
        // until a sync matches the ROM (its counts and game id replace it): a sync that could not tell does not undo
        // it.
        for id in &none {
            if !is_remote_id(id) {
                self.mark_none(id, &mut changed);
            }
        }
        // The record: when each ROM was read, and for a host's ROM what this account found. The ROMs that could not
        // be told are not read yet: each waits out a growing pause (scan_scheduler.rs fail_entries) and is asked
        // again.
        let mut host_changed = false;
        let recorded: HashSet<&str> = due
            .iter()
            .map(|c| c.id.as_str())
            .chain(found.keys().map(String::as_str))
            .collect();
        let retry = {
            let mut entries = table.lock();
            for c in &candidates {
                let from = from_of(c);
                let before = entry_for(&entries, &c.id, &account).cloned();
                if failed_ids.contains(&c.id) {
                    let mut entry = before
                        .filter(|before| before.from.as_deref() == Some(from.as_str()))
                        .unwrap_or_default();
                    entry.account = Some(account.clone());
                    entry.from = Some(from);
                    entries.insert(c.id.clone(), entry);
                    continue;
                }
                if !recorded.contains(c.id.as_str()) {
                    continue;
                }
                let Some(game) = by_id.get(c.id.as_str()).copied() else {
                    continue;
                };
                let f = found.get(&c.id);
                let mut entry = RaScanEntry {
                    scan: read_entry(game, before.as_ref().map(|before| &before.scan), asked),
                    account: Some(account.clone()),
                    from: Some(from),
                    ..Default::default()
                };
                if let Some(f) = f {
                    entry.ra_id = Some(f.ra_id);
                } else if none.contains(&c.id) {
                    entry.none = Some(true);
                } else {
                    entry.list_at = Some(
                        matched
                            .list_at
                            .get(&c.id)
                            .copied()
                            .or(before.as_ref().and_then(|before| before.list_at))
                            .unwrap_or(0),
                    );
                }
                if is_remote_id(&c.id) {
                    let counts = f.and_then(|f| f.counts).or_else(|| {
                        let f = f?;
                        let before = before.as_ref()?;
                        let total = before.total.filter(|total| *total != 0)?;
                        (before.ra_id == Some(f.ra_id)).then_some(Counts {
                            unlocked: before.unlocked.unwrap_or(0),
                            total,
                        })
                    });
                    if let Some(counts) = counts {
                        entry.unlocked = Some(counts.unlocked);
                        entry.total = Some(counts.total);
                    }
                    let before_of = before.as_ref();
                    if before_of.and_then(|before| before.ra_id) != entry.ra_id
                        || before_of.and_then(|before| before.none) != entry.none
                        || before_of.and_then(|before| before.unlocked) != entry.unlocked
                        || before_of.and_then(|before| before.total) != entry.total
                    {
                        host_changed = true;
                    }
                }
                entries.insert(c.id.clone(), entry);
            }
            if failed_ids.is_empty() {
                f64::INFINITY
            } else {
                let ids: Vec<String> = failed_ids.iter().cloned().collect();
                // No error of its own (a console's list that failed): no wait was asked for.
                let no_error = anyhow::anyhow!("");
                fail_entries(
                    &mut entries,
                    &ids,
                    self.ra_backoff_ms,
                    failure.as_ref().unwrap_or(&no_error),
                    None,
                )
            }
        };
        self.ra_record.save().await;
        let changed_count = changed.len();
        self.announce(changed);
        if host_changed {
            let remote_source = self.st().remote_source.clone();
            if let Some(remote_source) = remote_source {
                remote_source.changed();
            }
        }
        self.st().synced_for = key;
        let local_matched = if mode == RetroMode::Full {
            matches
                .keys()
                .filter(|id| !is_remote_id(id) && !failed_ids.contains(*id))
                .count()
        } else {
            let entries = table.lock();
            let matched_roms = roms
                .iter()
                .filter(|g| {
                    entry_for(&entries, &g.id, &account)
                        .and_then(|entry| entry.ra_id)
                        .is_some_and(|ra_id| ra_id != 0)
                })
                .count();
            matched_roms
        };
        self.log.info(format!(
            "retroachievements: {}, {} of {} ROM(s) matched, {} read, {} changed{}{}",
            current.user,
            local_matched,
            roms.len(),
            due.len(),
            changed_count,
            if failed_ids.is_empty() {
                String::new()
            } else {
                format!(", {} to ask again", failed_ids.len())
            },
            if host_roms.is_empty() {
                String::new()
            } else {
                format!("; {} host ROM(s)", host_roms.len())
            }
        ));
        if retry.is_finite() {
            self.retro_runner.schedule(retry as i64 - now_ms());
        }
        self.retro_runner.passed();
        self.set_status(RetroAchievementsStatus {
            roms: Some(rom_count),
            matched: Some(local_matched as i64),
            synced_at: Some(now_iso()),
            ..signed_in
        })
    }

    /// One pass at a time; a full pass asked for during one runs after it (a due pass asked then is part of it).
    fn queue_retro(
        self: &Arc<Self>,
        mode: RetroMode,
    ) -> BoxFuture<'static, RetroAchievementsStatus> {
        if self.is_disposed() {
            return futures::future::ready(self.retro_status()).boxed();
        }
        let run = {
            let mut st = self.st();
            match st.retro_run.clone() {
                Some(run) => {
                    if mode == RetroMode::Full || st.retro_again.is_none() {
                        st.retro_again = Some(mode);
                    }
                    run
                }
                None => {
                    let this = self.clone();
                    // The task waits for the state's lock first, so `retro_run` is set before it does anything.
                    let run: RetroTask = self.spawn_shared(async move {
                        // Only for a pass that panicked or was cancelled: one that ends clears `retro_run` below.
                        let mut done = OnDrop(Some({
                            let this = this.clone();
                            move || {
                                this.st().retro_run = None;
                            }
                        }));
                        let mut next = mode;
                        loop {
                            this.st().retro_again = None;
                            let result = this.run_retro_sync(next).await;
                            // Looked at and ended under one lock: a pass asked for from another thread is either seen
                            // here or starts a run of its own, never lost in between.
                            let again = {
                                let mut st = this.st();
                                let again = st.retro_again.filter(|_| !this.is_disposed());
                                if again.is_none() {
                                    st.retro_run = None;
                                }
                                again
                            };
                            match again {
                                Some(again) => next = again,
                                None => {
                                    done.0 = None;
                                    return result;
                                }
                            }
                        }
                    });
                    st.retro_run = Some(run.clone());
                    run
                }
            }
        };
        let this = self.clone();
        async move {
            match run.await {
                Some(status) => status,
                None => this.retro_status(),
            }
        }
        .boxed()
    }

    fn sync_retro(self: &Arc<Self>) -> BoxFuture<'static, RetroAchievementsStatus> {
        self.queue_retro(RetroMode::Full)
    }

    /// A play session of a ROM ended (here, or a host's ROM streamed): the scan reads it again.
    fn retro_played(self: &Arc<Self>, game_id: &str, ended_at: &str) {
        if self.is_disposed() {
            return;
        }
        let local_rom = self
            .library
            .get_game(game_id)
            .is_some_and(|game| is_rom(&game));
        if !local_rom && !is_remote_id(game_id) {
            // Another game ended: a pass (or hashing) held back while it ran goes on.
            let (retro_deferred, hash_deferred) = {
                let st = self.st();
                (st.retro_deferred, st.hash_deferred)
            };
            if retro_deferred {
                self.retro_runner.kick();
            }
            if hash_deferred {
                self.hash_runner.kick();
            }
            return;
        }
        let ended = date_parse_ms(ended_at);
        self.st().cache.remove(game_id);
        let this = self.clone();
        let game_id = game_id.to_string();
        // PORT-NOTE: TS logged a failure of this chain ("could not note a play session"); nothing in it can fail here
        // (a record that cannot be saved reports itself).
        self.spawn(async move {
            let table = this.load_ra_scans().await;
            {
                let mut entries = table.lock();
                if let Some(entry) = entries.get_mut(&game_id) {
                    entry.scan.played_at = Some(ended.unwrap_or_else(now_ms));
                }
            }
            this.ra_record.save().await;
            this.retro_runner.kick();
        });
    }

    /// A paired host's ROM: this PC's own RetroAchievements counts of it (ra-scans.json), when this account read it.
    fn remote_retro(&self, game_id: &str) -> Option<RemoteRetroCounts> {
        let creds = self.ra_credentials()?;
        let table = self.ra_record.loaded()?;
        let entries = table.lock();
        let entry = entry_for(&entries, game_id, &creds.username.to_lowercase())?;
        let at = entry.scan.at?;
        if entry.none == Some(true) {
            return Some(remote_retro_none());
        }
        let ra_id = entry.ra_id.filter(|ra_id| *ra_id != 0)?;
        let total = entry.total.filter(|total| *total != 0)?;
        Some(remote_retro_counts(
            ra_id,
            entry.unlocked.unwrap_or(0).min(total),
            total,
            iso_of(at),
        ))
    }

    /// A paired host's ROM's list with this PC's account: by the game the scan matched, or matched now.
    async fn load_remote_rom(self: &Arc<Self>, game_id: &str) -> anyhow::Result<RemoteRomRead> {
        let Some(creds) = self.ra_credentials() else {
            return Ok(RemoteRomRead::Host);
        };
        let Some(game) = self
            .remote_roms()
            .await
            .into_iter()
            .find(|g| g.id == game_id)
        else {
            return Ok(RemoteRomRead::Host);
        };
        let asked = credential_key(Some(&creds));
        let account = creds.username.to_lowercase();
        let table = self.load_ra_scans().await;
        let candidate = remote_candidate(&game);
        let from = from_of(&candidate);
        let entry = {
            let entries = table.lock();
            entry_for(&entries, game_id, &account).cloned()
        };
        let same_file = entry
            .as_ref()
            .is_some_and(|entry| entry.from.as_deref() == Some(from.as_str()));
        let known = entry
            .as_ref()
            .filter(|_| same_file)
            .and_then(|entry| entry.ra_id)
            .filter(|ra_id| *ra_id != 0);
        let ra_id = match known {
            Some(ra_id) => ra_id,
            None => {
                // This account found no achievements for it: the card shows none either, so no other account's list
                // does.
                if same_file && entry.as_ref().is_some_and(|entry| entry.none == Some(true)) {
                    return Ok(RemoteRomRead::None);
                }
                let matched = self
                    .match_roms(std::slice::from_ref(&candidate), &creds, None, None)
                    .await?;
                // RetroAchievements does not know it (by the host's hash or its title): the host's list is all there
                // may be.
                match matched.matches.get(game_id) {
                    Some(matched) => matched.id,
                    None => return Ok(RemoteRomRead::Host),
                }
            }
        };
        let at = now_ms();
        let info = (self.fetch_ra_game)(ra_id, creds.clone()).await?;
        if credential_key(self.ra_credentials().as_ref()) != asked {
            return Ok(RemoteRomRead::Host);
        }
        let counted = info.as_ref().filter(|info| info.total > 0);
        let next = RaScanEntry {
            scan: read_entry(&game, entry.as_ref().map(|entry| &entry.scan), at),
            account: Some(account),
            from: Some(from),
            ra_id: Some(ra_id),
            unlocked: counted.map(|info| info.unlocked),
            total: counted.map(|info| info.total),
            ..Default::default()
        };
        let changed = entry.as_ref().and_then(|entry| entry.ra_id) != next.ra_id
            || entry.as_ref().and_then(|entry| entry.unlocked) != next.unlocked
            || entry.as_ref().and_then(|entry| entry.total) != next.total;
        table.lock().insert(game_id.to_string(), next);
        self.ra_record.save().await;
        if changed {
            let remote_source = self.st().remote_source.clone();
            if let Some(remote_source) = remote_source {
                remote_source.changed();
            }
        }
        Ok(match info {
            Some(info) => RemoteRomRead::List { info },
            None => RemoteRomRead::Host,
        })
    }

    // --- Settings edits ---------------------------------------------------------------

    /// Run a Steam sync (`steam`) or a full RetroAchievements sync once a Settings edit settles; an edit meanwhile
    /// starts the wait over.
    fn settle(self: &Arc<Self>, steam: bool) {
        let Some(runtime) = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone())
        else {
            return;
        };
        let weak = Arc::downgrade(self);
        let delay = self.settings_delay_ms;
        let mut guard = self.st();
        let st = &mut *guard;
        st.timers += 1;
        let id = st.timers;
        let task = runtime.spawn(async move {
            pause(delay).await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            {
                let mut guard = this.st();
                let st = &mut *guard;
                let slot = if steam {
                    &mut st.steam_timer
                } else {
                    &mut st.settings_timer
                };
                if slot.as_ref().is_some_and(|(current, _)| *current == id) {
                    *slot = None;
                }
            }
            // Not waited for: the pass runs on its own, and a later edit must not cut it short with this timer.
            if steam {
                drop(this.sync_steam());
            } else {
                drop(this.sync_retro());
            }
        });
        let slot = if steam {
            &mut st.steam_timer
        } else {
            &mut st.settings_timer
        };
        if let Some((_, previous)) = slot.replace((id, task.abort_handle())) {
            previous.abort();
        }
    }

    fn settings_changed(self: &Arc<Self>) {
        if self.is_disposed() {
            return;
        }
        let next_steam = steam_key_of(&self.settings);
        let steam_changed = {
            let mut st = self.st();
            if next_steam != st.last_steam_key {
                st.last_steam_key = next_steam;
                true
            } else {
                false
            }
        };
        if steam_changed {
            // Counts read with the old key (or its SteamID64) are not this one's; the account or new key refills them.
            self.reset_steam();
            self.settle(true);
        }
        let next = credential_key(self.ra_credentials().as_ref());
        {
            let mut st = self.st();
            if next == st.last_creds {
                return;
            }
            st.last_creds = next;
            st.revision += 1;
            st.cache.retain(|_, entry| entry.key == "steam");
        }
        self.settle(false);
    }

    // --- Epic ------------------------------------------------------------------------

    /// Epic is signed in: counts the Steam scan wrote on an Epic game (or Steam's "none" mark) belong to another copy,
    /// they leave the card. Counts Epic gave stay. Signed out of Epic, nothing is taken.
    fn drop_steam_from_epic_games(&self) {
        let mut ids: Vec<String> = Vec::new();
        for game in self.library.games() {
            if !self.epic_owns(&game) {
                continue;
            }
            if source_of(&game, STEAM_ACHIEVEMENTS_SOURCE).is_none() {
                continue;
            }
            if source_of(&game, EPIC_ACHIEVEMENTS_SOURCE)
                .is_some_and(|epic| epic != STORE_ACHIEVEMENTS_NONE)
            {
                continue;
            }
            if has_source(&game, RECOMP_ACHIEVEMENTS_SOURCE) {
                continue;
            }
            ids.push(game.id);
        }
        if ids.is_empty() {
            return;
        }
        {
            let mut st = self.st();
            for id in &ids {
                st.cache.remove(id);
            }
        }
        self.announce(
            self.library
                .clear_achievements(&ids, Some(STEAM_ACHIEVEMENTS_SOURCE)),
        );
    }

    // --- recompilations -------------------------------------------------------------

    /// Whether a card carries counts from a recompilation that no longer gives them.
    fn stale_recomp(game: &Game) -> bool {
        source_of(game, RECOMP_ACHIEVEMENTS_SOURCE)
            .filter(|from| !from.is_empty())
            .is_some_and(|from| {
                game.remote.is_none() && recomp_achievements_for(game).as_deref() != Some(from)
            })
    }

    fn forget_stale_recomp(&self) {
        if self.is_disposed() {
            return;
        }
        let ids: Vec<String> = self
            .library
            .games()
            .into_iter()
            .filter(Self::stale_recomp)
            .map(|g| g.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        {
            let mut st = self.st();
            for id in &ids {
                st.cache.remove(id);
            }
        }
        self.announce(
            self.library
                .clear_achievements(&ids, Some(RECOMP_ACHIEVEMENTS_SOURCE)),
        );
    }

    // --- one game -------------------------------------------------------------------

    /// A recompilation's achievements (the one Play starts), its counts written to the card when it has a list.
    async fn load_recomp(
        &self,
        game: &Game,
        recomp_id: &str,
    ) -> anyhow::Result<Option<AchievementsInfo>> {
        let reader = self.st().recomp_reader.clone();
        let Some(reader) = reader else {
            return Ok(None);
        };
        let info = recomp_read(&reader, game, recomp_id).await?;
        if let Some(info) = &info {
            if info.total > 0 {
                let mut sources = IndexMap::new();
                sources.insert(
                    RECOMP_ACHIEVEMENTS_SOURCE.to_string(),
                    recomp_id.to_string(),
                );
                if self.write_counts(
                    &game.id,
                    Counts {
                        unlocked: info.unlocked,
                        total: info.total,
                    },
                    Some(sources),
                ) {
                    self.announce(vec![game.id.clone()]);
                }
            }
        }
        Ok(info)
    }

    /// Whether Epic's scan answers for the game's page (also with a Steam app id, while Epic is signed in).
    fn epic_reads(&self, game: &Game) -> bool {
        self.epic_scan.handles(game)
            && (self.epic_owns(game) || steam_app_id(game).is_none_or(|app_id| app_id == 0))
    }

    async fn load(self: &Arc<Self>, game: &Game) -> anyhow::Result<Option<AchievementsInfo>> {
        // Play starts a recompilation PlayOut reads achievements of: its achievements, not RetroAchievements'.
        if let Some(recomp_id) = recomp_achievements_for(game).filter(|id| !id.is_empty()) {
            return self.load_recomp(game, &recomp_id).await;
        }
        // Counts left from a recompilation no longer installed (or no longer the one Play starts) go first.
        if Self::stale_recomp(game) {
            self.announce(
                self.library
                    .clear_achievements(&[game.id.clone()], Some(RECOMP_ACHIEVEMENTS_SOURCE)),
            );
        }
        if game.source == SourceId::Rom {
            let Some(creds) = self.ra_credentials() else {
                return Ok(None);
            };
            let asked = credential_key(Some(&creds));
            let ra_id = match positive_integer(source_of(game, RA_SOURCE)) {
                Some(ra_id) => ra_id,
                None => {
                    let candidate = local_candidate(game);
                    let matched = self
                        .match_roms(std::slice::from_ref(&candidate), &creds, None, None)
                        .await?;
                    match matched.matches.get(&game.id) {
                        Some(matched) => matched.id,
                        None => return Ok(None),
                    }
                }
            };
            let info = (self.fetch_ra_game)(ra_id, creds.clone()).await?;
            // Signed out or switched accounts meanwhile: this answer belongs to nobody on screen now.
            if credential_key(self.ra_credentials().as_ref()) != asked {
                return Ok(None);
            }
            if let Some(info) = &info {
                let mut sources = IndexMap::new();
                sources.insert(RA_SOURCE.to_string(), ra_id.to_string());
                if self.write_counts(
                    &game.id,
                    Counts {
                        unlocked: info.unlocked,
                        total: info.total,
                    },
                    Some(sources),
                ) {
                    self.announce(vec![game.id.clone()]);
                }
            }
            return Ok(info);
        }
        // A GOG game without a Steam app id: GOG's own achievements, with the GOG account signed in to PlayOut.
        if self.gog_scan.handles(game) {
            return self.gog_scan.load(game).await;
        }
        // An Epic game: Epic's own achievements, with the Epic account signed in to PlayOut (also with a Steam app id).
        if self.epic_reads(game) {
            self.drop_steam_from_epic_games();
            return self.epic_scan.load(game).await;
        }
        let Some(app_id) = steam_app_id(game).filter(|app_id| *app_id != 0) else {
            return Ok(None);
        };
        // Steam said the game has none: nothing to ask (the Steam scan asks again once it is played).
        if known_without_steam_achievements(game) {
            return Ok(None);
        }
        let scanned = self.scan_app_id(game).is_some_and(|app_id| app_id != 0);
        let entry: Option<SteamScanEntry> = if scanned {
            let table = self.load_scans().await;
            let entries = table.lock();
            let entry = entries.get(&game.id).cloned();
            entry
        } else {
            None
        };
        // A new metadata match dropped the mark, but nothing changed since Steam said "none": it goes back on.
        if entry.as_ref().is_some_and(|entry| entry.none == Some(true))
            && game.metadata.achievements.is_none()
            && !self.steam_due(
                game,
                entry.as_ref(),
                now_ms(),
                self.last_sessions(Some(&game.id)).get(&game.id).copied(),
            )
        {
            let mut restored: Vec<String> = Vec::new();
            if self.restore_none(game, entry.as_ref(), &mut restored) {
                self.announce(restored);
                return Ok(None);
            }
        }
        let generation = self.st().steam_generation;
        let asked = now_ms();
        let fetch = self.fetch_steam_game.clone();
        let info = self
            .with_steam(move |credential| fetch(app_id, credential), false)
            .await?;
        if generation != self.st().steam_generation {
            return Ok(None);
        }
        if let Some(info) = info {
            let mut changed: Vec<String> = Vec::new();
            self.write_steam_counts(
                &game.id,
                Counts {
                    unlocked: info.unlocked,
                    total: info.total,
                },
                &mut changed,
            );
            self.announce(changed);
            if scanned {
                let this = self.clone();
                let game_id = game.id.clone();
                self.spawn(async move { this.note_steam_read(&game_id, asked, false).await });
            }
            return Ok(Some(info));
        }
        // Nothing with the account (or no account): Steam's own list, read without one, says whether the game has
        // achievements at all. Only its "none" is kept; signed out or a failed request leave the page as it was.
        // A check that found achievements is not repeated on every open while the game is not played.
        let checked = self.st().keyless_checked.get(&app_id).copied();
        if checked.is_some_and(|checked| now_ms() - checked < KEYLESS_CHECK_TTL_MS) {
            return Ok(None);
        }
        let total = match (self.fetch_steam_count)(app_id).await {
            Ok(total) => total,
            Err(err) => {
                self.log.debug(format!(
                    "steam: could not check whether {app_id} has achievements: {}",
                    describe_error(&err)
                ));
                return Ok(None);
            }
        };
        if generation != self.st().steam_generation {
            return Ok(None);
        }
        if total == Some(0) && game.remote.is_none() {
            let mut changed: Vec<String> = Vec::new();
            self.mark_steam_none(&game.id, &mut changed);
            self.announce(changed);
            if scanned {
                let this = self.clone();
                let game_id = game.id.clone();
                self.spawn(async move { this.note_steam_read(&game_id, asked, true).await });
            }
        } else if total.is_some_and(|total| total != 0) {
            // Remembered here only: the scan still reads the game's counts once an account can.
            self.st().keyless_checked.insert(app_id, now_ms());
        }
        Ok(None)
    }

    async fn get(self: &Arc<Self>, game_id: &str) -> Option<AchievementsInfo> {
        let game = self.library.get_game(game_id)?;
        let key = match recomp_achievements_for(&game).filter(|id| !id.is_empty()) {
            Some(recomp_id) => recomp_key(&recomp_id),
            None if game.source == SourceId::Rom => credential_key(self.ra_credentials().as_ref()),
            None if self.gog_scan.handles(&game) => format!("gog:{}", main_language()),
            None if self.epic_reads(&game) => format!("epic:{}", main_language()),
            None => "steam".to_string(),
        };
        let task = {
            let mut st = self.st();
            if let Some(cached) = st.cache.get(game_id) {
                if cached.key == key && now_ms() - cached.at < LIVE_TTL_MS {
                    return Some(cached.info.clone());
                }
            }
            match st.inflight.get(game_id) {
                Some(running) => running.clone(),
                None => {
                    let this = self.clone();
                    let game_id = game_id.to_string();
                    let task: InfoTask = self.spawn_shared({
                        let game_id = game_id.clone();
                        async move {
                            let _done = OnDrop(Some({
                                let this = this.clone();
                                let game_id = game_id.clone();
                                move || {
                                    this.st().inflight.remove(&game_id);
                                }
                            }));
                            match this.load(&game).await {
                                Ok(info) => {
                                    // Only answers are kept: "nothing" may just mean not signed in yet, and the next
                                    // open asks again.
                                    if let Some(info) = &info {
                                        this.st().cache.insert(
                                            game_id.clone(),
                                            CacheEntry {
                                                at: now_ms(),
                                                key,
                                                info: info.clone(),
                                            },
                                        );
                                    }
                                    info
                                }
                                Err(err) => {
                                    // Not cached: the next open tries again.
                                    this.log.warn(format!(
                                        "achievements for {game_id} failed: {}",
                                        describe_error(&err)
                                    ));
                                    None
                                }
                            }
                        }
                    });
                    st.inflight.insert(game_id, task.clone());
                    task
                }
            }
        };
        task.await.flatten()
    }

    /// A paired host's ROM's list with this PC's account, cached like a game of this PC's. A failed read fails when
    /// this PC's counts of the ROM are on its card (the host's list would show another account's unlocks under them);
    /// with none on the card the host's list is asked instead, as it is for a ROM this PC cannot read.
    async fn get_remote(self: &Arc<Self>, game_id: &str) -> anyhow::Result<RemoteRomRead> {
        if !is_remote_id(game_id) {
            return Ok(RemoteRomRead::Host);
        }
        let Some(creds) = self.ra_credentials() else {
            return Ok(RemoteRomRead::Host);
        };
        let key = format!("ra:{}", credential_key(Some(&creds)));
        let task = {
            let mut st = self.st();
            if let Some(cached) = st.cache.get(game_id) {
                if cached.key == key && now_ms() - cached.at < LIVE_TTL_MS {
                    return Ok(RemoteRomRead::List {
                        info: cached.info.clone(),
                    });
                }
            }
            match st.remote_inflight.get(game_id) {
                Some(running) => running.clone(),
                None => {
                    let this = self.clone();
                    let game_id = game_id.to_string();
                    let task: RemoteTask = self.spawn_shared({
                        let game_id = game_id.clone();
                        async move {
                            let _done = OnDrop(Some({
                                let this = this.clone();
                                let game_id = game_id.clone();
                                move || {
                                    this.st().remote_inflight.remove(&game_id);
                                }
                            }));
                            match this.load_remote_rom(&game_id).await {
                                Ok(read) => {
                                    if let RemoteRomRead::List { info } = &read {
                                        this.st().cache.insert(
                                            game_id.clone(),
                                            CacheEntry {
                                                at: now_ms(),
                                                key,
                                                info: info.clone(),
                                            },
                                        );
                                    }
                                    Ok(read)
                                }
                                Err(err) => {
                                    this.log.warn(format!(
                                        "achievements for {game_id} failed: {}",
                                        describe_error(&err)
                                    ));
                                    if this.remote_retro(&game_id).is_some() {
                                        return Err(SharedError::new(err));
                                    }
                                    Ok(RemoteRomRead::Host)
                                }
                            }
                        }
                    });
                    st.remote_inflight.insert(game_id, task.clone());
                    task
                }
            }
        };
        match task.await {
            Some(Ok(read)) => Ok(read),
            Some(Err(err)) => Err(err.into_error()),
            None => Err(anyhow::anyhow!(
                "the achievements of {game_id} were not read"
            )),
        }
    }

    fn recomp_tried_file(&self) -> PathBuf {
        self.cache_dir.join("recomp-achievements-tried.json")
    }

    async fn load_recomp_tried(&self) {
        if self.st().recomp_tried.is_some() {
            return;
        }
        let mut read: IndexMap<String, String> = IndexMap::new();
        if let Ok(text) = tokio::fs::read_to_string(self.recomp_tried_file()).await {
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            if let Ok(Value::Object(lines)) = serde_json::from_str::<Value>(text) {
                for (game_id, recomp_id) in lines {
                    // A line that is not a recompilation id never names one (TS compared it as it was).
                    if let Value::String(recomp_id) = recomp_id {
                        read.insert(game_id, recomp_id);
                    }
                }
            }
        }
        let mut st = self.st();
        if st.recomp_tried.is_none() {
            st.recomp_tried = Some(read);
        }
    }

    async fn save_recomp_tried(&self) {
        let write = {
            let mut st = self.st();
            let Some(tried) = st.recomp_tried.as_mut() else {
                return;
            };
            tried.retain(|id, _| self.library.get_game(id).is_some());
            self.writer.write(self.recomp_tried_file(), &*tried)
        };
        if let Err(err) = write.await {
            self.log.warn(format!(
                "recomp achievements: could not save what was read: {}",
                describe_error(&err)
            ));
        }
    }

    /// Read a recompilation's achievements for a game; a read that gave no counts is remembered (see `recomp_tried`).
    async fn read_recomp_once(&self, game: &Game, recomp_id: &str) -> bool {
        self.load_recomp_tried().await;
        let mut dirty = false;
        match self.load_recomp(game, recomp_id).await {
            Ok(info) => {
                let mut guard = self.st();
                let st = &mut *guard;
                if let Some(info) = &info {
                    st.cache.insert(
                        game.id.clone(),
                        CacheEntry {
                            at: now_ms(),
                            key: recomp_key(recomp_id),
                            info: info.clone(),
                        },
                    );
                }
                let tried = st.recomp_tried.get_or_insert_with(IndexMap::new);
                if info.as_ref().is_none_or(|info| info.total <= 0) {
                    dirty = tried.get(&game.id).map(String::as_str) != Some(recomp_id);
                    tried.insert(game.id.clone(), recomp_id.to_string());
                } else if tried.shift_remove(&game.id).is_some() {
                    dirty = true;
                }
            }
            Err(err) => self.log.warn(format!(
                "achievements for {} from {recomp_id} failed: {}",
                game.id,
                describe_error(&err)
            )),
        }
        dirty
    }

    /// `ids`: these recompilations changed (`recomp:changed`), read again for their games without counts. None: the
    /// start-up read (after a short wait, never while a game runs) of the installed recompilations whose games have no
    /// counts of theirs yet and were not read before.
    async fn recomp_changed(&self, ids: Option<Vec<String>>) {
        if self.is_disposed() || self.st().recomp_reader.is_none() {
            return;
        }
        if ids.is_none() {
            pause(self.recomp_start_delay_ms).await;
            if self.is_disposed() {
                return;
            }
            if self.game_running() {
                self.st().recomp_start_pending = true;
                return;
            }
            self.st().recomp_start_pending = false;
        }
        let wanted: Option<HashSet<String>> = ids.map(|ids| ids.into_iter().collect());
        self.load_recomp_tried().await;
        let mut dirty = false;
        if let Some(wanted) = &wanted {
            let mut st = self.st();
            if let Some(tried) = st.recomp_tried.as_mut() {
                let before = tried.len();
                tried.retain(|_, recomp_id| !wanted.contains(recomp_id));
                if tried.len() != before {
                    dirty = true;
                }
            }
        }
        for game in self.library.games() {
            if self.is_disposed() {
                return;
            }
            let Some(recomp_id) = recomp_achievements_for(&game).filter(|id| !id.is_empty()) else {
                continue;
            };
            if wanted
                .as_ref()
                .is_some_and(|wanted| !wanted.contains(&recomp_id))
            {
                continue;
            }
            // Already read for this recompilation: the play sessions keep it current (recomp_played).
            if source_of(&game, RECOMP_ACHIEVEMENTS_SOURCE) == Some(recomp_id.as_str()) {
                continue;
            }
            if wanted.is_none() {
                let tried_already = self
                    .st()
                    .recomp_tried
                    .as_ref()
                    .and_then(|tried| tried.get(&game.id))
                    .is_some_and(|tried| *tried == recomp_id);
                if tried_already {
                    continue;
                }
                if self.game_running() {
                    self.st().recomp_start_pending = true;
                    break;
                }
            }
            if self.read_recomp_once(&game, &recomp_id).await {
                dirty = true;
            }
        }
        if dirty {
            self.save_recomp_tried().await;
        }
    }

    async fn recomp_played(&self, recomp_id: &str) {
        if self.is_disposed() {
            return;
        }
        // The unlock file may have just appeared (the first unlock), and a game executable may have been put in place.
        let reader = self.st().recomp_reader.clone();
        if let Some(reader) = reader {
            reader.played(recomp_id);
        }
        let mut dirty = false;
        for game in self.library.games() {
            if recomp_achievements_for(&game).as_deref() != Some(recomp_id) {
                continue;
            }
            self.st().cache.remove(&game.id);
            if self.read_recomp_once(&game, recomp_id).await {
                dirty = true;
            }
        }
        if dirty {
            self.save_recomp_tried().await;
        }
    }

    fn store_signed_out(&self, source: &str) {
        if source == "epic" {
            self.st()
                .cache
                .retain(|_, entry| !entry.key.starts_with("epic:"));
            self.epic_scan.signed_out();
            // Epic copies PlayOut knows a Steam app id of show Steam's again: the Steam scan reads them anew.
            let steam_copies: Vec<String> = self
                .library
                .games()
                .into_iter()
                .filter(|g| {
                    store_achievements_source(g).is_some_and(|s| s == EPIC_ACHIEVEMENTS_SOURCE)
                        && self.scan_app_id(g).is_some()
                })
                .map(|g| g.id)
                .collect();
            if !steam_copies.is_empty() {
                self.steam_record.change(move |table| {
                    for id in &steam_copies {
                        if table.get(id).is_some_and(|entry| entry.none != Some(true)) {
                            table.shift_remove(id);
                        }
                    }
                });
                self.kick_steam();
            }
            return;
        }
        forget_gog_tokens();
        self.st()
            .cache
            .retain(|_, entry| !entry.key.starts_with("gog:"));
        self.gog_scan.signed_out();
    }

    fn dispose(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        let (off_settings, settings_timer, steam_timer) = {
            let mut st = self.st();
            (
                st.off_settings.take(),
                st.settings_timer.take(),
                st.steam_timer.take(),
            )
        };
        if let Some(off_settings) = off_settings {
            off_settings();
        }
        if let Some((_, timer)) = settings_timer {
            timer.abort();
        }
        if let Some((_, timer)) = steam_timer {
            timer.abort();
        }
        self.steam_runner.dispose();
        self.retro_runner.dispose();
        self.hash_runner.dispose();
        self.gog_scan.dispose();
        self.epic_scan.dispose();
    }
}

/// The cache key of a recompilation's list (its texts follow the UI language).
fn recomp_key(recomp_id: &str) -> String {
    format!("recomp:{recomp_id}:{}", main_language())
}

fn gog_locale() -> String {
    if main_language() == "es" {
        "es-ES".to_string()
    } else {
        "en-US".to_string()
    }
}

fn store_priority(priority: StoreReadPriority) -> GogPriority {
    match priority {
        StoreReadPriority::Page => GogPriority::Page,
        StoreReadPriority::Scan => GogPriority::Scan,
    }
}

/// GOG's achievements as the store scan reads them (TS: the provider object given to createStoreScan).
struct GogProvider {
    inner: Weak<Inner>,
    /// `AchievementsOptions.gogRead`.
    read: Option<StoreReadFn>,
}

#[async_trait]
impl StoreAchievementsProvider for GogProvider {
    fn id(&self) -> &str {
        "gog"
    }

    fn source(&self) -> &str {
        GOG_ACHIEVEMENTS_SOURCE
    }

    fn key_of(&self, game: &Game) -> Option<String> {
        if !store_achievements_source(game).is_some_and(|s| s == GOG_ACHIEVEMENTS_SOURCE) {
            return None;
        }
        let id = match game
            .extra
            .as_ref()
            .and_then(|extra| extra.get("gogProductId"))
            .filter(|value| !value.is_null())
        {
            Some(value) => js_string(value),
            None => game.external_id.clone(),
        };
        let id = id.trim();
        (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_string())
    }

    async fn read(
        &self,
        _game: &Game,
        product_id: &str,
        priority: StoreReadPriority,
    ) -> anyhow::Result<StoreRead> {
        if let Some(read) = &self.read {
            return read(product_id.to_string(), priority).await;
        }
        let inner = self.inner.clone();
        let account: GogAccountFn = Arc::new(move || {
            let account = inner.upgrade().and_then(|inner| {
                let account = inner.st().gog_account.clone();
                account
            });
            async move {
                match account {
                    Some(account) => account().await,
                    None => Ok(None),
                }
            }
            .boxed()
        });
        let mut deps = GogReadDeps::new(account);
        deps.locale = Some(Arc::new(gog_locale));
        let read = read_gog_achievements(product_id, &deps, Some(store_priority(priority))).await?;
        Ok(match read {
            GogRead::List { info } => StoreRead::List { info },
            GogRead::None => StoreRead::None,
            GogRead::Unknown => StoreRead::Unknown,
            GogRead::SignedOut => StoreRead::SignedOut,
        })
    }

    fn is_auth_error(&self, err: &anyhow::Error) -> bool {
        err.downcast_ref::<GogAuthError>().is_some()
    }
}

/// Epic's achievements as the store scan reads them (TS: the provider object given to createStoreScan).
struct EpicProvider {
    inner: Weak<Inner>,
    /// `AchievementsOptions.epicRead`.
    read: Option<StoreReadFn>,
}

#[async_trait]
impl StoreAchievementsProvider for EpicProvider {
    fn id(&self) -> &str {
        "epic"
    }

    fn source(&self) -> &str {
        EPIC_ACHIEVEMENTS_SOURCE
    }

    fn key_of(&self, game: &Game) -> Option<String> {
        if store_achievements_source(game).is_some_and(|s| s == EPIC_ACHIEVEMENTS_SOURCE) {
            epic_sandbox_of(game)
        } else {
            None
        }
    }

    async fn read(
        &self,
        game: &Game,
        sandbox_id: &str,
        priority: StoreReadPriority,
    ) -> anyhow::Result<StoreRead> {
        if let Some(read) = &self.read {
            return read(sandbox_id.to_string(), priority).await;
        }
        let inner = self.inner.clone();
        let credential: EpicAccountFn = Arc::new(move |refresh: bool| {
            let account = inner.upgrade().and_then(|inner| {
                let account = inner.st().epic_account.clone();
                account
            });
            async move {
                match account {
                    Some(account) => account(refresh).await,
                    None => Ok(None),
                }
            }
            .boxed()
        });
        let mut deps = EpicReadDeps::new(credential);
        deps.locale = Some(Arc::new(gog_locale));
        let store_link = game
            .metadata
            .links
            .as_ref()
            .and_then(|links| links.store.clone())
            .map_or(Value::Null, Value::String);
        deps.store_url = epic_store_url(&store_link);
        let read =
            read_epic_achievements(sandbox_id, &deps, Some(store_priority(priority))).await?;
        Ok(match read {
            EpicRead::List { info } => StoreRead::List { info },
            EpicRead::None => StoreRead::None,
            EpicRead::Unknown => StoreRead::Unknown,
            EpicRead::SignedOut => StoreRead::SignedOut,
        })
    }

    // Epic refusing the account's token even after a refresh is answered as signed out (epic.rs).
    fn is_auth_error(&self, _err: &anyhow::Error) -> bool {
        false
    }

    fn before_pass(&self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.drop_steam_from_epic_games();
        }
    }
}

impl AchievementsService {
    /// The accounts service is created after this one; it hands over the Steam account here.
    pub fn use_steam_account(&self, credential: SteamAccountCredential) {
        let mut st = self.inner.st();
        st.steam_account = Some(credential);
        st.steam_auth_blocked = false;
    }

    /// The recompilation service is created after this one; it hands over its achievements reader here.
    pub fn use_recomp(&self, reader: Arc<dyn RecompAchievementsReader>) {
        self.inner.st().recomp_reader = Some(reader);
    }

    /// A recompilation's play session ended: the games it plays for read its achievements again (their counts on the
    /// cards follow). Nothing else reads them in the background.
    pub async fn recomp_played(&self, recomp_id: &str) {
        self.inner.recomp_played(recomp_id).await;
    }

    /// Take recompilation counts off the cards whose recompilation no longer gives them (uninstalled, or Play now
    /// starts another recompilation or the emulator). Cheap; run after the library's metadata changes.
    pub fn forget_stale_recomp(&self) {
        self.inner.forget_stale_recomp();
    }

    /// A game's achievements with the user's unlocks; None when there are none or no account to read them with.
    pub async fn get(&self, game_id: &str) -> Option<AchievementsInfo> {
        self.inner.get(game_id).await
    }

    /// The Steam scan: read unlocked / total (or Steam's "no achievements") for the Steam games that are due, a few
    /// requests a second: games never read (new to the library), and games played since they were last read (a PlayOut
    /// session ended after it, or Steam's last played / playtime moved past it). Nothing else is read again. Without a
    /// Settings key or a signed-in account the due games wait for one. Resolves when the pass is over.
    pub async fn sync_steam(&self) {
        self.inner.sync_steam().await;
    }

    /// The library changed (games added, Steam's playtime imported): run the Steam scan once things settle.
    pub fn kick_steam(&self) {
        self.inner.kick_steam();
    }

    /// A PlayOut play session of the game ended: it is read again by the Steam scan.
    pub fn steam_played(&self, game_id: &str, ended_at: &str) {
        self.inner.steam_played(game_id, ended_at);
    }

    /// The SteamID64 of the account the Steam scan reads with (the Settings key's, else the signed-in account's); None
    /// with neither. Paired PCs compare it before taking each other's counts (streaming/steam_achievements_sync.rs).
    pub async fn steam_identity(&self) -> Option<String> {
        self.inner.steam_identity().await
    }

    /// This PC's Steam scan answers written after `since` (a stamp of this PC's, an earlier call's `up_to`; 0: all),
    /// for a paired PC, and `up_to`: the stamp to ask "after" next time.
    pub async fn steam_reads(&self, since: i64) -> SteamReads {
        self.inner.steam_reads(since).await
    }

    /// A paired PC's Steam scan answers: each one newer than this PC's own read of the game (same app id) is taken as
    /// this PC's read (its counts, or Steam's "no achievements"), so the scan does not ask Steam for it. Counts only
    /// when `their_steam_id` is the account this PC reads (steam_identity, checked as they are taken); "no
    /// achievements" always. Returns how many.
    pub async fn take_steam_reads(
        &self,
        reads: &[SteamRead],
        their_steam_id: Option<&str>,
    ) -> usize {
        self.inner.take_steam_reads(reads, their_steam_id).await
    }

    /// The Steam account was signed out (or replaced): its counts leave the cards unless the Settings key still
    /// covers them, and a sync still running for it writes nothing.
    pub fn steam_signed_out(&self) {
        self.inner.steam_signed_out();
    }

    /// Check the RetroAchievements account and fill unlocked / total for every ROM it recognises.
    pub async fn sync_retro(&self) -> RetroAchievementsStatus {
        self.inner.sync_retro().await
    }

    pub fn retro_status(&self) -> RetroAchievementsStatus {
        self.inner.retro_status()
    }

    /// The RetroAchievements scan (like the Steam scan): the ROMs not read with this account yet (new ROMs, a paired
    /// host's ROMs) and the ROMs played since their last read; the first pass of a run also checks the account and
    /// reads RetroAchievements' recently played list. Then (a minute after start at the earliest, only while this PC
    /// hosts, and never while a game runs) hashes this PC's new ROMs for its paired clients, signed in or not.
    pub fn kick_retro(&self, delay_ms: Option<i64>) {
        if self.inner.is_disposed() {
            return;
        }
        if delay_ms == Some(0) {
            drop(self.inner.retro_runner.run());
        } else {
            self.inner.retro_runner.kick();
        }
    }

    /// A play session ended: whichever scan reads the game (Steam, RetroAchievements, GOG, Epic) reads it again.
    pub fn played(&self, game_id: &str, ended_at: &str) {
        let inner = &self.inner;
        inner.steam_played(game_id, ended_at);
        inner.retro_played(game_id, ended_at);
        inner.gog_scan.played(game_id, ended_at);
        inner.epic_scan.played(game_id, ended_at);
        // The start-up read of the recompilations waited for this game to end.
        let pending = inner.st().recomp_start_pending;
        if pending {
            let this = inner.clone();
            inner.spawn(async move { this.recomp_changed(None).await });
        }
    }

    /// The library changed: the Steam and store scans run once things settle.
    pub fn kick(&self) {
        self.inner.kick_steam();
        self.inner.gog_scan.kick();
        self.inner.epic_scan.kick();
    }

    /// The streaming service is created after this one; it hands over the paired hosts' games here.
    pub fn use_remote(&self, source: Arc<dyn RemoteGamesSource>) {
        self.inner.st().remote_source = Some(source);
    }

    /// A paired host's ROM (`remote:` id): its list with this PC's RetroAchievements account (`List`); `Host` when this
    /// PC cannot read it (not signed in, not a ROM it matches, no RetroAchievements game found: the host's own list is
    /// asked then); `None` when this account found it has none. Fails when the read failed while this PC's counts of
    /// the ROM are on its card.
    pub async fn get_remote(&self, game_id: &str) -> anyhow::Result<RemoteRomRead> {
        self.inner.get_remote(game_id).await
    }

    /// A paired host's ROM: this PC's RetroAchievements counts of it, or its "none"; None when not read.
    pub fn remote_retro(&self, game_id: &str) -> Option<RemoteRetroCounts> {
        self.inner.remote_retro(game_id)
    }

    /// A ROM's RetroAchievements hash when this PC worked it out already (what the host offers its clients).
    pub fn ra_hash_of(&self, game: &Game) -> Option<String> {
        self.inner.ra_hash_of(game)
    }

    /// The accounts service is created after this one; it hands over the GOG account here.
    pub fn use_gog_account(&self, credential: GogAccountFn) {
        self.inner.st().gog_account = Some(credential);
    }

    /// The accounts service is created after this one; it hands over the Epic account here (`refresh`: a new access
    /// token first). `signed_in`: whether an Epic account is signed in to PlayOut (no request): Epic's achievements
    /// replace Steam's only then.
    pub fn use_epic_account(
        &self,
        credential: EpicAccountFn,
        signed_in: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) {
        let mut st = self.inner.st();
        st.epic_account = Some(credential);
        st.epic_signed_in = signed_in;
    }

    /// A sign-in to the store or an owned import: its achievements scan runs (waiting games included). `source`:
    /// "gog" or "epic".
    pub async fn sync_store(&self, source: &str) {
        if source == "epic" {
            self.inner.epic_scan.sync().await;
        } else {
            self.inner.gog_scan.sync().await;
        }
    }

    /// Signed out of the store ("gog" or "epic"): its counts leave the cards.
    pub fn store_signed_out(&self, source: &str) {
        self.inner.store_signed_out(source);
    }

    /// Recompilations were installed or changed (`recomp:changed` ids): the games Play starts them for read their
    /// achievements now when their cards have none of theirs yet. No ids: the start-up read, after a short wait and
    /// never while a game runs, which skips recompilations already read without counts (until they change or are
    /// played).
    pub async fn recomp_changed(&self, ids: Option<&[String]>) {
        self.inner.recomp_changed(ids.map(<[String]>::to_vec)).await;
    }

    pub fn dispose(&self) {
        self.inner.dispose();
    }
}

// --- what the service asks of modules ported alongside it (one place per name) ----------------------------------

fn steam_key_credential(steam_id64: &str, key: &str) -> SteamCredential {
    SteamCredential::Key(SteamKeyCredential {
        steam_id64: steam_id64.to_string(),
        key: key.to_string(),
    })
}

/// TS: `'key' in credential` (else it holds an access token).
fn steam_credential_is_key(credential: &SteamCredential) -> bool {
    matches!(credential, SteamCredential::Key(_))
}

fn steam_id_of(credential: &SteamCredential) -> &str {
    credential.steam_id64()
}

fn new_ra_credentials(username: &str, api_key: &str) -> RaCredentials {
    RaCredentials {
        username: username.to_string(),
        api_key: api_key.to_string(),
    }
}

/// The HTTP status of a failed request; None when the failure is not an HttpError.
fn http_status(err: &anyhow::Error) -> Option<i64> {
    err.downcast_ref::<HttpError>()
        .map(|http| http.status as i64)
}

/// scrapers/steam_store.rs steam_app_id_of.
fn steam_app_id(game: &Game) -> Option<i64> {
    steam_app_id_of(game).map(|app_id| app_id as i64)
}

/// `library.applyMetadata(id, { metadata }, { overwrite: true, quiet: true })`.
fn apply_metadata(library: &LibraryService, game_id: &str, metadata: GameMetadata) {
    // A game that left the library meanwhile has nothing to write to.
    let _ = library.apply_metadata(
        game_id,
        ApplyMetadataUpdate {
            metadata: Some(metadata),
            ..Default::default()
        },
        ApplyMetadataOptions {
            overwrite: Some(true),
            quiet: Some(true),
            ..Default::default()
        },
    );
}

/// `library.applyMetadata(id, { metadata: { sources: { [source]: value } } }, { overwrite: true, quiet: true })`.
fn apply_source(library: &LibraryService, game_id: &str, source: &str, value: &str) {
    let mut sources = IndexMap::new();
    sources.insert(source.to_string(), value.to_string());
    apply_metadata(
        library,
        game_id,
        GameMetadata {
            sources: Some(sources),
            ..Default::default()
        },
    );
}

async fn recomp_read(
    reader: &Arc<dyn RecompAchievementsReader>,
    game: &Game,
    recomp_id: &str,
) -> anyhow::Result<Option<AchievementsInfo>> {
    reader.read(game, recomp_id).await
}

/// streaming/remote_library.rs RemoteRetroAnswer: `{ none: true }`.
fn remote_retro_none() -> RemoteRetroCounts {
    RemoteRetroAnswer::None { none: true }
}

/// streaming/remote_library.rs RemoteRetroAnswer: `{ raId, unlocked, total, updatedAt }`.
fn remote_retro_counts(
    ra_id: i64,
    unlocked: i64,
    total: i64,
    updated_at: String,
) -> RemoteRetroCounts {
    RemoteRetroAnswer::Counts {
        ra_id,
        unlocked,
        total,
        updated_at,
    }
}

fn default_steam_progress() -> SteamProgressFn {
    Arc::new(|app_ids: Vec<i64>, credential: SteamCredential| {
        async move { steam_achievements_progress(&app_ids, &credential).await }.boxed()
    })
}

fn default_steam_game() -> SteamGameFn {
    Arc::new(|app_id: i64, credential: SteamCredential| {
        async move { steam_game_achievements(app_id, &credential).await }.boxed()
    })
}

fn default_steam_count() -> SteamCountFn {
    Arc::new(|app_id: i64| async move { steam_achievement_count(app_id).await }.boxed())
}

fn default_ra_profile() -> RaProfileFn {
    Arc::new(|creds: RaCredentials| {
        async move { ra_profile(&creds, CallOptions::default()).await }.boxed()
    })
}

fn default_ra_game_list() -> RaGameListFn {
    Arc::new(|console_id: u32, creds: RaCredentials| {
        async move { ra_game_list(console_id, &creds).await }.boxed()
    })
}

fn default_ra_completion() -> RaCompletionFn {
    Arc::new(|creds: RaCredentials| async move { ra_completion_progress(&creds).await }.boxed())
}

fn default_ra_game() -> RaGameFn {
    Arc::new(|game_id: i64, creds: RaCredentials| {
        async move { ra_game_progress(game_id, &creds).await }.boxed()
    })
}

fn default_ra_recent() -> RaRecentFn {
    Arc::new(|creds: RaCredentials| async move { ra_recently_played(&creds, None).await }.boxed())
}

fn default_hash_rom() -> HashRomFn {
    Arc::new(|path: PathBuf, console_id: u32| {
        async move { ra_hash_rom(&path, console_id).await }.boxed()
    })
}
