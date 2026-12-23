// Steam DLC picker and Manage DLC (Play menu): which DLC of a Steam game is on, and turning them on or off.
//
// Steam keeps the choice in the game's appmanifest_<appid>.acf (acf.rs). Steam reads that file when it starts and
// writes it over while it runs, so a change closes Steam cleanly (`steam.exe -shutdown`, never a kill, never while a
// game runs or Steam downloads), backs the file up, edits only `UserConfig.DisabledDLC` and starts Steam again with
// `-silent`; Steam then removes or downloads the DLC content on its own (live-tested 2026-11-15).
//
// Steam's install dialog offers no DLC choice and the acf only exists once Steam starts installing, so a choice made
// before the install is kept as a plan (steam-dlc-plans.json) and applied once the game is installed: Steam installs
// every owned DLC and the plan turns the unwanted ones off afterwards.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use icu_collator::CollatorBorrowed;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::collation::numeric_base_collator;
use playout_shared::i18n::system_locale;
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, PlayOutEvent, PlayOutEventName, SourceId, SteamDlcAppliedPayload, SteamDlcInfo,
    SteamDlcItem, SteamDlcResult,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::Handle;

use crate::events::EventBus;
use crate::game_database::files::date_parse_ms;
use crate::home_button::io::{
    create_real_io, reg_query, running_processes, win32_join, write_file_atomic, HomeButtonIo,
    RegData, RunCommand,
};
use crate::home_button::steam_vdf::{decode_vdf, encode_vdf};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::providers::steam::{detect_steam, parse_library_folders};
use crate::scrapers::steam_store::steam_app_id_of;
use crate::services::library_service::LibraryService;
use crate::store::json_store::{JsonStore, JsonStoreOptions};
use crate::util::fs::{list_dir, read_text_if_exists};

use super::acf::{
    acf_shows_download, positive_integer, read_acf_dlc, write_user_disabled_dlc, AcfDlcState,
};
use super::steamcmd::{fetch_item_names, fetch_steamcmd_dlc, SteamcmdDlc};

const STEAM_KEY: &str = "HKCU\\Software\\Valve\\Steam";
/// Steam's DLC list of a game is read again after this long.
const LIST_CACHE_MS: i64 = 6 * 60 * 60_000;
/// A list whose names could not be read is read again sooner.
const LIST_RETRY_MS: i64 = 10 * 60_000;
const OWNED_CACHE_MS: i64 = 10 * 60_000;
/// A plan of an installed game that could not be applied for this long (a game always running...) is given up.
const PLAN_APPLY_MAX_MS: i64 = 7 * 24 * 60 * 60_000;
/// A plan of a game that never got installed is dropped after this long.
const PLAN_INSTALL_MAX_MS: i64 = 30 * 24 * 60 * 60_000;
const SLOW_EXIT_WATCH_MS: u64 = 5 * 60_000;
const SLOW_EXIT_POLL_MS: u64 = 2_000;
/// A waiting plan stops closing Steam by itself after Steam failed to close in time this many times.
const MAX_PLAN_SHUTDOWN_TIMEOUTS: u32 = 2;
/// A plan of a game no longer installing (nor installed) is kept this long after it was made (the install starts).
const PLAN_INSTALL_GRACE_MS: i64 = 2 * 60_000;
/// While a plan's game is not installed yet, plans are looked at this often (a cancelled install drops its plan).
const PLAN_WAIT_CHECK_MS: u64 = 5 * 60_000;
/// How long an apply under way gets to finish when PlayOut quits.
const DISPOSE_WAIT_MS: u64 = 10_000;

pub fn dlc_list_failed_message() -> String {
    t_main("mainSteamDlc.listFailed", None)
}

pub fn running_check_failed_message() -> String {
    t_main("mainSteamDlc.runningCheckFailed", None)
}

pub fn game_running_message() -> String {
    t_main("mainSteamDlc.gameRunning", None)
}

pub fn steam_downloading_message() -> String {
    t_main("mainSteamDlc.steamDownloading", None)
}

/// `tMain(key, { title })`.
fn t_title(key: &str, title: &str) -> String {
    t_main(key, Some(&translate_vars! { "title" => title }))
}

#[async_trait]
pub trait SteamDlcIo: HomeButtonIo {
    /// File names in a folder; empty when it cannot be read.
    async fn list_dir(&self, path: &Path) -> Vec<String>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SteamPaths {
    /// Steam's folder (steam.exe), None when Steam is not installed.
    pub root: Option<String>,
    /// Every Steam library folder (each has a steamapps folder).
    pub libraries: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    app_id: i64,
    disabled: Vec<i64>,
    created_at: String,
    /// When the game was first seen installed with this plan waiting (the 7 days of retries count from here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    installed_at: Option<String>,
    /// PORT-NOTE: TypeScript told a plan from a newer one by object identity; every new plan gets its own number.
    #[serde(skip)]
    identity: u64,
}

fn next_plan_identity() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, AtomicOrdering::Relaxed)
}

type Plans = IndexMap<String, Plan>;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlansFile {
    version: u32,
    plans: Plans,
}

/// An apply's result; `timed_out`: Steam did not close in time (a waiting plan counts these).
struct ApplyResult {
    result: SteamDlcResult,
    timed_out: bool,
}

impl ApplyResult {
    fn failed(error: String) -> Self {
        ApplyResult {
            result: failed(error),
            timed_out: false,
        }
    }

    fn done(restarted_steam: bool) -> Self {
        ApplyResult {
            result: SteamDlcResult {
                ok: true,
                restarted_steam: Some(restarted_steam),
                ..Default::default()
            },
            timed_out: false,
        }
    }
}

fn failed(error: String) -> SteamDlcResult {
    SteamDlcResult {
        ok: false,
        error: Some(error),
        ..Default::default()
    }
}

fn planned() -> SteamDlcResult {
    SteamDlcResult {
        ok: true,
        planned: Some(true),
        ..Default::default()
    }
}

/// The library as the service reads it (TS `{ getGame(id): Game | undefined }`).
pub trait SteamDlcLibrary: Send + Sync {
    fn get_game(&self, id: &str) -> Option<Game>;
}

impl SteamDlcLibrary for LibraryService {
    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }
}

