//! In-memory PlayOutApi for browser-like previews (`?mock=1`), windows without an API and screenshots
//! (docs/ARCHITECTURE.md §6.4). Deterministic sample data lives in data.rs / fixtures.rs / systems.rs; this module adds
//! behaviour: scans, launches, metadata jobs, settings persistence and a system status that changes over time.
//!
//! Query flags (`page::search()`): `screen=empty` -> empty library and no store clients; `mock=slow` -> every call
//! waits 800 ms so loading states can be checked.
//!
//! PORT-NOTE: index.ts is one 2700-line module whose `createMockApi` is one closure. Its variables are the [`Mock`]
//! struct here and its inner functions the methods of `Mock`, split over the private modules below: `index_jobs`
//! (emulator setup, metadata, scans, sessions, accounts), `index_queue` (installs and the install queue),
//! `index_calls` (the bodies of the API methods) and `index_api` (the `PlayOutApi` implementation, with the delay of
//! `mock=slow`).

// <generated-mods> (keep this block; module list is generated)
pub mod accounts;
pub mod art;
pub mod data;
pub mod emitter;
pub mod fixtures;
pub mod friends;
#[cfg(test)]
mod index_tests;
pub mod metadata_cloud;
pub mod overlay;
#[cfg(test)]
mod overlay_tests;
pub mod pc_saves;
#[cfg(test)]
mod pc_saves_tests;
pub mod peerparty;
#[cfg(test)]
mod peerparty_tests;
pub mod recomp;
#[cfg(test)]
mod recomp_tests;
pub mod steam_dlc;
pub mod streaming;
pub mod systems;
pub mod test_types;
pub mod upgrades;
pub mod vr_mods;
#[cfg(test)]
mod vr_mods_tests;
pub mod web_viewer;
#[cfg(test)]
mod web_viewer_tests;
// </generated-mods>

mod index_api;
mod index_calls;
mod index_jobs;
mod index_queue;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, LazyLock, OnceLock, Weak};
use std::task::Context;