pub struct SteamDlcDeps {
    pub library: Arc<dyn SteamDlcLibrary>,
    pub events: Arc<EventBus>,
    pub log: Logger,
    /// steam-dlc-plans.json under userData.
    pub plans_file: PathBuf,
    /// A game PlayOut started is running.
    pub game_running: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Opens a steam:// URI (the same path installs use).
    pub open_external: Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    /// The signed-in Steam account's owned app ids; None when unknown.
    pub owned_apps: Option<Arc<dyn Fn() -> BoxFuture<'static, Option<HashSet<i64>>> + Send + Sync>>,
    /// Game ids PlayOut is installing or has waiting in its install queue (installs tracked_game_ids): a plan whose
    /// install left both without the game being installed (cancelled, removed from the queue) is dropped.
    pub install_active: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    // Injectable for tests
    pub io: Option<Arc<dyn SteamDlcIo>>,
    pub steam_paths: Option<SteamPathsFn>,
    pub app_dlc: Option<AppDlcFn>,
    pub names: Option<NamesFn>,
    /// Epoch milliseconds.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// How long Steam gets to close (default 60 s), polled every `poll_ms` (default 1 s).
    pub shutdown_timeout_ms: Option<u64>,
    pub poll_ms: Option<u64>,
    /// How often a waiting plan of an installed game is tried again (default 60 s).
    pub retry_ms: Option<u64>,
    /// Delay before plans are looked at after a library change (default 5 s) and at start (default 15 s).
    pub change_delay_ms: Option<u64>,
    pub start_delay_ms: Option<u64>,
}

pub type SteamPathsFn = Arc<dyn Fn() -> BoxFuture<'static, SteamPaths> + Send + Sync>;
pub type AppDlcFn =
    Arc<dyn Fn(i64) -> BoxFuture<'static, anyhow::Result<Vec<SteamcmdDlc>>> + Send + Sync>;
pub type NamesFn =
    Arc<dyn Fn(Vec<i64>) -> BoxFuture<'static, anyhow::Result<HashMap<i64, String>>> + Send + Sync>;

#[derive(Debug, Clone)]
struct DlcEntry {
    dlc: SteamcmdDlc,
    name: String,
}

/// The real [`SteamDlcIo`]: the home button's, and folder listings.
struct RealSteamDlcIo(Arc<dyn HomeButtonIo>);

#[async_trait]
impl HomeButtonIo for RealSteamDlcIo {
    fn run(&self) -> RunCommand {
        self.0.run()
    }

    async fn read_file(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        self.0.read_file(path).await
    }

    async fn write_file(&self, path: &Path, data: &[u8]) -> anyhow::Result<()> {
        self.0.write_file(path, data).await
    }

    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        self.0.rename(from, to).await
    }

    async fn copy_file(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        self.0.copy_file(from, to).await
    }

    async fn mkdir(&self, path: &Path) -> anyhow::Result<()> {
        self.0.mkdir(path).await
    }

    async fn exists(&self, path: &Path) -> bool {
        self.0.exists(path).await
    }

    fn spawn_detached(&self, file: &str, args: &[String]) {
        self.0.spawn_detached(file, args)
    }

    async fn sleep(&self, ms: u64) {
        self.0.sleep(ms).await
    }

    fn env(&self, name: &str) -> Option<String> {
        self.0.env(name)
    }
}

#[async_trait]
impl SteamDlcIo for RealSteamDlcIo {
    async fn list_dir(&self, path: &Path) -> Vec<String> {
        list_dir(path)
            .await
            .into_iter()
            .filter(|d| d.is_file())
            .map(|d| d.name)
            .collect()
    }
}

fn default_io() -> Arc<dyn SteamDlcIo> {
    Arc::new(RealSteamDlcIo(create_real_io()))
}

async fn default_steam_paths() -> SteamPaths {
    let Some(root) = detect_steam(None).await.root else {
        return SteamPaths::default();
    };
    let file = win32_join(&[&root, "steamapps", "libraryfolders.vdf"]);
    let libraries = read_text_if_exists(&file)
        .await
        .filter(|text| !text.is_empty())
        .and_then(|text| parse_library_folders(&text, &root).ok())
        // The Steam folder alone.
        .unwrap_or_else(|| vec![root.clone()]);
    SteamPaths {
        root: Some(root),
        libraries,
    }
}

fn normalize_plans(raw: Value) -> Option<PlansFile> {
    if !raw.is_object() && !raw.is_array() {
        return None;
    }
    let mut plans = Plans::new();
    for (id, plan) in raw
        .get("plans")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let (Some(app_id), Some(disabled)) = (
            plan.get("appId").and_then(Value::as_f64),
            plan.get("disabled").and_then(Value::as_array),
        ) else {
            continue;
        };
        let text = |field: &str| plan.get(field).and_then(Value::as_str).map(str::to_string);
        plans.insert(
            id.clone(),
            Plan {
                app_id: app_id as i64,
                disabled: disabled
                    .iter()
                    .filter_map(|n| n.as_f64().and_then(positive_integer))
                    .collect(),
                created_at: text("createdAt")
                    .unwrap_or_else(|| iso_string(Utc::now().timestamp_millis())),
                installed_at: text("installedAt"),
                identity: next_plan_identity(),
            },
        );
    }
    Some(PlansFile { version: 1, plans })
}

/// JavaScript's `new Date(ms).toISOString()`.
fn iso_string(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn sorted_unique(ids: impl IntoIterator<Item = i64>) -> Vec<i64> {
    let mut out: Vec<i64> = ids.into_iter().collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn same_ids(a: &[i64], b: &[i64]) -> bool {
    sorted_unique(a.iter().copied()) == sorted_unique(b.iter().copied())
}

fn joined(ids: &[i64], separator: &str) -> String {
    ids.iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(separator)
}

// --- names in order ------------------------------------------------------------------------------------------------

/// The collator of `localeCompare(b, undefined, { sensitivity: 'base', numeric: true })`: numbers by value, case and
/// accents never tell two names apart.
static NAME_COLLATOR: LazyLock<CollatorBorrowed<'static>> =
    LazyLock::new(|| numeric_base_collator(Some(system_locale())));

/// By name, then app id.
fn compare_entries(a: &DlcEntry, b: &DlcEntry) -> Ordering {
    NAME_COLLATOR
        .compare(&a.name, &b.name)
        .then_with(|| a.dlc.app_id.cmp(&b.dlc.app_id))
}

// --- Windows paths -------------------------------------------------------------------------------------------------

fn is_separator(byte: u8) -> bool {
    byte == b'\\' || byte == b'/'
}

fn has_drive(path: &[u8]) -> bool {
    path.len() >= 2 && path[0].is_ascii_alphabetic() && path[1] == b':'
}

/// Node's `path.win32.dirname`.
// Separators, drive letters and ':' are ASCII, so every index cut at is a character boundary.
fn win32_dirname(path: &str) -> &str {
    let bytes = path.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return ".";
    }
    if len == 1 {
        return if is_separator(bytes[0]) { path } else { "." };
    }
    let skip = |from: usize, separators: bool| {
        (from..len)
            .find(|i| is_separator(bytes[*i]) != separators)
            .unwrap_or(len)
    };
    let mut root_end: Option<usize> = None;
    if is_separator(bytes[0]) {
        root_end = Some(1);
        if is_separator(bytes[1]) {
            // A UNC root: \\server\share\
            let server_end = skip(2, false);
            let share = skip(server_end, true);
            if server_end > 2 && server_end < len && share < len {
                let share_end = skip(share, false);
                if share_end == len {
                    return path;
                }
                root_end = Some(share_end + 1);
            }
        }
    } else if has_drive(bytes) {
        root_end = Some(if len > 2 && is_separator(bytes[2]) {
            3
        } else {
            2
        });
    }
    let offset = root_end.unwrap_or(0);
    let mut matched_slash = true;
    for i in (offset..len).rev() {
        if !is_separator(bytes[i]) {
            matched_slash = false;
        } else if !matched_slash {
            return &path[..i];
        }
    }
    root_end.map_or(".", |end| &path[..end])
}

/// Node's `path.win32.basename`.
fn win32_basename(path: &str) -> &str {
    let path = if has_drive(path.as_bytes()) {
        &path[2..]
    } else {
        path
    };
    path.trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
}

// --- the service ---------------------------------------------------------------------------------------------------

static APPMANIFEST_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?i-u:appmanifest_)[0-9]+\.(?i-u:acf)$").expect("static regex"));

struct ListCache {
    until: i64,
    items: Vec<DlcEntry>,
}

struct OwnedCache {
    until: i64,
    value: Option<HashSet<i64>>,
}

#[derive(Default)]
struct State {
    list_cache: HashMap<i64, ListCache>,
    owned_cache: Option<OwnedCache>,
    slow_exit: bool,
    /// steam.exe of a Steam this service closed and has not started again yet (PlayOut quitting starts it).
    closed_steam: Option<String>,
    /// Per plan, how many times Steam did not close in time: after MAX_PLAN_SHUTDOWN_TIMEOUTS the plan gives up.
    shutdown_timeouts: HashMap<String, u32>,
    /// The scheduled look at the plans: its number (an older timer that just fired does nothing) and its task.
    timer: Option<(u64, tokio::task::AbortHandle)>,
    timer_count: u64,
    processing: Option<Shared<BoxFuture<'static, ()>>>,
    process_again: bool,
    unsubscribe: Vec<Unsubscribe>,
    /// The runtime tasks are started on when an event arrives on a thread outside it.
    runtime: Option<Handle>,
}

struct Inner {
    library: Arc<dyn SteamDlcLibrary>,
    events: Arc<EventBus>,
    log: Logger,
    game_running: Arc<dyn Fn() -> bool + Send + Sync>,
    open_external: Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    owned_apps: Option<Arc<dyn Fn() -> BoxFuture<'static, Option<HashSet<i64>>> + Send + Sync>>,
    install_active: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    io: Arc<dyn SteamDlcIo>,
    steam_paths: SteamPathsFn,
    app_dlc: AppDlcFn,
    names: NamesFn,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    shutdown_timeout_ms: u64,
    poll_ms: u64,
    retry_ms: u64,
    change_delay_ms: u64,
    start_delay_ms: u64,
    store: JsonStore<PlansFile>,
    loaded: tokio::sync::OnceCell<()>,
    /// One apply at a time, in the order they were asked for (TS: the apply chain; this lock is fair).
    apply_turn: tokio::sync::Mutex<()>,
    disposed: AtomicBool,
    state: Mutex<State>,
}

/// Which DLC of a Steam game is on, and turning them on or off. Cloning gives another handle on the same service.
#[derive(Clone)]
pub struct SteamDlcService {
    inner: Arc<Inner>,
}

pub fn create_steam_dlc_service(deps: SteamDlcDeps) -> SteamDlcService {
    let store = JsonStore::new(
        JsonStoreOptions::new(deps.plans_file, || PlansFile {
            version: 1,
            plans: Plans::new(),
        })
        .normalize(normalize_plans),
    );
    SteamDlcService {
        inner: Arc::new(Inner {
            library: deps.library,
            events: deps.events,
            log: deps.log,
            game_running: deps.game_running,
            open_external: deps.open_external,
            owned_apps: deps.owned_apps,
            install_active: deps.install_active,
            io: deps.io.unwrap_or_else(default_io),
            steam_paths: deps
                .steam_paths
                .unwrap_or_else(|| Arc::new(|| default_steam_paths().boxed())),
            app_dlc: deps
                .app_dlc
                .unwrap_or_else(|| Arc::new(|app_id| fetch_steamcmd_dlc(app_id).boxed())),
            names: deps.names.unwrap_or_else(|| {
                Arc::new(|ids| async move { fetch_item_names(&ids).await }.boxed())
            }),
            now: deps
                .now
                .unwrap_or_else(|| Arc::new(|| Utc::now().timestamp_millis())),
            shutdown_timeout_ms: deps.shutdown_timeout_ms.unwrap_or(60_000),
            poll_ms: deps.poll_ms.unwrap_or(1_000),
            retry_ms: deps.retry_ms.unwrap_or(60_000),
            change_delay_ms: deps.change_delay_ms.unwrap_or(5_000),
            start_delay_ms: deps.start_delay_ms.unwrap_or(15_000),
            store,
            loaded: tokio::sync::OnceCell::new(),
            apply_turn: tokio::sync::Mutex::new(()),
            disposed: AtomicBool::new(false),
            state: Mutex::new(State {
                runtime: Handle::try_current().ok(),
                ..State::default()
            }),
        }),
    }
}

impl SteamDlcService {
    pub async fn steam_dlc(&self, game_id: &str) -> anyhow::Result<SteamDlcInfo> {
        self.inner.steam_dlc(game_id).await
    }