use chrono::{DateTime, SecondsFormat};
use futures::future::{BoxFuture, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::{ApiError, ApiResult, CustomMediaKind, PlayOutApi};
use playout_shared::convert::ConvertStatus;
use playout_shared::defaults::default_settings;
use playout_shared::library_game::into_library_game;
use playout_shared::metadata_edit::effective_game;
use playout_shared::types::{
    AccountStatus, ArtProgress, ArtProgressStage, ClientInfo, CustomFilter, EmulatorSetupProgress,
    EmulatorUpdateReport, Game, GameInstallSize, GameInstallSizeHow, HltbProgress, InstallProgress,
    InstallQueueEntry, InstallQueueEntryState, InstallSizeProgressPayload, LaunchSpec,
    LibraryChangedPayload, LibraryChangedReason, LibraryGame, LibrarySettingsPatch, MediaKind,
    Platform, PlayOutEvent, PlaySession, PowerMode, RatingsProgress, RatingsProgressStage,
    ScreenshotsProgress, Settings, SettingsPatch, SourceId, StoreSourceId, SystemStatusBluetooth,
    SystemStatusNetwork, SystemStatusNetworkKind, SystemStatusVolume, UpdateState, UpdateStatus,
    WindowFocusPayload, STORE_SOURCES,
};
use regex::Regex;
use tracing::{error, info, warn};

use crate::dom::{self, ListenOptions, NodeRef};
use crate::lib::platforms::locale_compare;
use crate::window_local::WindowLocal;
use crate::{page, rt};

use accounts::{mock_accounts, signed_out_accounts};
use data::{
    days_ago, large_library, platforms_for, sample_games, DETECTED_CLIENTS, MOCK_EMULATION_DIR,
    NO_CLIENTS,
};
use emitter::{create_emitter, MockEmitter};
use fixtures::{discoverable_games, sample_sessions, short_id, Discoverable, DiscoverableScrape};
use friends::{create_friends_mock, FriendsMock, FriendsMockDeps, MockFriendsMode};
use metadata_cloud::{create_metadata_cloud_mock, MetadataCloudMock, MetadataCloudMockDeps};
use overlay::{create_overlay_mock, OverlayMock, OverlayMockDeps};
use pc_saves::{create_pc_saves_mock, PcSavesMock, PcSavesMockDeps};
use peerparty::{create_peer_party_mock, PeerPartyMock, PeerPartyMockDeps};
use recomp::{create_recomp_mock, RecompMock, RecompMockDeps};
use steam_dlc::{create_steam_dlc_mock, SteamDlcMock, SteamDlcMockDeps};
use streaming::{create_streaming_mock, StreamingMock, StreamingMockDeps, MOCK_HOST_ROM_ID};
use upgrades::{create_upgrades_mock, UpgradesMock, UpgradesMockDeps};
use vr_mods::{create_vr_mods_mock, VrModsMock, VrModsMockDeps};
use web_viewer::{create_web_viewer_mock, WebViewerMock};

pub use accounts::{owned_games, MOCK_DISPLAY_NAMES, UBISOFT_REASON};
pub use data::{EMULATOR_MISSING_GAME_ID, MOCK_BASE_DATE};

// The seam between this module and the parts of the mock (streaming, overlay, recomp, vr_mods, steam_dlc, upgrades,
// pc_saves, peerparty, metadata_cloud, web_viewer), the same one friends.rs already uses:
// - `create_x_mock(deps: XMockDeps) -> XMock`; `XMock { pub api: XApi, .. }` plus methods for the TS functions beside
//   `api` (`settings_changed`, `blocks_launch`, ...). `XApi` is a `Clone + Send + Sync` struct whose methods have the
//   names, arguments and `ApiResult` results of the `PlayOutApi` trait; their futures are `Send`.
// - `deps.games` is [`MockGames`]; the lock is never held across an `.await`, an `emit` or a call of a `deps` closure.
// - a function in the deps is an `Arc<dyn Fn(..) + Send + Sync>`; `log` is an `Option<MockLog>` (one finished line).
// - `deps.emitter` is a `MockEmitter` by value; times come from `rt::date_now()`, timers from `rt::set_timeout`.

/// The mock's library, in insertion order: the one map every part reads and changes (TS passed the one
/// `Map<string, Game>` around).
pub type MockGames = Arc<Mutex<IndexMap<String, Game>>>;

/// Where a part writes its log lines.
pub type MockLog = Arc<dyn Fn(&str) + Send + Sync>;

pub const MOCK_SETTINGS_KEY: &str = "playout.mock.settings";
pub const MOCK_VERSION: &str = "0.1.0-mock";

const SLOW_LATENCY_MS: u64 = 800;
const SESSION_MS: u64 = 6_000;
const DIALOG_MS: u64 = 300;
const SCAN_MS: f64 = 2_000.0;
const SCRAPE_STEP_MS: u64 = 450;
const STATUS_INTERVAL_MS: u64 = 15_000;
const BATTERY_AT_START: i64 = 85;
/// A fake owned-library import takes this long per store.
const IMPORT_MS: u64 = 1_200;
/// A fake install downloads 0 -> 100 % over INSTALL_MS, reporting every INSTALL_TICK_MS.
pub const INSTALL_MS: u64 = 6_000;
const INSTALL_TICK_MS: u64 = 500;
/// `screen=detail-installing`: the seeded install holds at this percent for INSTALL_HOLD_MS before it moves on.
pub const INSTALLING_SCREEN_PERCENT: f64 = 42.0;
const INSTALL_HOLD_MS: i64 = 5_000;

const ALL_SOURCES: &[SourceId] = &[
    SourceId::Steam,
    SourceId::Epic,
    SourceId::Gog,
    SourceId::Ea,
    SourceId::Battlenet,
    SourceId::Ubisoft,
    SourceId::Xbox,
    SourceId::Manual,
    SourceId::Rom,
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MockFlags {
    /// `firststart=1`: PlayOut's first start (first_start_hosts offers the network's hosts).
    pub first_start: Option<bool>,
    pub empty: bool,
    pub slow: bool,
    /// `screen=library-large`: a generated library of LARGE_LIBRARY_COUNT games instead of the 33 samples.
    pub large: bool,
    /// `screen=detail-installing`: the first owned Steam game starts with a tracked install at
    /// INSTALLING_SCREEN_PERCENT.
    pub installing: bool,
    /// `queue=1`: the same seeded install, plus the next two owned games waiting in the install queue behind it.
    pub queue: bool,
    /// `bars=1`: a slow install-size scan, review scores and HowLongToBeat pass run beside the art downloads (covers,
    /// then the remaining art), so the bottom bars show.
    pub bars: bool,
    /// `screen=settings-streaming`: this PC's host is on and shows a pairing PIN (streaming.rs).
    pub streaming: bool,
    /// `overlay=1`: the overlay window preview (overlay.rs): it starts open over a running game.
    pub overlay: bool,
    /// `recomp=conflict`: Doom64EX+'s saves start in a conflict with their copy (recomp.rs), for the banner on its
    /// page.
    pub recomp_conflict: bool,
    /// `recomp=pinned`: Doom64EX+ starts pinned to its older release (Change version / Back to latest).
    pub recomp_pinned: bool,
    /// `peerparty=1` (with `overlay=1`): the game running under the overlay preview runs through PeerParty (its
    /// tile); `peerparty=split`: the same in split-screen with 3 players.
    pub peer_party: Option<bool>,
    pub peer_party_split: Option<bool>,
    /// `friends=empty|private|nokey`: the overlay's Friends tab with no friends or one of its errors (friends.rs).
    pub friends: Option<MockFriendsMode>,
    /// `igdb=rejected`: Twitch refused the saved IGDB credentials (the toast, and the IGDB row of Settings ›
    /// Metadata).
    pub igdb_rejected: Option<bool>,
    /// `paused=1` (with `queue=1` or `screen=detail-installing`): the seeded active install starts paused in the
    /// queue. With `rom=1`: the host ROM download pauses part-way (it waits, paused, and the next queued game starts).
    pub queue_paused: Option<bool>,
    /// `rom=1`: the paired host's Mega Man X downloads to this PC as the queue's active entry, from ROM_SEED_PERCENT
    /// (with `queue=1` the seeded store games wait behind it), for the Library's Downloads part and its cover bar.
    pub rom: Option<bool>,
    /// `offline=1`: Settings › Library's Offline Mode starts on, with its PeerParty downloaded (peerparty.rs).
    pub offline: Option<bool>,
    /// `offlinefail=1`: Offline Mode's PeerParty download fails (Settings shows Try again).
    pub offline_fail: Option<bool>,
}

/// Where the `rom=1` seed's host ROM download starts (percent).
pub const ROM_SEED_PERCENT: f64 = 30.0;

/// Size of the generated library behind `screen=library-large` (100 grid rows at six columns).
pub const LARGE_LIBRARY_COUNT: usize = 600;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MockOptions {
    /// Query string to read the flags from; defaults to the window's (`page::search()`).
    pub search: Option<String>,
}

pub fn read_mock_flags(search: Option<&str>) -> MockFlags {
    let query = search.map_or_else(page::search, str::to_string);
    let params: Vec<(String, String)> =
        url::form_urlencoded::parse(query.strip_prefix('?').unwrap_or(&query).as_bytes())
            .into_owned()
            .collect();
    let get = |name: &str| {
        params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let is = |name: &str, value: &str| get(name) == Some(value);
    let only_true = |on: bool| on.then_some(true);
    MockFlags {
        empty: is("screen", "empty"),
        slow: is("mock", "slow"),
        large: is("screen", "library-large"),
        installing: is("screen", "detail-installing") || is("queue", "1"),
        queue: is("queue", "1"),
        bars: is("bars", "1"),
        streaming: is("screen", "settings-streaming"),
        first_start: Some(is("firststart", "1")),
        overlay: is("overlay", "1"),
        recomp_conflict: is("recomp", "conflict"),
        recomp_pinned: is("recomp", "pinned"),
        peer_party: Some(is("peerparty", "1") || is("peerparty", "split")),
        peer_party_split: only_true(is("peerparty", "split")),
        friends: friends_mode(get("friends")),
        igdb_rejected: only_true(is("igdb", "rejected")),
        queue_paused: only_true(is("paused", "1")),
        rom: only_true(is("rom", "1")),
        offline: only_true(is("offline", "1")),
        offline_fail: only_true(is("offlinefail", "1")),
    }
}

/// `friends=`: unset (`None`) unless the query names one of the states.
fn friends_mode(value: Option<&str>) -> Option<MockFriendsMode> {
    value.and_then(|value| value.parse().ok())
}

/// The owned, not installed games in STORE_SOURCES order, Steam first: the `detail-install*` screens open the first.
pub fn first_owned_game<'a>(games: impl IntoIterator<Item = &'a Game>) -> Option<Game> {
    owned_games_in_order(games).into_iter().next()
}

fn owned_games_in_order<'a>(games: impl IntoIterator<Item = &'a Game>) -> Vec<Game> {
    // JS indexOf: -1 (first) for a source that is no store.
    let place = |game: &Game| {
        STORE_SOURCES
            .iter()
            .position(|source| *source == game.source)
            .map_or(-1, |index| index as i64)
    };
    let mut owned: Vec<Game> = games
        .into_iter()
        .filter(|g| g.owned == Some(true) && !g.installed)
        .cloned()
        .collect();
    owned.sort_by(|a, b| {
        place(a)
            .cmp(&place(b))
            .then_with(|| locale_compare(&a.sort_title, &b.sort_title))
    });
    owned
}

/// One mock H.L.T.B. lookup (refresh_hltb_times): about HLTB's one a second.
pub const HLTB_MOCK_STEP_MS: u64 = 800;
/// A mock miss is asked about again after this long (the core's HLTB_MISS_RETRY_MS).
const HLTB_MOCK_MISS_RETRY_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// A game as the core shows it: the user's metadata edit laid over (the mock has no metadata cloud).
fn full_view(game: &Game) -> Game {
    effective_game(game, None).into_owned()
}

/// A game as the screens get it from the core: without the game page's long fields (get_game_details has them).
fn view(game: &Game) -> LibraryGame {
    into_library_game(full_view(game))
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `new Date().toISOString()`.
fn now() -> String {
    iso(rt::date_now())
}

/// `Date.parse` of a timestamp [`now`] made.
fn parse_ms(iso: &str) -> i64 {
    playout_shared::js_date::date_parse_ms(iso).unwrap_or(0)
}

/// `Math.round`: halves go up.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

fn log(line: &str) {
    info!("[mock] {line}");
}

fn report_error(err: &ApiError) {
    error!("[mock] background job failed {err}");
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

/// Start a promise nobody awaits (`void job()`), as JavaScript does: it runs at once up to its first real wait, the
/// rest as a task of its own.
fn start(future: impl Future<Output = ()> + 'static) {
    let mut future = Box::pin(future);
    // The task polls again when it starts, which registers its own waker.
    let waker = futures::task::noop_waker();
    if future
        .as_mut()
        .poll(&mut Context::from_waker(&waker))
        .is_pending()
    {
        rt::spawn_detached(future);
    }
}

// ---------------------------------------------------------------------------
// Settings persistence
// ---------------------------------------------------------------------------

/// What `localStorage` was: strings by key, for one window.
// NOT-PORTED: Chromium's persistent, synchronous localStorage. Only the mock used it; its settings last as long as
// the window here.
static LOCAL_STORAGE: WindowLocal<RefCell<HashMap<String, String>>> =
    WindowLocal::new(|| RefCell::new(HashMap::new()));

/// `localStorage.getItem(key)`.
pub fn local_storage_get(key: &str) -> Option<String> {
    LOCAL_STORAGE.with_ref(|storage| storage.get(key).cloned())
}

/// `localStorage.setItem(key, value)`.
pub fn local_storage_set(key: &str, value: &str) {
    LOCAL_STORAGE.with_mut(|storage| {
        storage.insert(key.to_string(), value.to_string());
    });
}

/// The sample filters of the user's own the preview starts with (Hollow Knight, Celeste, Elden Ring; Stardew Valley).
fn mock_custom_filters() -> Vec<CustomFilter> {
    let filter = |id: &str, name: &str, icon: &str, games: &[&str]| CustomFilter {
        id: id.into(),
        name: name.into(),
        icon: icon.into(),
        game_ids: games.iter().map(|id| id.to_string()).collect(),
        game_keys: None,
    };
    vec![
        filter(
            "cfmock1",
            "Hard as nails",
            "skull",
            &["steam:367520", "steam:504230", "steam:1245620"],
        ),
        filter("cfmock2", "Cozy evenings", "coffee", &["steam:413150"]),
    ]
}

fn load_settings(flags: &MockFlags) -> Settings {
    let base = default_settings();
    let stored = local_storage_get(MOCK_SETTINGS_KEY)
        .filter(|raw| !raw.is_empty())
        .and_then(|raw| {
            serde_json::from_str::<SettingsPatch>(&raw)
                .inspect_err(|err| {
                    warn!("[mock] saved settings are unavailable, using defaults {err}")
                })
                .ok()
        });
    let own_filters = stored
        .as_ref()
        .and_then(|stored| stored.library.as_ref())
        .is_some_and(|library| library.custom_filters.is_some());
    let mut settings = match &stored {
        Some(stored) => merge_settings(&base, stored),
        None => base,
    };
    // Two of the user's own filters (Filters > Custom, a cover's options menu), until a mock session saves its own.
    if !own_filters {
        settings.library.custom_filters = mock_custom_filters();
    }
    // Over the stored settings, which always carry host_enabled; apply_settings does not save while this screen is up.
    if flags.streaming {
        settings.streaming.host_enabled = true;
    }
    // `offline=1`: Settings › Library's Offline Mode is on (its PeerParty downloaded, peerparty.rs).
    if flags.offline == Some(true) {
        settings.library.offline_mode = true;
    }
    // As the core's startup sync (keep_roms_root_in_sync), the empty screen too: the ROM folder is the Emulation
    // folder's roms folder, over a stored one of an older mock session.
    settings.library.roms_root = Some(format!("{}\\roms", emulation_dir_of(&settings)));
    settings
}

fn save_settings(settings: &Settings) {
    match serde_json::to_string(settings) {
        Ok(json) => local_storage_set(MOCK_SETTINGS_KEY, &json),
        Err(err) => warn!("[mock] settings could not be saved {err}"),
    }
}

/// One-level-deep merge (SettingsPatch is one level deep); `library.sources` is merged per source as well.
fn merge_settings(base: &Settings, patch: &SettingsPatch) -> Settings {
    let mut next = base.clone();
    SettingsPatch {
        version: None,
        ..patch.clone()
    }
    .apply_to(&mut next);
    if let Some(sources) = patch.library.as_ref().and_then(|l| l.sources.as_ref()) {
        next.library.sources = base.library.sources.clone();
        next.library
            .sources
            .extend(sources.iter().map(|(id, setting)| (*id, *setting)));
    }
    next
}

fn emulation_dir_of(settings: &Settings) -> String {
    settings
        .library
        .emulation_dir
        .clone()
        .unwrap_or_else(|| MOCK_EMULATION_DIR.to_string())
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn title_from_file(file_name: &str) -> String {
    static EXTENSION: LazyLock<Regex> = LazyLock::new(|| re(r"\.[^.]+$"));
    static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| re(r"[-_.]+"));
    static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));
    // JavaScript's \b knows ASCII word characters only, also with the u flag.
    static WORD_START: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u:\b)\p{L}"));
    let name = EXTENSION.replace(file_name, "");
    let name = SEPARATORS.replace_all(&name, " ");
    let name = SPACES.replace_all(&name, " ");
    WORD_START
        .replace_all(name.trim(), |c: &regex::Captures<'_>| c[0].to_uppercase())
        .into_owned()
}

fn split_args(text: &str) -> Vec<String> {
    static ARG: LazyLock<Regex> = LazyLock::new(|| re(r#""([^"]*)"|(\S+)"#));
    ARG.captures_iter(text)
        .filter_map(|m| m.get(1).or_else(|| m.get(2)))
        .map(|m| m.as_str().to_string())
        .collect()
}

fn describe_launch(spec: &LaunchSpec) -> String {
    match spec {
        LaunchSpec::Uri { uri } => uri.clone(),
        LaunchSpec::Exec { file, args, .. } => std::iter::once(file.as_str())
            .chain(args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        LaunchSpec::Emulator {
            system_id,
            rom_path,
            emulator_id,
        } => {
            let with = emulator_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| format!(" ({id})"))
                .unwrap_or_default();
            format!("{system_id} {rom_path}{with}")
        }
        LaunchSpec::Uwp { aumid } => format!("shell:AppsFolder\\{aumid}"),
    }
}

/// The number the mock derives from an id, so it never changes: `n * 31 + code` over its characters, as a u32.
fn id_seed(id: &str, start: u32) -> u32 {
    id.chars().fold(start, |n, c| {
        // charCodeAt(0): the first UTF-16 unit.
        let unit = c.encode_utf16(&mut [0; 2])[0];
        n.wrapping_mul(31).wrapping_add(u32::from(unit))
    })
}

const GIB: f64 = 1_073_741_824.0;

/// A game's mock size, derived from its id so it never changes: 0.5-80 GB.
fn mock_size_of(id: &str) -> i64 {
    let seed = id_seed(id, 7);
    js_round((0.5 + f64::from(seed % 800) / 10.0) * GIB) as i64
}

/// "bad" or "invalid" in a credential: the mock's services refuse it.
fn looks_rejected(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("bad") || text.contains("invalid")
}

fn media_kind(kind: CustomMediaKind) -> MediaKind {
    match kind {
        CustomMediaKind::Cover => MediaKind::Cover,
        CustomMediaKind::Hero => MediaKind::Hero,
        CustomMediaKind::Logo => MediaKind::Logo,
        CustomMediaKind::Icon => MediaKind::Icon,
    }
}

/// `game.media[kind]`.
fn media_slot(game: &mut Game, kind: CustomMediaKind) -> &mut Option<String> {
    match kind {
        CustomMediaKind::Cover => &mut game.media.cover,
        CustomMediaKind::Hero => &mut game.media.hero,
        CustomMediaKind::Logo => &mut game.media.logo,
        CustomMediaKind::Icon => &mut game.media.icon,
    }
}

/// Whether the user has an image of their own for `kind` (`game.user.customMedia?.[kind]`).
fn has_custom_media(game: &Game, kind: CustomMediaKind) -> bool {
    game.user
        .custom_media
        .as_ref()
        .and_then(|custom| custom.get(&media_kind(kind)))
        .is_some_and(|path| !path.is_empty())
}

// ---------------------------------------------------------------------------
// The mock
// ---------------------------------------------------------------------------

// PORT-NOTE: the TS record also held the session's timer, which nothing read: ending a session early never stopped it.
#[derive(Debug, Clone)]
struct RunningSession {
    session_id: String,
    game_id: String,
    started_at: String,
}

/// One fake background install: its last reported progress plus the ticker that advances it.
#[derive(Debug, Clone)]
struct TrackedInstall {
    progress: InstallProgress,
    /// The install does not advance before this time (the `detail-installing` capture holds at 42 %).
    hold_until: i64,
    timer: Option<rt::Timer>,
}

#[derive(Debug, Clone, Default)]
struct SourceState {
    last_scan_at: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct SetupVersion {
    version: String,
    channel: Option<String>,
}

#[derive(Debug, Clone)]
struct SystemState {
    network: SystemStatusNetwork,
    bluetooth: SystemStatusBluetooth,
    volume: SystemStatusVolume,
    brightness: f64,
    power_mode: PowerMode,
}

type HltbRun = Shared<BoxFuture<'static, ()>>;

/// The variables of the TS closure (all but the games, which the parts share).
struct State {
    /// The update flow with its timing, against a pretend release (no download, no restart).
    update_status: UpdateStatus,
    /// The H.L.T.B. sort's mock lookups while they run (refresh_hltb_times), with the number of the run.
    hltb_run: Option<(u64, HltbRun)>,
    hltb_runs: u64,
    /// Bumped by stop_hltb_times: a run of an older generation stops before its next game.
    hltb_generation: i64,
    hltb_run_generation: i64,
    platforms: IndexMap<String, Platform>,
    sessions: Vec<PlaySession>,
    source_state: HashMap<SourceId, SourceState>,
    /// Games the next scan of a source can find; each is found once.
    discoverable: IndexMap<SourceId, Discoverable>,
    /// What the scraper will "find" for games added after start-up (`None` = no match).
    pending_scrape: HashMap<String, Option<DiscoverableScrape>>,
    /// Scraped art replaced by custom media, so clearing the custom image restores it.
    replaced_media: HashMap<String, HashMap<CustomMediaKind, String>>,
    settings: Settings,
    running: Option<RunningSession>,
    /// RetroAchievements (Settings > Emulators): a user name or key containing "bad" or "invalid" is rejected.
    retro_revision: i64,
    retro_key: String,
    fullscreen: bool,
    system: SystemState,
    /// Store accounts (§4.8).
    accounts: IndexMap<StoreSourceId, AccountStatus>,
    installs: IndexMap<String, TrackedInstall>,
    /// Emulator setup: nothing is set up at first.
    setup_installed: HashSet<String>,
    setup_running: HashSet<String>,
    setup_progress: EmulatorSetupProgress,
    setup_notices: Vec<String>,
    setup_versions: HashMap<String, SetupVersion>,
    last_update: Option<EmulatorUpdateReport>,
    update_runs: u32,
    /// As the core's igdb_login: a refusal lasts until the IGDB credentials change or their check says they work.
    igdb_rejected: bool,
    /// Scrape runs in flight: the art bar goes idle when the last one ends.
    scrape_runs: u32,
    convert_status: ConvertStatus,
    /// The number of the newest start_convert: an older run no longer changes the items.
    convert_run: u64,
    status_timer: Option<rt::Timer>,
    /// The install queue: store installs and ROM downloads from another PC, one at a time (like the core's).
    queue: Vec<InstallQueueEntry>,
    /// The game page asks about a Steam game's Workshop when it is not known: once per game.
    workshop_asked: HashSet<String>,
}

/// The parts of the mock that live in files of their own.
struct Parts {
    streaming: StreamingMock,
    recomp: RecompMock,
    vr_mods: VrModsMock,
    metadata_cloud: MetadataCloudMock,
    steam_dlc: SteamDlcMock,
    upgrades: UpgradesMock,
    pc_saves: PcSavesMock,
    peer_party: PeerPartyMock,
    overlay: OverlayMock,
    friends: FriendsMock,
    web_viewer: WebViewerMock,
}

/// What the closure of `createMockApi` held. Neither lock is ever held across an `.await`, an `emit` or a call into a
/// part: each of those may come back here.
struct Mock {
    flags: MockFlags,
    emitter: MockEmitter,
    started_at_ms: i64,
    clients: &'static IndexMap<SourceId, ClientInfo>,
    games: MockGames,
    state: Mutex<State>,
    /// Set once, at the end of [`create_mock_api`]'s set-up: the parts are made with functions that use the mock.
    parts: OnceLock<Parts>,
}

impl Mock {
    fn parts(&self) -> &Parts {
        self.parts
            .get()
            .expect("create_mock_api sets the parts before it hands out the API")
    }

    /// `emitter.emit('library:changed', { reason, gameIds })`.
    fn library_changed(&self, reason: LibraryChangedReason, game_ids: Option<Vec<String>>) {
        self.emitter
            .emit(PlayOutEvent::LibraryChanged(LibraryChangedPayload {
                reason,
                game_ids,
                moved_to: None,
            }));
    }

    fn art_progress(&self, stage: ArtProgressStage, done: usize, total: usize) {
        self.emitter.emit(PlayOutEvent::ArtProgress(ArtProgress {
            stage,
            done: done as i64,
            total: total as i64,
        }));
    }

    fn hltb_progress(&self, progress: HltbProgress) {
        self.emitter.emit(PlayOutEvent::HltbProgress(progress));
    }

    fn game(&self, id: &str) -> Option<Game> {
        self.games.lock().get(id).cloned()
    }

    fn require_game(&self, id: &str) -> ApiResult<Game> {
        self.game(id)
            .ok_or_else(|| ApiError::new(format!("Unknown game {id}")))
    }

    /// Change a game in place; `None` when the library does not have it.
    fn change_game<R>(&self, id: &str, change: impl FnOnce(&mut Game) -> R) -> Option<R> {
        self.games.lock().get_mut(id).map(change)
    }

    /// The game as the screens get it.
    fn shown(&self, id: &str) -> ApiResult<LibraryGame> {
        Ok(view(&self.require_game(id)?))
    }

    fn all_games(&self) -> Vec<Game> {
        self.games.lock().values().cloned().collect()
    }

    fn running_game_id(&self) -> Option<String> {
        self.state
            .lock()
            .running
            .as_ref()
            .map(|running| running.game_id.clone())
    }

    fn settings(&self) -> Settings {
        self.state.lock().settings.clone()
    }

    fn mock_emulation_dir(&self) -> String {
        emulation_dir_of(&self.state.lock().settings)
    }

    /// The TS `updateSettings` of the closure: merge, save, tell every window. Returns the new settings.
    fn apply_settings(self: &Arc<Self>, patch: &SettingsPatch) -> Settings {
        let (offline_turned_on, igdb_changed) = {
            let mut state = self.state.lock();
            let next = merge_settings(&state.settings, patch);
            let before = std::mem::replace(&mut state.settings, next);
            (
                state.settings.library.offline_mode && !before.library.offline_mode,
                state.settings.scrapers.igdb != before.scrapers.igdb,
            )
        };
        // As the core: turning Offline Mode on downloads its PeerParty in the background.
        if offline_turned_on {
            let refresh = self.parts().peer_party.refresh_offline();
            start(async move {
                if let Err(err) = refresh.await {
                    report_error(&err);
                }
            });
        }
        if igdb_changed {
            self.lift_igdb_rejection();
        }
        // As the core (keep_roms_root_in_sync): the ROM folder is the Emulation folder's roms folder, so it follows a
        // new one.
        if patch
            .library
            .as_ref()
            .is_some_and(|library| library.emulation_dir.is_some())
        {
            let mut state = self.state.lock();
            let roms_root = format!("{}\\roms", emulation_dir_of(&state.settings));
            state.settings.library.roms_root = Some(roms_root);
        }
        let settings = self.settings();
        // The settings-streaming screen forces the host on; saving would leave it on in every later mock session.
        if !self.flags.streaming {
            save_settings(&settings);
        }
        // Like the core: every window's settings store follows the saved settings.
        self.emitter
            .emit(PlayOutEvent::SettingsChanged(settings.clone()));
        settings
    }

    /// The Emulation folder is `dir` from now on.
    fn use_emulation_dir(self: &Arc<Self>, dir: &str) {
        self.apply_settings(&SettingsPatch {
            library: Some(LibrarySettingsPatch {
                emulation_dir: Some(Some(dir.to_string())),
                ..Default::default()
            }),
            ..Default::default()
        });
    }
}

/// A function of a part's deps: `f` on the mock, or `gone` once the window dropped it. The parts hold the mock weakly
/// (it owns them).
fn with_mock<R>(mock: &Weak<Mock>, gone: impl FnOnce() -> R, f: impl FnOnce(&Arc<Mock>) -> R) -> R {
    match mock.upgrade() {
        Some(mock) => f(&mock),
        None => gone(),
    }
}

fn initial_state(flags: &MockFlags) -> State {
    let settings = load_settings(flags);
    // The empty screen has nobody signed in; the large library keeps its exact count, so the owned fixtures are only
    // merged into the sample library.
    let accounts = if flags.empty {
        signed_out_accounts()
    } else {
        mock_accounts()
    };
    State {
        update_status: UpdateStatus {
            state: UpdateState::Idle,
            current_version: MOCK_VERSION.to_string(),
            version: None,
            manual: false,
            release_url: "https://github.com/jeremybris/PlayOut/releases/latest".to_string(),
            percent: None,
            bytes_done: None,
            bytes_total: None,
            bytes_per_second: None,
            message: None,
        },
        hltb_run: None,
        hltb_runs: 0,
        hltb_generation: 0,
        hltb_run_generation: -1,
        platforms: IndexMap::new(),
        sessions: Vec::new(),
        source_state: HashMap::new(),
        discoverable: discoverable_games(),
        pending_scrape: HashMap::new(),
        replaced_media: HashMap::new(),
        running: None,
        retro_revision: 0,
        retro_key: String::new(),
        fullscreen: settings.ui.start_fullscreen,
        settings,
        system: SystemState {
            network: SystemStatusNetwork {
                connected: true,
                kind: SystemStatusNetworkKind::Wifi,
                ssid: Some("Home".to_string()),
                signal: Some(80.0),
            },
            bluetooth: SystemStatusBluetooth {
                available: true,
                on: true,
            },
            volume: SystemStatusVolume {
                level: 60.0,
                muted: false,
            },
            brightness: 70.0,
            power_mode: PowerMode::Balanced,
        },
        accounts: accounts.into_iter().map(|a| (a.source, a)).collect(),
        installs: IndexMap::new(),
        setup_installed: HashSet::new(),
        setup_running: HashSet::new(),
        setup_progress: EmulatorSetupProgress::default(),
        setup_notices: Vec::new(),
        setup_versions: HashMap::new(),
        last_update: None,
        update_runs: 0,
        igdb_rejected: flags.igdb_rejected == Some(true),
        scrape_runs: 0,
        convert_status: ConvertStatus {
            tool: None,
            downloading: None,
            running: false,
            items: Vec::new(),
            error: None,
        },
        convert_run: 0,
        status_timer: None,
        queue: Vec::new(),
        workshop_asked: HashSet::new(),
    }
}

/// The library the mock starts with, and what follows from it (platforms, sessions, scan times).
fn fill_library(
    flags: &MockFlags,
    clients: &IndexMap<SourceId, ClientInfo>,
    state: &mut State,
) -> IndexMap<String, Game> {
    let mut games: IndexMap<String, Game> = IndexMap::new();
    if flags.empty {
        return games;
    }
    let start = if flags.large {
        large_library(LARGE_LIBRARY_COUNT)
    } else {
        sample_games()
    };
    games.extend(start.into_iter().map(|g| (g.id.clone(), g)));
    if !flags.large {
        for account in state.accounts.values().filter(|a| a.signed_in) {
            games.extend(
                owned_games(account.source)
                    .into_iter()
                    .map(|g| (g.id.clone(), g)),
            );
        }
    }
    // The installed games come sized, as the app's startup pass sizes them (Settings › Storage lists them).
    for g in games.values_mut() {
        if g.installed && g.install_size.is_none() {
            g.install_size = Some(GameInstallSize {
                bytes: mock_size_of(&g.id),
                how: GameInstallSizeHow::Folder,
                path: g.install_dir.clone().or_else(|| g.rom_path.clone()),
                measured_at: "2026-11-01T00:00:00.000Z".to_string(),
                unmeasurable: None,
            });
        }
    }
    let list: Vec<Game> = games.values().cloned().collect();
    state.platforms = platforms_for(&list)
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect();
    state.sessions = sample_sessions(&list);
    for id in ALL_SOURCES {
        if clients[id].installed {
            state.source_state.insert(
                *id,
                SourceState {
                    last_scan_at: Some(days_ago(0.3)),
                    error: None,
                },
            );
        }
    }
    games
}

pub fn create_mock_api(options: MockOptions) -> Arc<dyn PlayOutApi> {
    let flags = read_mock_flags(options.search.as_deref());
    let clients: &'static IndexMap<SourceId, ClientInfo> = if flags.empty {
        &NO_CLIENTS
    } else {
        &DETECTED_CLIENTS
    };
    let mut state = initial_state(&flags);
    let games = fill_library(&flags, clients, &mut state);
    let mock = Arc::new(Mock {
        emitter: create_emitter(),
        started_at_ms: rt::date_now(),
        clients,
        games: Arc::new(Mutex::new(games)),
        state: Mutex::new(state),
        parts: OnceLock::new(),
        flags,
    });

    // PORT-NOTE: `window.addEventListener('focus' / 'blur')`. The listeners live as long as the window, as before.
    for (event, focused) in [("focus", true), ("blur", false)] {
        let emitter = mock.emitter.clone();
        let _ = dom::listen(
            NodeRef::window(),
            event,
            ListenOptions::DEFAULT,
            move |_| emitter.emit(PlayOutEvent::WindowFocus(WindowFocusPayload { focused })),
        );
    }

    if mock.parts.set(create_parts(&mock)).is_err() {
        unreachable!("the parts are set once");
    }
    seed_queue(&mock);
    if mock.flags.bars {
        run_bars(&mock);
    }

    let flags = &mock.flags;
    log(&format!(
        "mock API ready: {} games{}{}{}",
        mock.games.lock().len(),
        if flags.empty { " (empty screen)" } else { "" },
        if flags.large {
            " (generated large library)"
        } else {
            ""
        },
        if flags.slow { ", slow mode" } else { "" }
    ));
    let latency = if flags.slow { SLOW_LATENCY_MS } else { 0 };
    Arc::new(index_api::MockApi::new(mock, latency))
}

/// The other parts of the mock, wired to this one, in the original's order.
fn create_parts(mock: &Arc<Mock>) -> Parts {
    let emitter = || mock.emitter.clone();
    let games = || mock.games.clone();
    let weak = || Arc::downgrade(mock);
    let log_line: MockLog = Arc::new(log);
    let some_log = || Some(log_line.clone());
    let settings = || -> Arc<dyn Fn() -> Settings + Send + Sync> {
        let mock = weak();
        Arc::new(move || with_mock(&mock, default_settings, |m| m.settings()))
    };
    let running_game_id = || -> Arc<dyn Fn() -> Option<String> + Send + Sync> {
        let mock = weak();
        Arc::new(move || with_mock(&mock, || None, |m| m.running_game_id()))
    };
    let emulation_dir = || -> Arc<dyn Fn() -> String + Send + Sync> {
        let mock = weak();
        Arc::new(move || {
            with_mock(
                &mock,
                || MOCK_EMULATION_DIR.to_string(),
                |m| m.mock_emulation_dir(),
            )
        })
    };
    let end_session = || -> Arc<dyn Fn() + Send + Sync> {
        let mock = weak();
        Arc::new(move || with_mock(&mock, || (), |m| m.end_session()))
    };
    // The same for a recompilation and for PeerParty: why the game cannot start, or null once its session runs.
    let start_session = || -> Arc<dyn Fn(&str) -> Option<String> + Send + Sync> {
        let mock = weak();
        Arc::new(move |game_id: &str| {
            with_mock(
                &mock,
                || Some("Unknown game".to_string()),
                |m| m.start_session(game_id),
            )
        })
    };

    let streaming = create_streaming_mock(StreamingMockDeps {
        first_start: mock.flags.first_start,
        // Asks the recompilation mock, made below: host-only games' recompilations.
        recomp_for: Some({
            let mock = weak();
            Arc::new(move |game: &Game| {
                with_mock(
                    &mock,
                    || None,
                    |m| m.parts.get().and_then(|p| p.recomp.recomp_for_game(game)),
                )
            })
        }),
        emitter: emitter(),
        settings: settings(),
        games: games(),
        download_ended: Some({
            let mock = weak();
            Arc::new(move |game_id: &str| with_mock(&mock, || (), |m| m.leave_queue(game_id)))
        }),
        host_removed: Some({
            let mock = weak();
            Arc::new(move |host_id: &str| with_mock(&mock, || (), |m| m.host_removed(host_id)))
        }),
        add_game: {
            let mock = weak();
            Arc::new(move |game: Game| with_mock(&mock, || (), |m| m.add_downloaded_game(game)))
        },
        take_sessions: Some({
            let mock = weak();
            Arc::new(move |host_id: &str, list: Vec<PlaySession>| {
                with_mock(&mock, || (), |m| m.take_sessions(host_id, list))
            })
        }),
        empty: mock.flags.empty,
        showcase: mock.flags.streaming,
    });

    if mock.flags.overlay {
        preview_session(mock);
    }

    // Recompilations (recomp.rs): Doom 64 has two, one installed; Sonic 2 has one that needs Data.rsdk.
    let recomp = create_recomp_mock(RecompMockDeps {
        emitter: emitter(),
        games: games(),
        start_session: start_session(),
        end_session: Some(end_session()),
        running_game_id: Some(running_game_id()),
        conflict: mock.flags.recomp_conflict,
        pinned: mock.flags.recomp_pinned,
        emulation_dir: Some(emulation_dir()),
        log: some_log(),
    });

    // VR mods (vr_mods.rs): Final Fantasy 16 VR downloaded one release behind, GitHub, Quest-only and Nexus mods.
    let vr_mods = create_vr_mods_mock(VrModsMockDeps {
        emitter: emitter(),
        log: some_log(),
    });

    let metadata_cloud = create_metadata_cloud_mock(MetadataCloudMockDeps { emitter: emitter() });

    // Steam DLC (steam_dlc.rs): Cyberpunk 2077 and Helldivers 2 installed, Red Dead Redemption 2 to install.
    let steam_dlc = create_steam_dlc_mock(SteamDlcMockDeps {
        emitter: emitter(),
        games: games(),
        running_title: {
            let mock = weak();
            Arc::new(move || with_mock(&mock, || None, |m| m.running_title()))
        },
        open_external: {
            let mock = weak();
            Arc::new(move |url: &str| -> BoxFuture<'static, ApiResult<()>> {
                let mock = mock.upgrade();
                let url = url.to_string();
                Box::pin(async move {
                    match mock {
                        Some(mock) => mock.open_external(&url).await,
                        None => Ok(()),
                    }
                })
            })
        },
        log: some_log(),
    });

    // Upgrades (upgrades.rs): Cyberpunk 2077 has old DLSS / FSR / XeSS files, Helldivers 2 warns about bans.
    let upgrades = create_upgrades_mock(UpgradesMockDeps {
        emitter: emitter(),
        games: games(),
        log: some_log(),
    });

    // PC Saves (pc_saves.rs): a game you added gets a save folder from its Edit sheet; the path picked picks the
    // state.
    let pc_saves = create_pc_saves_mock(PcSavesMockDeps {
        emitter: emitter(),
        games: games(),
        emulation_dir: emulation_dir(),
        feature_on: {
            let settings = settings();
            Arc::new(move || settings().library.copy_pc_saves)
        },
        running_id: running_game_id(),
        now: Arc::new(now),
    });

    // PeerParty (peerparty.rs): installed multiplayer PC games without competitive tags or anti-cheat get LAN play and
    // split-screen.
    let peer_party = create_peer_party_mock(PeerPartyMockDeps {
        emitter: emitter(),
        games: games(),
        start_session: start_session(),
        running_game_id: Some(running_game_id()),
        start_with_session: Some(mock.flags.overlay && mock.flags.peer_party == Some(true)),
        start_split: mock.flags.peer_party_split,
        offline_mode: Some({
            let settings = settings();
            Arc::new(move || settings().library.offline_mode)
        }),
        offline_installed: mock.flags.offline,
        offline_fail: mock.flags.offline_fail,
        log: some_log(),
    });

    let overlay = create_overlay_mock(OverlayMockDeps {
        emitter: emitter(),
        settings: settings(),
        update_settings: {
            let mock = weak();
            Arc::new(move |patch: SettingsPatch| {
                with_mock(
                    &mock,
                    || (),
                    |m| {
                        m.apply_settings(&patch);
                    },
                )
            })
        },
        games: games(),
        running_game_id: running_game_id(),
        end_session: end_session(),
        open_at_start: mock.flags.overlay,
    });

    // The overlay's Friends tab (friends.rs): Steam friends in a game, online and offline.
    let friends = create_friends_mock(FriendsMockDeps {
        mode: mock.flags.friends,
        close_overlay: {
            let overlay = overlay.api.clone();
            Arc::new(move || {
                let overlay = overlay.clone();
                Box::pin(async move { overlay.close_overlay().await })
            })
        },
        now: None,
        log: some_log(),
    });

    // The game page's Steam links (web_viewer.rs): the viewer opens a placeholder, no web page.
    let web_viewer = create_web_viewer_mock(emitter(), some_log());

    Parts {
        streaming,
        recomp,
        vr_mods,
        metadata_cloud,
        steam_dlc,
        upgrades,
        pc_saves,
        peer_party,
        overlay,
        friends,
        web_viewer,
    }
}

/// `?overlay=1` previews the overlay window: a game is running (with no end, so the preview stays) under it.
fn preview_session(mock: &Arc<Mock>) {
    let mut candidates: Vec<Game> = mock
        .all_games()
        .into_iter()
        .filter(|g| g.installed && !g.hidden)
        .collect();
    // The last played first (ISO times: text order is time order).
    candidates.sort_by(|a, b| {
        let played = |g: &Game| g.last_played.clone().unwrap_or_default();
        played(b).cmp(&played(a))
    });
    let Some(game) = candidates.into_iter().next() else {
        return;
    };
    let started_at = now();
    let session_id = short_id("s", &format!("{}:{started_at}", game.id));
    let mut state = mock.state.lock();
    state.sessions.push(PlaySession {
        id: session_id.clone(),
        game_id: game.id.clone(),
        started_at: started_at.clone(),
        ..Default::default()
    });
    state.running = Some(RunningSession {
        session_id,
        game_id: game.id,
        started_at,
    });
}

/// The seeded installs of `screen=detail-installing`, `queue=1` and `rom=1`.
fn seed_queue(mock: &Arc<Mock>) {
    let flags = &mock.flags;
    let rom_flag = flags.rom == Some(true);
    let paused = flags.queue_paused == Some(true);
    if flags.installing {
        let owned = owned_games_in_order(mock.games.lock().values());
        if let Some((seeded, rest)) = owned.split_first() {
            let behind = rest.iter().take(if flags.queue { 2 } else { 0 });
            let waiting = |g: &Game| index_queue::queue_entry(g, InstallQueueEntryState::Waiting);
            if rom_flag {
                // The host ROM download (below) is the active one: the store games wait behind it.
                mock.state.lock().queue =
                    std::iter::once(seeded).chain(behind).map(waiting).collect();
            } else {
                let mut active = index_queue::queue_entry(seeded, InstallQueueEntryState::Active);
                active.paused = paused.then_some(true);
                mock.state.lock().queue = vec![active];
                mock.start_install(seeded, INSTALLING_SCREEN_PERCENT, INSTALL_HOLD_MS);
                mock.state.lock().queue.extend(behind.map(waiting));
            }
        }
    }
    if rom_flag {
        // No host paired (screen=empty) or no ROM folder: nothing to seed.
        let Ok(rom) = mock.parts().streaming.rom.check(MOCK_HOST_ROM_ID) else {
            return;
        };
        let entry = index_queue::rom_queue_entry(
            MOCK_HOST_ROM_ID,
            &rom.title,
            &rom.host_name,
            InstallQueueEntryState::Active,
        );
        mock.state.lock().queue.insert(0, entry);
        // After the stores have subscribed (the emitter drops events nobody listens to yet).
        let mock = mock.clone();
        rt::set_timeout(0, move || {
            let rom = &mock.parts().streaming.rom;
            if !rom.start(MOCK_HOST_ROM_ID, Some(ROM_SEED_PERCENT)) {
                mock.leave_queue(MOCK_HOST_ROM_ID);
                return;
            }
            if paused {
                mock.pause_entry(MOCK_HOST_ROM_ID);
                mock.emit_queue();
            }
        });
    }
}

/// `bars=1`: the background passes behind the bottom bars.
// PORT-NOTE: setInterval loops that cleared themselves are tasks that end.
fn run_bars(mock: &Arc<Mock>) {
    // A review scores pass (a moment of Steam, then IGDB title searches) beside a slow install-size scan. Both end
    // with the ratings pass: the size scan counts the same games.
    let titles: Vec<String> = mock
        .games
        .lock()
        .values()
        .map(|g| g.title.clone())
        .collect();
    let total = titles.len();
    let ratings = |emitter: &MockEmitter, done: usize, total: usize, stage, current| {
        emitter.emit(PlayOutEvent::RatingsProgress(RatingsProgress {
            done: done as i64,
            total: total as i64,
            stage,
            paused: None,
            current,
        }));
    };
    let sizes = |emitter: &MockEmitter, done: usize, total: usize| {
        emitter.emit(PlayOutEvent::InstallSizeProgress(
            InstallSizeProgressPayload {
                remaining: (total - done) as i64,
                done: done as i64,
                total: total as i64,
                ..Default::default()
            },
        ));
    };
    let hltb = |emitter: &MockEmitter, done: usize, total: usize, current| {
        emitter.emit(PlayOutEvent::HltbProgress(HltbProgress {
            done: done as i64,
            total: total as i64,
            current,
            source: None,
        }));
    };
    let screenshots = |emitter: &MockEmitter, done: usize, total: usize, current| {
        emitter.emit(PlayOutEvent::ScreenshotsProgress(ScreenshotsProgress {
            done: done as i64,
            total: total as i64,
            current,
        }));
    };
    // After the store has subscribed (the emitter drops events nobody listens to yet).
    // Game Mag Ratings' file for the ROM games first.
    let emitter = mock.emitter.clone();
    rt::set_timeout(0, move || {
        ratings(&emitter, 0, total, RatingsProgressStage::Gmr, None)
    });
    let emitter = mock.emitter.clone();
    rt::spawn_detached(async move {
        for done in 0..=total {
            rt::sleep_ms(1000).await;
            let title = |ahead: usize| (total > 0).then(|| titles[(done + ahead) % total].clone());
            ratings(&emitter, done, total, RatingsProgressStage::Igdb, title(0));
            sizes(&emitter, done, total);
            hltb(&emitter, done, total, title(7));
            screenshots(&emitter, done, total, title(3));
        }
        rt::sleep_ms(1000).await;
        hltb(&emitter, 0, 0, None);
        screenshots(&emitter, 0, 0, None);
        ratings(&emitter, 0, 0, RatingsProgressStage::Steam, None);
        sizes(&emitter, 0, 0);
    });

    // The art downloads of an import: one cover per game in a few seconds, then the remaining art more slowly.
    let mock = mock.clone();
    rt::spawn_detached(async move {
        let mut covered = 0;
        while covered < total {
            rt::sleep_ms(250).await;
            covered = total.min(covered + 3);
            mock.art_progress(ArtProgressStage::Cover, covered, total);
        }
        for arted in 1..=total {
            rt::sleep_ms(250).await;
            mock.art_progress(ArtProgressStage::Art, arted, total);
        }
        rt::sleep_ms(250).await;
        mock.art_progress(ArtProgressStage::Cover, 0, 0);
    });
}