    // PORT-NOTE: runs as a task of its own: a JS promise finishes whether or not anyone still waits for it, and a
    // caller that goes away must not leave Steam closed half way.
    pub async fn set_steam_dlc(
        &self,
        game_id: &str,
        disabled: &[i64],
    ) -> anyhow::Result<SteamDlcResult> {
        let inner = self.inner.clone();
        let game_id = game_id.to_string();
        let disabled = disabled.to_vec();
        crate::main_process::spawn_awaited(
            async move { inner.set_steam_dlc(&game_id, &disabled).await },
        )
        .await?
    }

    pub async fn open_steam_dlc_page(&self, game_id: &str) -> anyhow::Result<()> {
        let (_, app_id) = self.inner.steam_game(game_id)?;
        (self.inner.open_external)(&format!("steam://nav/games/details/{app_id}")).await
    }

    /// Look at the waiting plans now and after every library change.
    pub fn start(&self) {
        let inner = &self.inner;
        if let Some(runtime) = inner.runtime() {
            let inner = inner.clone();
            runtime.spawn(async move {
                match crate::main_process::caught(inner.ensure_loaded()).await {
                    Ok(()) if inner.has_plans() => inner.schedule(inner.start_delay_ms),
                    Ok(()) => {}
                    Err(err) => inner.log.warn(format!("DLC plans not read: {err:#}")),
                }
            });
        }
        let on_change = |weak: Weak<Inner>| {
            move |_: &PlayOutEvent| {
                if let Some(inner) = weak.upgrade() {
                    if inner.has_plans() {
                        inner.schedule(inner.change_delay_ms);
                    }
                }
            }
        };
        let off_library = inner.events.on(
            PlayOutEventName::LibraryChanged,
            on_change(Arc::downgrade(inner)),
        );
        // A cancelled or removed install changes the queue, not the library.
        let off_queue = inner.events.on(
            PlayOutEventName::InstallsQueue,
            on_change(Arc::downgrade(inner)),
        );
        inner
            .state
            .lock()
            .unsubscribe
            .extend([off_library, off_queue]);
    }

    /// Apply every plan whose game is installed (exposed for tests; `start` schedules it).
    pub async fn process_plans(&self) {
        if let Some(processing) = self.inner.process_plans() {
            processing.await;
        }
    }

    pub async fn dispose(&self) {
        let inner = &self.inner;
        // An apply under way gets a moment to finish (Steam closed, file written, Steam started again).
        let _ = tokio::time::timeout(
            Duration::from_millis(DISPOSE_WAIT_MS),
            inner.apply_turn.lock(),
        )
        .await;
        inner.disposed.store(true, AtomicOrdering::SeqCst);
        // PlayOut quit after closing Steam and before starting it again: Steam must not stay closed.
        let closed_steam = inner.state.lock().closed_steam.take();
        if let Some(exe) = closed_steam {
            inner.start_steam(&exe);
        }
        let (timer, unsubscribe) = {
            let mut state = inner.state.lock();
            (state.timer.take(), std::mem::take(&mut state.unsubscribe))
        };
        if let Some((_, task)) = timer {
            task.abort();
        }
        for off in unsubscribe {
            off();
        }
        // PORT-NOTE: only once the plans were read. The TS wrote the (empty) defaults over a file it had not read or
        // could not read, losing the plans in it.
        if inner.loaded.initialized() {
            inner.store.flush().await;
        }
    }
}

/// What became of a plan: applied (or nothing to do), blocked for now (Steam busy...), or an error to report and
/// give up on.
enum PlanOutcome {
    Done,
    Retry(String),
    GiveUp(String),
}

fn known_ids(acf: Option<&AcfDlcState>) -> Vec<i64> {
    acf.map_or_else(Vec::new, |acf| {
        sorted_unique(
            [
                &acf.installed_dlc,
                &acf.user_disabled,
                &acf.mounted_disabled,
            ]
            .into_iter()
            .flatten()
            .copied(),
        )
    })
}

/// The DLC a request may switch: listed, not Steam-only, and not hidden as not owned (what Manage DLC and the picker
/// show). Every other id keeps the state Steam has for it, so a change never touches DLC the user could not see.
fn switchable_ids(
    items: &[DlcEntry],
    acf: Option<&AcfDlcState>,
    owned: Option<&HashSet<i64>>,
) -> HashSet<i64> {
    items
        .iter()
        .map(|entry| &entry.dlc)
        .filter(|d| !d.steam_only)
        .map(|d| d.app_id)
        .filter(|id| {
            acf.is_some_and(|acf| acf.installed_dlc.contains(id))
                || owned.is_none_or(|owned| owned.contains(id))
        })
        .collect()
}

/// `wanted` for the switchable DLC, and the ids the user could not switch as they are now.
fn final_disabled(
    wanted: &[i64],
    switchable: &HashSet<i64>,
    acf: Option<&AcfDlcState>,
) -> Vec<i64> {
    let kept = acf.map_or(&[][..], |acf| &acf.user_disabled);
    sorted_unique(
        wanted
            .iter()
            .filter(|id| switchable.contains(id))
            .chain(kept.iter().filter(|id| !switchable.contains(id)))
            .copied(),
    )
}

/// The steamapps folders to look in: the game's own library first (its installDir is steamapps\common\<dir>).
fn steamapps_dirs(game: &Game, paths: &SteamPaths) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    if let Some(install_dir) = game.install_dir.as_deref().filter(|dir| !dir.is_empty()) {
        let common = win32_dirname(install_dir);
        if win32_basename(common).to_lowercase() == "common" {
            dirs.push(win32_dirname(common).to_string());
        }
    }
    for lib in &paths.libraries {
        dirs.push(win32_join(&[lib, "steamapps"]));
    }
    let mut seen = HashSet::new();
    dirs.retain(|dir| seen.insert(dir.to_lowercase()));
    dirs
}

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    fn is_disposed(&self) -> bool {
        self.disposed.load(AtomicOrdering::SeqCst)
    }

    fn runtime(&self) -> Option<Handle> {
        Handle::try_current()
            .ok()
            .or_else(|| self.state.lock().runtime.clone())
    }

    // PORT-NOTE: a file that could not be read (locked) is tried again on the next call; the TS kept the failure for
    // the whole run.
    async fn ensure_loaded(&self) -> anyhow::Result<()> {
        self.loaded
            .get_or_try_init(|| async { self.store.load().await.map(|_| ()) })
            .await?;
        Ok(())
    }

    fn has_plans(&self) -> bool {
        self.store.read(|file| !file.plans.is_empty())
    }

    fn plan_of(&self, game_id: &str) -> Option<Plan> {
        self.store.read(|file| file.plans.get(game_id).cloned())
    }

    fn steam_game(&self, game_id: &str) -> anyhow::Result<(Game, i64)> {
        let Some(game) = self.library.get_game(game_id) else {
            anyhow::bail!(t_main("mainSteamDlc.notInLibrary", None));
        };
        let app_id = if game.source == SourceId::Steam {
            steam_app_id_of(&game)
        } else {
            None
        };
        match app_id {
            Some(app_id) => Ok((game, app_id)),
            None => anyhow::bail!(t_title("mainSteamDlc.notSteamGame", &game.title)),
        }
    }

    async fn find_acf(&self, game: &Game, app_id: i64, paths: &SteamPaths) -> Option<String> {
        for dir in steamapps_dirs(game, paths) {
            let file = win32_join(&[&dir, &format!("appmanifest_{app_id}.acf")]);
            if self.io.exists(Path::new(&file)).await {
                return Some(file);
            }
        }
        None
    }

    async fn read_acf(&self, path: &str) -> anyhow::Result<Option<AcfDlcState>> {
        let Some(data) = self.io.read_file(Path::new(path)).await? else {
            return Ok(None);
        };
        match read_acf_dlc(&decode_vdf(&data).text) {
            Ok(state) => Ok(Some(state)),
            Err(err) => {
                self.log.warn(format!("{path}: not readable: {err}"));
                Ok(None)
            }
        }
    }

    /// The game's appmanifest and the DLC state it holds, when there is one that can be read.
    async fn acf_of(
        &self,
        game: &Game,
        app_id: i64,
        paths: &SteamPaths,
    ) -> anyhow::Result<Option<AcfDlcState>> {
        match self.find_acf(game, app_id, paths).await {
            Some(path) => self.read_acf(&path).await,
            None => Ok(None),
        }
    }

    /// The game's DLC with names (cached); on a failure the DLC the acf names, and the error.
    async fn dlc_list(&self, app_id: i64, known: &[i64]) -> (Vec<DlcEntry>, Option<String>) {
        let with_known = |mut items: Vec<DlcEntry>| {
            for id in known {
                if !items.iter().any(|entry| entry.dlc.app_id == *id) {
                    items.push(DlcEntry {
                        dlc: SteamcmdDlc {
                            app_id: *id,
                            size_bytes: None,
                            steam_only: false,
                        },
                        name: format!("DLC {id}"),
                    });
                }
            }
            items
        };
        let now = self.now();
        let cached = self
            .state
            .lock()
            .list_cache
            .get(&app_id)
            .filter(|cached| cached.until > now)
            .map(|cached| cached.items.clone());
        if let Some(items) = cached {
            return (with_known(items), None);
        }
        let list = match (self.app_dlc)(app_id).await {
            Ok(list) => list,
            Err(err) => {
                self.log
                    .warn(format!("steam {app_id}: DLC list not read: {err}"));
                return (
                    with_known(Vec::new()),
                    Some(t_main("mainSteamDlc.listUnavailable", None)),
                );
            }
        };
        let mut named = HashMap::new();
        let mut names_ok = true;
        if !list.is_empty() {
            match (self.names)(list.iter().map(|d| d.app_id).collect()).await {
                Ok(names) => named = names,
                Err(err) => {
                    names_ok = false;
                    self.log
                        .warn(format!("steam {app_id}: DLC names not read: {err}"));
                }
            }
        }
        let items: Vec<DlcEntry> = list
            .into_iter()
            .map(|dlc| DlcEntry {
                name: named
                    .remove(&dlc.app_id)
                    .unwrap_or_else(|| format!("DLC {}", dlc.app_id)),
                dlc,
            })
            .collect();
        let keep_ms = if names_ok {
            LIST_CACHE_MS
        } else {
            LIST_RETRY_MS
        };
        let until = self.now() + keep_ms;
        self.state.lock().list_cache.insert(
            app_id,
            ListCache {
                until,
                items: items.clone(),
            },
        );
        (with_known(items), None)
    }

    async fn owned_apps(&self) -> Option<HashSet<i64>> {
        let read = self.owned_apps.as_ref()?;
        let now = self.now();
        if let Some(cached) = self
            .state
            .lock()
            .owned_cache
            .as_ref()
            .filter(|cached| cached.until > now)
        {
            return cached.value.clone();
        }
        let value = read().await;
        let until = self.now() + OWNED_CACHE_MS;
        self.state.lock().owned_cache = Some(OwnedCache {
            until,
            value: value.clone(),
        });
        value
    }

    async fn steam_running(&self) -> anyhow::Result<bool> {
        let running = running_processes(&self.io.run(), &["steam.exe".to_string()]).await?;
        Ok(!running.is_empty())
    }

    async fn steam_downloading(&self, paths: &SteamPaths) -> bool {
        for lib in &paths.libraries {
            let dir = win32_join(&[lib, "steamapps"]);
            for name in self.io.list_dir(Path::new(&dir)).await {
                if !APPMANIFEST_NAME.is_match(&name) {
                    continue;
                }
                let file = win32_join(&[&dir, &name]);
                if let Ok(Some(data)) = self.io.read_file(Path::new(&file)).await {
                    if acf_shows_download(&String::from_utf8_lossy(&data)) {
                        return true;
                    }
                }
            }
        }
        false
    }

    async fn blocked_reason(&self, paths: &SteamPaths) -> Option<String> {
        if (self.game_running)() {
            return Some(game_running_message());
        }
        // A Steam game started outside PlayOut: Steam names it in RunningAppID (0 when none).
        // reg.exe failing is not "no game": Steam is left alone until it can be told.
        let Ok(running) = reg_query(&self.io.run(), STEAM_KEY, "RunningAppID").await else {
            return Some(running_check_failed_message());
        };
        if running.is_some_and(|value| matches!(value.data, RegData::Number(id) if id != 0)) {
            return Some(game_running_message());
        }
        if self.steam_downloading(paths).await {
            return Some(steam_downloading_message());
        }
        None
    }

    // PORT-NOTE: `spawn_detached` never fails (a program that does not start is ignored there), so the TS's "could
    // not start Steam again" line has nothing to report.
    fn start_steam(&self, exe: &str) {
        self.state.lock().closed_steam = None;
        self.io.spawn_detached(exe, &["-silent".to_string()]);
    }

    async fn wait_for_steam_exit(&self, timeout_ms: u64, every_ms: u64) -> bool {
        let polls = timeout_ms.div_ceil(every_ms.max(1)).max(1);
        for _ in 0..polls {
            if self.is_disposed() {
                break;
            }
            self.io.sleep(every_ms).await;
            if !self.steam_running().await.unwrap_or(true) {
                return true;
            }
        }
        false
    }

    /// Steam was asked to close and was slow: start it again once it has closed (it may be syncing or updating).
    fn watch_slow_exit(self: &Arc<Self>, exe: String) {
        self.state.lock().slow_exit = true;
        let inner = self.clone();
        tokio::spawn(async move {
            if inner
                .wait_for_steam_exit(SLOW_EXIT_WATCH_MS, SLOW_EXIT_POLL_MS)
                .await
            {
                inner.log.info("Steam closed late; starting it again");
                inner.start_steam(&exe);
            } else {
                inner
                    .log
                    .warn("Steam did not close after -shutdown; leaving it running");
            }
            inner.state.lock().slow_exit = false;
        });
    }

    /// Write `disabled` as the game's UserConfig.DisabledDLC, closing and starting Steam around it. One at a time.
    async fn apply(
        self: &Arc<Self>,
        game: &Game,
        app_id: i64,
        disabled: &[i64],
    ) -> anyhow::Result<ApplyResult> {
        let _turn = self.apply_turn.lock().await;
        self.apply_now(game, app_id, disabled).await
    }

    async fn apply_now(
        self: &Arc<Self>,
        game: &Game,
        app_id: i64,
        disabled: &[i64],
    ) -> anyhow::Result<ApplyResult> {
        let title = game.title.as_str();
        if self.state.lock().slow_exit {
            return Ok(ApplyResult::failed(t_main(
                "mainSteamDlc.slowRestart",
                None,
            )));
        }
        let paths = (self.steam_paths)().await;
        let Some(root) = paths.root.as_deref().filter(|root| !root.is_empty()) else {
            return Ok(ApplyResult::failed(t_main(
                "mainSteamDlc.steamMissing",
                None,
            )));
        };
        let exe = win32_join(&[root, "steam.exe"]);
        let no_record = || ApplyResult::failed(t_title("mainSteamDlc.noInstallRecord", title));
        let Some(acf_path) = self.find_acf(game, app_id, &paths).await else {
            return Ok(no_record());
        };
        let Some(before) = self.io.read_file(Path::new(&acf_path)).await? else {
            return Ok(no_record());
        };
        let Ok(planned) = write_user_disabled_dlc(&decode_vdf(&before).text, disabled) else {
            return Ok(ApplyResult::failed(t_title(
                "mainSteamDlc.recordUnreadable",
                title,
            )));
        };

        let Ok(running) = self.steam_running().await else {
            return Ok(ApplyResult::failed(t_main(
                "mainSteamDlc.steamRunningUnknown",
                None,
            )));
        };
        if !planned.changed {
            // Already asked for; a Steam that is not running applies it when it starts.
            let state = self.read_acf(&acf_path).await?;
            if !running && state.is_some_and(|s| !same_ids(&s.user_disabled, &s.mounted_disabled)) {
                self.start_steam(&exe);
            }
            return Ok(ApplyResult::done(false));
        }

        if let Some(blocked) = self.blocked_reason(&paths).await {
            return Ok(ApplyResult::failed(blocked));
        }

        if running {
            self.log
                .info(format!("closing Steam to change the DLC of {title}"));
            self.io.spawn_detached(&exe, &["-shutdown".to_string()]);
            self.state.lock().closed_steam = Some(exe.clone());
            if !self
                .wait_for_steam_exit(self.shutdown_timeout_ms, self.poll_ms)
                .await
            {
                self.state.lock().closed_steam = None;
                self.watch_slow_exit(exe);
                // Math.round.
                let seconds = (self.shutdown_timeout_ms + 500) / 1000;
                return Ok(ApplyResult {
                    timed_out: true,
                    ..ApplyResult::failed(t_main(
                        "mainSteamDlc.closeTimeout",
                        Some(&translate_vars! { "seconds" => seconds }),
                    ))
                });
            }
        }

        // Steam writes the file as it exits: the edit is made on what it wrote.
        if let Err(err) = self.write_choice(&acf_path, disabled).await {
            self.log
                .warn(format!("{title}: DLC choice not written: {err}"));
            if running {
                self.start_steam(&exe);
            }
            return Ok(ApplyResult::failed(t_main(
                "mainSteamDlc.notSaved",
                Some(&translate_vars! { "error" => err.to_string() }),
            )));
        }
        let off = if disabled.is_empty() {
            "none".to_string()
        } else {
            joined(disabled, ",")
        };
        self.log
            .info(format!("{title}: DLC turned off: {off}; starting Steam"));
        self.start_steam(&exe);
        Ok(ApplyResult::done(running))
    }

    /// Back the appmanifest up and write `disabled` into it, when that changes it.
    async fn write_choice(&self, acf_path: &str, disabled: &[i64]) -> anyhow::Result<()> {
        let path = Path::new(acf_path);
        let Some(data) = self.io.read_file(path).await? else {
            anyhow::bail!("the install record is gone");
        };
        let decoded = decode_vdf(&data);
        let next = write_user_disabled_dlc(&decoded.text, disabled)?;
        if next.changed {
            let backup = format!("{acf_path}.playout-bak");
            self.io.copy_file(path, Path::new(&backup)).await?;
            write_file_atomic(&*self.io, path, &encode_vdf(&next.text, decoded.bom)).await?;
        }
        Ok(())
    }

    async fn save_plans(&self, mutate: impl FnOnce(&mut Plans)) {
        self.store.mutate(|draft| mutate(&mut draft.plans));
        self.store.flush().await;
    }

    async fn steam_dlc(&self, game_id: &str) -> anyhow::Result<SteamDlcInfo> {
        let (game, app_id) = self.steam_game(game_id)?;
        self.ensure_loaded().await?;
        let paths = (self.steam_paths)().await;
        let acf = self.acf_of(&game, app_id, &paths).await?;
        let known = known_ids(acf.as_ref());
        let ((mut items, error), owned) =
            tokio::join!(self.dlc_list(app_id, &known), self.owned_apps());
        items.sort_by(compare_entries);
        let mut dlc: Vec<SteamDlcItem> = Vec::new();
        let mut not_owned_count = 0;
        for DlcEntry { dlc: d, name } in items {
            let has = |list: fn(&AcfDlcState) -> &Vec<i64>| {
                acf.as_ref()
                    .is_some_and(|acf| list(acf).contains(&d.app_id))
            };
            let installed = has(|acf| &acf.installed_dlc);
            let owned = if installed {
                Some(true)
            } else {
                owned.as_ref().map(|owned| owned.contains(&d.app_id))
            };
            if owned == Some(false) {
                not_owned_count += 1;
                continue;
            }
            let user_off = has(|acf| &acf.user_disabled);
            let mounted_off = has(|acf| &acf.mounted_disabled);
            dlc.push(SteamDlcItem {
                app_id: d.app_id,
                name,
                size_bytes: d.size_bytes,
                owned,
                enabled: !user_off,
                installed,
                pending: user_off != mounted_off,
                steam_only: d.steam_only,
            });
        }
        let steam_running = self.steam_running().await.unwrap_or(false);
        let blocked = match &paths.root {
            Some(root) if !root.is_empty() => self.blocked_reason(&paths).await,
            _ => None,
        };
        Ok(SteamDlcInfo {
            game_id: game_id.to_string(),
            app_id,
            installed: acf.is_some(),
            dlc,
            not_owned_count,
            steam_running,
            blocked,
            planned_disabled: self.plan_of(game_id).map(|plan| plan.disabled),
            error,
        })
    }

    async fn set_steam_dlc(
        self: &Arc<Self>,
        game_id: &str,
        disabled: &[i64],
    ) -> anyhow::Result<SteamDlcResult> {
        let (game, app_id) = self.steam_game(game_id)?;
        self.ensure_loaded().await?;
        let acf = if game.installed {
            let paths = (self.steam_paths)().await;
            self.acf_of(&game, app_id, &paths).await?
        } else {
            None
        };
        let known = known_ids(acf.as_ref());
        let (items, error) = self.dlc_list(app_id, &known).await;
        // `items` holds every known id too.
        let unknown = sorted_unique(
            disabled
                .iter()
                .copied()
                .filter(|id| !items.iter().any(|entry| entry.dlc.app_id == *id)),
        );
        if !unknown.is_empty() {
            return Ok(failed(t_main(
                "mainSteamDlc.notDlc",
                Some(&translate_vars! {
                    "title" => &game.title,
                    "ids" => joined(&unknown, ", "),
                }),
            )));
        }
        // Opt-in content, DLC the game manages and DLC hidden as not owned stay as Steam has them.
        let switchable = switchable_ids(&items, acf.as_ref(), self.owned_apps().await.as_ref());
        let wanted = sorted_unique(
            disabled
                .iter()
                .copied()
                .filter(|id| switchable.contains(id)),
        );

        let Some(acf) = acf else {
            if game.installed {
                return Ok(failed(t_title(
                    "mainSteamDlc.noInstallRecordHere",
                    &game.title,
                )));
            }
            if wanted.is_empty() {
                // Every DLC on: Steam's default, nothing to apply after the install (an older plan goes).
                if self.plan_of(game_id).is_some() {
                    self.save_plans(|plans| {
                        plans.shift_remove(game_id);
                    })
                    .await;
                }
                return Ok(planned());
            }
            let plan = Plan {
                app_id,
                disabled: wanted,
                created_at: iso_string(self.now()),
                installed_at: None,
                identity: next_plan_identity(),
            };
            self.save_plans(|plans| {
                plans.insert(game_id.to_string(), plan);
            })
            .await;
            self.log.info(format!(
                "{}: DLC choice saved for when its install finishes",
                game.title
            ));
            return Ok(planned());
        };

        // Without Steam's list, which DLC are opt-in or game-managed is unknown: nothing is changed.
        if error.is_some() {
            return Ok(failed(dlc_list_failed_message()));
        }
        let final_ids = final_disabled(&wanted, &switchable, Some(&acf));
        let result = self.apply(&game, app_id, &final_ids).await?.result;
        // The user's own change starts a waiting plan's count of slow Steam closes afresh.
        self.state.lock().shutdown_timeouts.remove(game_id);
        if let Some(plan) = self.plan_of(game_id) {
            // The user's latest choice replaces a plan still waiting: dropped once applied, else applied in its place.
            let ok = result.ok;
            self.save_plans(|plans| {
                if ok {
                    plans.shift_remove(game_id);
                } else {
                    plans.insert(
                        game_id.to_string(),
                        Plan {
                            disabled: final_ids,
                            identity: next_plan_identity(),
                            ..plan
                        },
                    );
                }
            })
            .await;
        }
        Ok(result)
    }

    async fn apply_plan(self: &Arc<Self>, game: &Game, plan: &Plan) -> anyhow::Result<PlanOutcome> {
        let paths = (self.steam_paths)().await;
        let Some(acf) = self.acf_of(game, plan.app_id, &paths).await? else {
            return Ok(PlanOutcome::Retry(t_main("mainSteamDlc.noRecordYet", None)));
        };
        let known = known_ids(Some(&acf));
        let (items, error) = self.dlc_list(plan.app_id, &known).await;
        // A partial list would apply part of the choice and drop the rest: wait for Steam's list.
        if let Some(error) = error {
            return Ok(PlanOutcome::Retry(error));
        }
        let switchable = switchable_ids(&items, Some(&acf), self.owned_apps().await.as_ref());
        let final_ids = final_disabled(&plan.disabled, &switchable, Some(&acf));
        if same_ids(&final_ids, &acf.user_disabled) {
            return Ok(PlanOutcome::Done);
        }
        let applied = self.apply(game, plan.app_id, &final_ids).await?;
        if applied.result.ok {
            self.state.lock().shutdown_timeouts.remove(&game.id);
            return Ok(PlanOutcome::Done);
        }
        if applied.timed_out {
            let count = {
                let mut state = self.state.lock();
                let count = state.shutdown_timeouts.entry(game.id.clone()).or_insert(0);
                *count += 1;
                *count
            };
            if count >= MAX_PLAN_SHUTDOWN_TIMEOUTS {
                return Ok(PlanOutcome::GiveUp(t_main(
                    "mainSteamDlc.planTimeouts",
                    None,
                )));
            }
        }
        Ok(PlanOutcome::Retry(applied.result.error.unwrap_or_else(
            || t_main("mainSteamDlc.notApplied", None),
        )))
    }

    /// Drop `plan`; a newer choice made meanwhile is kept.
    async fn drop_if_same(&self, game_id: &str, plan: &Plan) {
        self.save_plans(|plans| {
            if plans
                .get(game_id)
                .is_some_and(|p| p.identity == plan.identity)
            {
                plans.shift_remove(game_id);
            }
        })
        .await;
    }

    async fn process_plans_once(self: &Arc<Self>) -> anyhow::Result<()> {
        self.ensure_loaded().await?;
        let mut retry = false;
        let mut waiting = false;
        for (game_id, mut plan) in self.store.get().plans {
            if self.is_disposed() {
                return Ok(());
            }
            let Some(game) = self
                .library
                .get_game(&game_id)
                .filter(|game| game.source == SourceId::Steam)
            else {
                self.log
                    .info(format!("{game_id}: DLC plan dropped (the game is gone)"));
                self.drop_if_same(&game_id, &plan).await;
                continue;
            };
            if !game.installed {
                // None (an unreadable date) is never too old.
                let age = date_parse_ms(&plan.created_at).map(|at| self.now() - at);
                let older_than = |ms: i64| age.is_some_and(|age| age > ms);
                // The install it was made for was cancelled or left the queue: a later install (from Steam itself,
                // say) must not close Steam to apply a choice made for that one.
                let installing = self
                    .install_active
                    .as_ref()
                    .is_none_or(|active| active().contains(&game_id));
                if older_than(PLAN_INSTALL_MAX_MS)
                    || (!installing && older_than(PLAN_INSTALL_GRACE_MS))
                {
                    let why = if installing {
                        "never installed"
                    } else {
                        "its install was stopped"
                    };
                    self.log
                        .info(format!("{}: DLC plan dropped ({why})", game.title));
                    self.drop_if_same(&game_id, &plan).await;
                    continue;
                }
                waiting = true;
                continue;
            }
            if plan.installed_at.as_deref().is_none_or(str::is_empty) {
                let installed_at = iso_string(self.now());
                self.save_plans(|plans| {
                    if let Some(stored) = plans
                        .get_mut(&game_id)
                        .filter(|stored| stored.identity == plan.identity)
                    {
                        stored.installed_at = Some(installed_at.clone());
                        plan.installed_at = Some(installed_at);
                    }
                })
                .await;
            }
            let outcome = self
                .apply_plan(&game, &plan)
                .await
                .unwrap_or_else(|err| PlanOutcome::Retry(err.to_string()));
            let (give_up, error) = match outcome {
                PlanOutcome::Done => {
                    if self.plan_of(&game_id).map(|p| p.identity) != Some(plan.identity) {
                        continue;
                    }
                    self.drop_if_same(&game_id, &plan).await;
                    self.log.info(format!("{}: DLC plan applied", game.title));
                    self.events
                        .emit(PlayOutEvent::SteamDlcApplied(SteamDlcAppliedPayload {
                            game_id,
                            title: game.title,
                            ok: true,
                            error: None,
                        }));
                    continue;
                }
                PlanOutcome::Retry(error) => (false, error),
                PlanOutcome::GiveUp(error) => (true, error),
            };
            let waited = plan
                .installed_at
                .as_deref()
                .and_then(date_parse_ms)
                .map_or(0, |at| self.now() - at);
            if give_up || waited > PLAN_APPLY_MAX_MS {
                self.log
                    .warn(format!("{}: DLC plan given up: {error}", game.title));
                self.state.lock().shutdown_timeouts.remove(&game_id);
                self.drop_if_same(&game_id, &plan).await;
                self.events
                    .emit(PlayOutEvent::SteamDlcApplied(SteamDlcAppliedPayload {
                        game_id,
                        title: game.title,
                        ok: false,
                        error: Some(error),
                    }));
                continue;
            }
            self.log
                .info(format!("{}: DLC plan waits: {error}", game.title));
            retry = true;
        }
        if retry {
            self.schedule(self.retry_ms);
        } else if waiting {
            self.schedule(PLAN_WAIT_CHECK_MS);
        }
        Ok(())
    }

    /// Look at the plans now, in a task of its own; asked again while it runs, it looks once more when done. None
    /// without a runtime to run it on.
    fn process_plans(self: &Arc<Self>) -> Option<Shared<BoxFuture<'static, ()>>> {
        let runtime = self.runtime()?;
        let mut state = self.state.lock();
        if let Some(processing) = state.processing.clone() {
            state.process_again = true;
            return Some(processing);
        }
        let inner = self.clone();
        // The task's end takes the state lock, so it cannot clear `processing` before it is set below.
        let task = runtime.spawn(async move {
            loop {
                inner.state.lock().process_again = false;
                let result = crate::main_process::caught(inner.process_plans_once()).await;
                if let Err(err) = &result {
                    inner.log.warn(format!("DLC plans: {err}"));
                }
                let mut state = inner.state.lock();
                if result.is_err() || !state.process_again || inner.is_disposed() {
                    state.processing = None;
                    return;
                }
            }
        });
        let processing = task.map(|_| ()).boxed().shared();
        state.processing = Some(processing.clone());
        Some(processing)
    }

    fn schedule(self: &Arc<Self>, ms: u64) {
        if self.is_disposed() {
            return;
        }
        let Some(runtime) = self.runtime() else {
            return;
        };
        let mut state = self.state.lock();
        if let Some((_, task)) = state.timer.take() {
            task.abort();
        }
        state.timer_count += 1;
        let number = state.timer_count;
        let weak = Arc::downgrade(self);
        let task = runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            {
                let mut state = inner.state.lock();
                if state.timer.as_ref().map(|(current, _)| *current) != Some(number) {
                    return;
                }
                state.timer = None;
            }
            // No await from here on: the look runs in its own task, which a later schedule() does not stop.
            let _ = inner.process_plans();
        });
        state.timer = Some((number, task.abort_handle()));
    }
}
