//! Port of `src/main/recomp/service.test.ts`: the harness here, the tests in the submodules (one per `describe`, or
//! a few small ones together).
//!
//! PORT-NOTE: `toMatchObject` is `assert_matches` (a JSON pattern against what the value serializes to, so the wire
//! names are checked too). The fake child is a `ChildProcess` whose exit the test reports with `emit_exit`; a spawn
//! answers at once, and an exit reported before the service listens for it is remembered, so `started` only waits
//! for the program to have been spawned.

use std::fmt::Debug;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::Utc;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::recomp::{
    GameFileAccepts, GameFileHow, GameFileNeed, GameFileNeedKind, InstalledRecomp,
    InstalledRecompVerified, RecompCatalogFetchedAt, RecompEntry, RecompImageOffer,
    RecompLaunchResult, RecompProgress, RecompProgressPhase, RecompRow, RecompSource, RecompTitle,
    RECOMP_SAVES_FOLDER, STARTS_BEFORE_IMAGE_ASK,
};
use playout_shared::types::{Game, GameRecompInfo, LaunchResult, PlayOutEvent};
use serde::Serialize;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::watch;

use super::assets::ReleaseAsset;
use super::catalog::RecompCatalog;
use super::install::{safe_recomp_folder, InstallDeps, RecompFolderRef};
use super::releases::GhRelease;
use super::service::{
    create_recomp_service, iso, stub_entry, ChooseFileOptions, RecompDialogs, RecompLibrary,
    RecompService, RecompServiceDeps, RecompSpawnOptions,
};
use super::state::default_cloud_state;
use super::titles::title_key_of;
use crate::events::EventBus;
use crate::launcher::types::{
    ChildProcess, LaunchOptions, LauncherService, RunningGame, TrackOptions,
};
use crate::logger::Logger;
use crate::util::paths::KnownFolders;

mod adopted;
mod catalog_installs;
mod executables;
mod fixes;
mod images;
mod launch;
mod library_cards;
mod test_run;
mod unpacked_folder;
mod versions;

pub(super) const GAME_NAME: &str = "The Legend of Zelda: Majora's Mask";
pub(super) const ZELDA: &str = "github:zelda64/zelda64recomp";
pub(super) const OTHER: &str = "github:someone/mmport";
pub(super) const SETUP: &str = "github:setupmaker/setupgame";
/// The harness's library game.
pub(super) const GAME_ID: &str = "rom:n64:mm";
pub(super) const ZELDA_EXE: &str = "Zelda64Recompiled.exe";

pub(super) fn key() -> String {
    title_key_of("n64", GAME_NAME)
}

// ---------------------------------------------------------------------------------------------------------------
// Small helpers (also used by service_add_tests.rs)
// ---------------------------------------------------------------------------------------------------------------

/// A path as text.
pub(super) fn s(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

pub(super) fn mkdir(path: impl AsRef<Path>) {
    std::fs::create_dir_all(path).expect("mkdir");
}

/// Write a file (its folder made first).
pub(super) fn write(path: impl AsRef<Path>, text: &str) {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        mkdir(parent);
    }
    std::fs::write(path, text).expect("write");
}

pub(super) fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).expect("read")
}

pub(super) fn exists(path: impl AsRef<Path>) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// `fs.cp(from, to, { recursive: true })`.
pub(super) fn copy_dir(from: &Path, to: &Path) {
    mkdir(to);
    for item in std::fs::read_dir(from).expect("read_dir") {
        let item = item.expect("a folder entry");
        let dest = to.join(item.file_name());
        if item.file_type().expect("a file type").is_dir() {
            copy_dir(&item.path(), &dest);
        } else {
            std::fs::copy(item.path(), dest).expect("copy");
        }
    }
}

pub(super) async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// The message of a call that must fail (`rejects.toThrow`).
#[track_caller]
pub(super) fn err_of<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("the call was expected to fail"),
        Err(err) => err.to_string(),
    }
}

#[track_caller]
pub(super) fn assert_contains(text: &str, part: &str) {
    assert!(text.contains(part), "{text:?} does not contain {part:?}");
}

/// Why `actual` does not match `expected` (jest's toMatchObject): every key of an expected object must match, arrays
/// match item by item (same length), and null matches an absent key (an absent Option is not serialized).
fn mismatch(actual: Option<&Value>, expected: &Value, at: &str) -> Option<String> {
    let differs = || Some(format!("{at}: expected {expected}, got {actual:?}"));
    match (actual, expected) {
        (None | Some(Value::Null), Value::Null) => None,
        (Some(Value::Object(actual)), Value::Object(expected)) => expected
            .iter()
            .find_map(|(key, want)| mismatch(actual.get(key), want, &format!("{at}.{key}"))),
        (Some(Value::Array(actual)), Value::Array(expected)) => {
            if actual.len() != expected.len() {
                return differs();
            }
            actual
                .iter()
                .zip(expected)
                .enumerate()
                .find_map(|(i, (got, want))| mismatch(Some(got), want, &format!("{at}[{i}]")))
        }
        (Some(Value::Number(a)), Value::Number(b)) if a.as_f64() == b.as_f64() => None,
        (Some(a), b) if a == b => None,
        _ => differs(),
    }
}

/// jest's `toMatchObject`.
#[track_caller]
pub(super) fn assert_matches(actual: &impl Serialize, expected: Value) {
    let actual = serde_json::to_value(actual).expect("a value that serializes");
    if let Some(why) = mismatch(Some(&actual), &expected, "$") {
        panic!("{why}\nin {actual:#}");
    }
}

pub(super) fn matches(actual: &impl Serialize, expected: Value) -> bool {
    let actual = serde_json::to_value(actual).expect("a value that serializes");
    mismatch(Some(&actual), &expected, "$").is_none()
}

/// The longest a wait for something the service does may take: a wait whose condition holds returns at once, so the
/// bound costs a passing test nothing.
const WAIT_MS: u64 = 15_000;

/// Wait until `check` answers true (what the service does in the background), for at most WAIT_MS.
pub(super) async fn until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let end = tokio::time::Instant::now() + Duration::from_millis(WAIT_MS);
    while !check().await {
        assert!(tokio::time::Instant::now() < end, "waited for: {what}");
        sleep_ms(5).await;
    }
}

/// Wait until `value` answers `expected`; a wait that fails reports the last value.
pub(super) async fn until_eq<T, F, Fut>(expected: T, mut value: F)
where
    T: PartialEq + Debug,
    F: FnMut() -> Fut,
    Fut: Future<Output = T>,
{
    let end = tokio::time::Instant::now() + Duration::from_millis(WAIT_MS);
    loop {
        let got = value().await;
        if got == expected {
            return;
        }
        if tokio::time::Instant::now() >= end {
            assert_eq!(got, expected, "after waiting");
        }
        sleep_ms(5).await;
    }
}

/// A promise a test settles: `wait` returns while it is open.
#[derive(Clone)]
pub(super) struct Gate(Arc<watch::Sender<bool>>);

impl Gate {
    pub(super) fn new(open: bool) -> Self {
        Gate(Arc::new(watch::channel(open).0))
    }
    pub(super) fn open(&self) {
        self.0.send_replace(true);
    }
    pub(super) fn close(&self) {
        self.0.send_replace(false);
    }
    pub(super) async fn wait(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|open| *open).await;
    }
}

/// `{ ok: true }`.
pub(super) fn started_ok() -> RecompLaunchResult {
    RecompLaunchResult::Ok { warning: None }
}

// ---------------------------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------------------------

pub(super) fn entry(id: &str) -> RecompEntry {
    RecompEntry {
        game: GAME_NAME.to_string(),
        system_id: "n64".to_string(),
        console: "Nintendo 64".to_string(),
        asset_pattern: Some("*Windows*.zip".to_string()),
        sources: vec![RecompSource::DecompBuddy],
        ..stub_entry(id, None)
    }
}

pub(super) fn fetched_at(decomp_buddy: Option<&str>) -> RecompCatalogFetchedAt {
    RecompCatalogFetchedAt {
        decomp_buddy: decomp_buddy.map(str::to_string),
        recomplauncher: None,
    }
}

pub(super) fn catalog_fixture() -> RecompCatalog {
    let zelda = RecompEntry {
        name: "Zelda 64: Recompiled".to_string(),
        recommended: true,
        exe: Some(ZELDA_EXE.to_string()),
        needs: vec![GameFileNeed {
            id: "game".to_string(),
            label: "Your Majora’s Mask ROM".to_string(),
            description: String::new(),
            kind: GameFileNeedKind::Game,
            how: GameFileHow::Flag,
            accepts: GameFileAccepts::File,
            formats: vec![".z64".to_string()],
            folder: None,
            file_name: None,
            into_folder: None,
            flag: Some("--rom".to_string()),
            env: None,
            optional: false,
            hashes: Vec::new(),
            region: None,
            serial: None,
        }],
        ..entry(ZELDA)
    };
    let other = RecompEntry {
        name: "MM Port".to_string(),
        ..entry(OTHER)
    };
    let setup = RecompEntry {
        name: "Setup Game".to_string(),
        game: "Setup Game".to_string(),
        system_id: "pc".to_string(),
        installer: true,
        asset_pattern: Some("*setup*.msi".to_string()),
        ..entry(SETUP)
    };
    let title = |key: String, game: &str, system: &str, console: &str, entries: &[&str]| {
        (
            key.clone(),
            RecompTitle {
                key,
                game: game.to_string(),
                system_id: system.to_string(),
                console: console.to_string(),
                aliases: None,
                entries: entries.iter().map(|e| e.to_string()).collect(),
            },
        )
    };
    RecompCatalog {
        entries: [zelda, other, setup]
            .into_iter()
            .map(|e| (e.id.clone(), e))
            .collect(),
        titles: IndexMap::from([
            title(key(), GAME_NAME, "n64", "Nintendo 64", &[ZELDA, OTHER]),
            title(
                title_key_of("pc", "Setup Game"),
                "Setup Game",
                "pc",
                "PC",
                &[SETUP],
            ),
        ]),
        by_repo: IndexMap::new(),
        by_rl: None,
        fetched_at: fetched_at(Some("2026-11-01T00:00:00.000Z")),
        offline: vec!["recomplauncher".to_string()],
    }
}

/// `loadCatalog: async () => catalog()`.
pub(super) fn catalog_fn(
    catalog: impl Fn() -> RecompCatalog + Send + Sync + 'static,
) -> super::service::LoadCatalogFn {
    Arc::new(move |_| {
        let catalog = catalog();
        async move { Ok(catalog) }.boxed()
    })
}

pub(super) fn release_of(tag: &str, date: &str, asset: &str) -> GhRelease {
    GhRelease {
        tag_name: tag.to_string(),
        name: Some(tag.to_string()),
        published_at: Some(date.to_string()),
        prerelease: false,
        draft: false,
        body: Some(format!("Notes for {tag}")),
        html_url: format!("https://github.com/zelda64/zelda64recomp/releases/tag/{tag}"),
        assets: vec![ReleaseAsset {
            name: asset.to_string(),
            size: 1000,
            browser_download_url: format!("https://github.com/x/{asset}"),
            digest: None,
        }],
    }
}

pub(super) fn release(tag: &str, date: &str) -> GhRelease {
    release_of(tag, date, "Zelda64Recompiled-Windows.zip")
}

/// The harness's releases unless a test gives its own.
pub(super) fn two_releases() -> Vec<GhRelease> {
    vec![
        release("v2.0.0", "2026-10-01T00:00:00Z"),
        release("v1.0.0", "2026-01-01T00:00:00Z"),
    ]
}

/// A library game; `over` replaces fields by their JSON names (null: absent).
pub(super) fn make_game(over: Value) -> Game {
    let mut game = json!({
        "id": GAME_ID,
        "source": "rom",
        "externalId": "mm",
        "platformId": "n64",
        "title": GAME_NAME,
        "sortTitle": "legend of zelda",
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Value::Object(game), Value::Object(over)) = (&mut game, over) {
        for (key, value) in over {
            if value.is_null() {
                game.remove(&key);
            } else {
                game.insert(key, value);
            }
        }
    }
    serde_json::from_value(game).expect("a valid game")
}

/// An installed record as a manifest holds it.
pub(super) fn installed_record(id: &str, dir: impl AsRef<Path>, tag: &str) -> InstalledRecomp {
    InstalledRecomp {
        id: id.to_string(),
        dir: s(dir),
        tag: tag.to_string(),
        published_at: None,
        asset: "Zelda64Recompiled-Windows.zip".to_string(),
        download_bytes: 1,
        disk_bytes: Some(1),
        sha256: String::new(),
        verified: InstalledRecompVerified::Github,
        exe: Some(ZELDA_EXE.to_string()),
        exe_chosen: None,
        auto_exe: None,
        exe_identified: None,
        image_ask_after: None,
        installed_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        release_files: vec![ZELDA_EXE.to_lowercase()],
        auto_update: false,
        game_files: IndexMap::new(),
        save_paths: Vec::new(),
        save_source: None,
        save_suggestions: None,
        save_copy_folder: None,
        old_copy_adopted: None,
        cloud: default_cloud_state(),
        prev_tag: None,
        pinned_tag: None,
        imported: None,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------------------------------------------

/// A library in memory. A test changes its games as the real library would.
#[derive(Default)]
pub(super) struct FakeLibrary {
    pub games: Mutex<IndexMap<String, Game>>,
}

impl FakeLibrary {
    pub(super) fn new(games: impl IntoIterator<Item = Game>) -> Arc<Self> {
        Arc::new(FakeLibrary {
            games: Mutex::new(games.into_iter().map(|g| (g.id.clone(), g)).collect()),
        })
    }
    #[track_caller]
    pub(super) fn game(&self, id: &str) -> Game {
        self.games.lock().get(id).cloned().expect("a library game")
    }
    pub(super) fn has(&self, id: &str) -> bool {
        self.games.lock().contains_key(id)
    }
    pub(super) fn set(&self, game: Game) {
        self.games.lock().insert(game.id.clone(), game);
    }
    pub(super) fn edit(&self, id: &str, change: impl FnOnce(&mut Game)) {
        change(self.games.lock().get_mut(id).expect("a library game"));
    }
    /// `game.metadata.recomp`.
    pub(super) fn recomp(&self, id: &str) -> Option<GameRecompInfo> {
        self.game(id).metadata.recomp
    }
}

impl RecompLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.games.lock().values().cloned().collect()
    }
    fn get_game(&self, id: &str) -> Option<Game> {
        self.games.lock().get(id).cloned()
    }
    fn apply_recomp_info(&self, id: &str, info: GameRecompInfo) {
        if let Some(game) = self.games.lock().get_mut(id) {
            game.metadata.recomp = Some(info);
        }
    }
    fn clear_recomp_info(&self, id: &str) -> bool {
        self.games
            .lock()
            .get_mut(id)
            .is_some_and(|g| g.metadata.recomp.take().is_some())
    }
}

type OnTrack = Box<dyn Fn(&Game, &ChildProcess) + Send + Sync>;
type Running = Box<dyn Fn() -> Option<RunningGame> + Send + Sync>;

/// `{ track, running }` of the launcher.
pub(super) struct FakeLauncher {
    pub on_track: OnTrack,
    pub running: Running,
}

impl FakeLauncher {
    /// Tracks nothing and never runs a game.
    pub(super) fn idle() -> Arc<Self> {
        Arc::new(FakeLauncher {
            on_track: Box::new(|_, _| {}),
            running: Box::new(|| None),
        })
    }
}

#[async_trait]
impl LauncherService for FakeLauncher {
    async fn launch(&self, _game: &Game, _options: Option<LaunchOptions>) -> LaunchResult {
        unreachable!("the recompilation service never launches through the launcher")
    }
    fn running(&self) -> Option<RunningGame> {
        (self.running)()
    }
    fn track(&self, game: &Game, child: ChildProcess, _options: Option<TrackOptions>) {
        (self.on_track)(game, &child);
    }
    async fn stop(&self, _game_id: &str) -> bool {
        unreachable!("the recompilation service never stops a game")
    }
    fn dispose(&self) {}
}

/// File pickers answering `file` (None: cancelled); the folder picker is always cancelled.
#[derive(Default)]
pub(super) struct FakeDialogs {
    pub file: Mutex<Option<PathBuf>>,
    pub asked: Mutex<Vec<ChooseFileOptions>>,
}

#[async_trait]
impl RecompDialogs for FakeDialogs {
    async fn choose_file(&self, options: ChooseFileOptions) -> Option<PathBuf> {
        self.asked.lock().push(options);
        self.file.lock().clone()
    }
    async fn choose_folder(&self, _title: &str) -> Option<PathBuf> {
        None
    }
}

/// An event bus whose every event is kept in `events`.
pub(super) fn recording_bus(events: &Arc<Mutex<Vec<PlayOutEvent>>>) -> Arc<EventBus> {
    let bus = EventBus::default();
    let events = events.clone();
    // The listener stays for the bus's life (dropping the unsubscriber does not remove it).
    drop(bus.on_any(Arc::new(move |event: &PlayOutEvent| {
        events.lock().push(event.clone())
    })));
    Arc::new(bus)
}

// ---------------------------------------------------------------------------------------------------------------
// The harness
// ---------------------------------------------------------------------------------------------------------------

/// One test's temp folder, the Emulation folder its services use (a test may move it, as Settings › Library would)
/// and the services to dispose at the end.
pub(super) struct Env {
    tmp: TempDir,
    pub emu: Arc<Mutex<PathBuf>>,
    services: Mutex<Vec<Arc<RecompService>>>,
}

impl Env {
    pub(super) fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("playout-recomp-service-")
            .tempdir()
            .expect("a temp folder");
        let emu = tmp.path().join("Emulation");
        mkdir(&emu);
        Env {
            tmp,
            emu: Arc::new(Mutex::new(emu)),
            services: Mutex::default(),
        }
    }
    pub(super) fn tmp(&self) -> &Path {
        self.tmp.path()
    }
    pub(super) fn emu(&self) -> PathBuf {
        self.emu.lock().clone()
    }
    pub(super) fn root(&self) -> PathBuf {
        self.tmp().join("Recompilations")
    }
    /// Where the service keeps the copy of Zelda's saves in an Emulation folder.
    pub(super) fn zelda_copy_in(&self, dir: &Path) -> PathBuf {
        dir.join(RECOMP_SAVES_FOLDER)
            .join(safe_recomp_folder(RecompFolderRef {
                id: ZELDA,
                name: "Zelda 64: Recompiled",
            }))
    }
    pub(super) fn zelda_copy(&self) -> PathBuf {
        self.zelda_copy_in(&self.emu())
    }
    pub(super) fn dispose_all(&self) {
        for service in self.services.lock().iter() {
            service.dispose();
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.dispose_all();
    }
}

#[derive(Clone)]
pub(super) struct Spawned {
    pub file: String,
    pub args: Vec<String>,
    pub options: RecompSpawnOptions,
    pub child: ChildProcess,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Install {
    pub id: String,
    pub tag: String,
    pub previous: Option<InstalledRecomp>,
}

/// What the fakes of a harness record (a test's own fakes record into the same lists).
#[derive(Clone)]
pub(super) struct Recorded {
    pub library: Arc<FakeLibrary>,
    pub events: Arc<Mutex<Vec<PlayOutEvent>>>,
    pub spawned: Arc<Mutex<Vec<Spawned>>>,
    pub tracked: Arc<Mutex<Vec<(Game, ChildProcess)>>>,
    pub installs: Arc<Mutex<Vec<Install>>>,
    pub uninstalls: Arc<Mutex<Vec<String>>>,
}

type Over = Box<dyn FnOnce(&mut RecompServiceDeps, &Recorded)>;

#[derive(Default)]
pub(super) struct Opts {
    /// Fields of the library game, by their JSON names (null: absent).
    pub game: Option<Value>,
    pub releases: Option<Arc<Mutex<Vec<GhRelease>>>>,
    pub over: Option<Over>,
    /// Awaited by the fake install before it does anything (to change settings mid-install).
    pub install_gate: Option<Gate>,
    /// More programs a release ships next to Zelda64Recompiled.exe (relative paths), by tag.
    pub shipped: Option<fn(&str) -> Vec<&'static str>>,
}

pub(super) fn over(f: impl FnOnce(&mut RecompServiceDeps, &Recorded) + 'static) -> Opts {
    Opts {
        over: Some(Box::new(f)),
        ..Opts::default()
    }
}

pub(super) fn with_game(game: Value) -> Opts {
    Opts {
        game: Some(game),
        ..Opts::default()
    }
}

pub(super) fn with_releases(releases: Vec<GhRelease>) -> Option<Arc<Mutex<Vec<GhRelease>>>> {
    Some(Arc::new(Mutex::new(releases)))
}

pub(super) struct Harness {
    pub service: Arc<RecompService>,
    pub root: PathBuf,
    pub game_id: String,
    pub rec: Recorded,
    pub folders: KnownFolders,
    pub rom: PathBuf,
}

/// The fake install: what the real one leaves on disk and answers.
async fn fake_install(
    e: RecompEntry,
    r: GhRelease,
    previous: Option<InstalledRecomp>,
    d: InstallDeps,
    gate: Option<Gate>,
    shipped: Vec<&'static str>,
) -> anyhow::Result<InstalledRecomp> {
    if let Some(gate) = gate {
        gate.wait().await;
    }
    // `e.name.replace(/[^\w ]+/g, '')`
    let folder: String = e
        .name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ' '))
        .collect();
    let dir = match &previous {
        Some(previous) => PathBuf::from(&previous.dir),
        None => d.root.join(folder),
    };
    let asset = r.assets[0].name.clone();
    let exe = if e.installer {
        asset.clone()
    } else {
        ZELDA_EXE.to_string()
    };
    write(dir.join(&exe), "MZ");
    let extra = if e.installer { Vec::new() } else { shipped };
    for f in &extra {
        write(dir.join(f), "MZ");
    }
    (d.on_progress)(RecompProgress {
        id: e.id.clone(),
        phase: RecompProgressPhase::Done,
        progress: Some(1.0),
        bytes: Some(1000),
        total: Some(1000),
        message: None,
        warning: None,
    });
    let at = iso(Utc::now());
    let release_files = std::iter::once(exe.as_str())
        .chain(extra)
        .map(|f| f.replace('\\', "/").to_lowercase())
        .collect();
    let old = previous.as_ref();
    Ok(InstalledRecomp {
        asset,
        download_bytes: 1000,
        disk_bytes: Some(2000),
        sha256: "ab".repeat(32),
        verified: InstalledRecompVerified::Unverified,
        exe: Some(exe),
        installed_at: old.map_or_else(|| at.clone(), |p| p.installed_at.clone()),
        updated_at: at,
        release_files,
        auto_update: old.is_some_and(|p| p.auto_update),
        game_files: old.map(|p| p.game_files.clone()).unwrap_or_default(),
        save_paths: old.map(|p| p.save_paths.clone()).unwrap_or_default(),
        save_source: old.and_then(|p| p.save_source),
        cloud: old.map_or_else(default_cloud_state, |p| p.cloud.clone()),
        prev_tag: old.map(|p| p.tag.clone()),
        ..installed_record(&e.id, dir, &r.tag_name)
    })
}

/// A service on fakes in `env`'s temp folder.
pub(super) fn harness(env: &Env, opts: Opts) -> Harness {
    let tmp = env.tmp().to_path_buf();
    let root = env.root();
    let profile = tmp.join("profile");
    let folders = KnownFolders {
        user_profile: profile.clone(),
        app_data: profile.join("AppData").join("Roaming"),
        local_app_data: profile.join("AppData").join("Local"),
        program_data: tmp.join("ProgramData"),
        program_files: tmp.join("Program Files"),
        program_files_x86: tmp.join("Program Files (x86)"),
        public_dir: tmp.join("Public"),
        system_drive: "C:".to_string(),
    };
    mkdir(&folders.app_data);
    mkdir(&folders.local_app_data);
    let rom = tmp.join("roms").join("mm.z64");
    write(&rom, "rom data");
    let mut fields = json!({ "romPath": s(&rom) });
    if let (Value::Object(fields), Some(Value::Object(game))) = (&mut fields, opts.game) {
        fields.extend(game);
    }
    let game = make_game(fields);
    let game_id = game.id.clone();
    let rec = Recorded {
        library: FakeLibrary::new([game]),
        events: Arc::default(),
        spawned: Arc::default(),
        tracked: Arc::default(),
        installs: Arc::default(),
        uninstalls: Arc::default(),
    };
    let releases = opts
        .releases
        .unwrap_or_else(|| Arc::new(Mutex::new(two_releases())));
    let mut deps = RecompServiceDeps {
        user_data: tmp.join("userData"),
        exe_dir: tmp.clone(),
        library: rec.library.clone(),
        launcher: Arc::new(FakeLauncher {
            on_track: {
                let tracked = rec.tracked.clone();
                Box::new(move |game, child| tracked.lock().push((game.clone(), child.clone())))
            },
            running: Box::new(|| None),
        }),
        events: recording_bus(&rec.events),
        dialog: Arc::new(FakeDialogs::default()),
        open_path: Arc::new(|_: &Path| async { Ok(()) }.boxed()),
        after_played: None,
        original_image: None,
        recomp_games: None,
        cloud: None,
        trash: None,
        clipboard_text: None,
        log: Logger::silent(),
        processes: None,
        documents: Some(profile.join("Documents")),
        emulation_dir: Some({
            let emu = env.emu.clone();
            Arc::new(move || emu.lock().clone())
        }),
        root: Some(root.clone()),
        fetch: Some(Arc::new(|_| {
            async { Err(anyhow!("no network in tests")) }.boxed()
        })),
        load_catalog: Some(catalog_fn(catalog_fixture)),
        fetch_releases: Some(Arc::new(move |_, _, _| {
            let releases = releases.lock().clone();
            async move { Ok(releases) }.boxed()
        })),
        fetch_readme: Some(Arc::new(|_, _| {
            async { Ok("# Readme".to_string()) }.boxed()
        })),
        install: Some({
            let installs = rec.installs.clone();
            let gate = opts.install_gate;
            let shipped = opts.shipped;
            Arc::new(move |e, r: GhRelease, previous, d| {
                installs.lock().push(Install {
                    id: e.id.clone(),
                    tag: r.tag_name.clone(),
                    previous: previous.clone(),
                });
                let files = shipped.map(|f| f(&r.tag_name)).unwrap_or_default();
                fake_install(e, r, previous, d, gate.clone(), files).boxed()
            })
        }),
        uninstall: Some({
            let uninstalls = rec.uninstalls.clone();
            Arc::new(move |installed, _| {
                uninstalls.lock().push(installed.id.clone());
                async move {
                    std::fs::remove_dir_all(&installed.dir)?;
                    Ok(())
                }
                .boxed()
            })
        }),
        run: None,
        spawn: Some({
            let spawned = rec.spawned.clone();
            Arc::new(move |file, args, options| {
                let child = ChildProcess::new(Some(4242));
                spawned.lock().push(Spawned {
                    file: file.to_string(),
                    args: args.to_vec(),
                    options: options.clone(),
                    child: child.clone(),
                });
                Ok(child)
            })
        }),
        known_folders: Some({
            let folders = folders.clone();
            Arc::new(move || folders.clone())
        }),
        machine: Some("TEST-PC".to_string()),
        machine_id: None,
        now: None,
        is_online: None,
        start_delay_ms: Some(60_000),
        refresh_every_ms: None,
        online_retry_ms: None,
        session_poll_ms: Some(5),
        match_debounce_ms: None,
        image_test_ms: None,
        image_test_poll_ms: None,
        xbox_helper: None,
        homedir: None,
        extract_xbox_image: None,
        unpacked_game_setups: None,
    };
    if let Some(over) = opts.over {
        over(&mut deps, &rec);
    }
    let service = Arc::new(create_recomp_service(deps));
    env.services.lock().push(service.clone());
    Harness {
        service,
        root,
        game_id,
        rec,
        folders,
        rom,
    }
}

/// The ids of a 'recomp:changed' event.
fn changed_ids(event: &PlayOutEvent) -> Option<&[String]> {
    match event {
        PlayOutEvent::RecompChanged(p) => Some(&p.ids),
        _ => None,
    }
}

impl Harness {
    pub(super) fn events(&self) -> Vec<PlayOutEvent> {
        self.rec.events.lock().clone()
    }
    pub(super) fn progress(&self) -> Vec<RecompProgress> {
        self.events()
            .into_iter()
            .filter_map(|e| match e {
                PlayOutEvent::RecompProgress(p) => Some(p),
                _ => None,
            })
            .collect()
    }
    pub(super) fn installs(&self) -> Vec<Install> {
        self.rec.installs.lock().clone()
    }
    pub(super) fn install_tags(&self) -> Vec<String> {
        self.installs().into_iter().map(|i| i.tag).collect()
    }
    pub(super) fn uninstalls(&self) -> Vec<String> {
        self.rec.uninstalls.lock().clone()
    }
    pub(super) fn spawned(&self) -> Vec<Spawned> {
        self.rec.spawned.lock().clone()
    }
    #[track_caller]
    pub(super) fn child(&self, index: usize) -> ChildProcess {
        self.rec.spawned.lock()[index].child.clone()
    }
    pub(super) fn tracked(&self) -> usize {
        self.rec.tracked.lock().len()
    }
    /// The harness's library game as it is now.
    pub(super) fn game(&self) -> Game {
        self.rec.library.game(&self.game_id)
    }
    pub(super) fn recomp(&self) -> Option<GameRecompInfo> {
        self.game().metadata.recomp
    }
    pub(super) fn changes(&self) -> usize {
        self.rec
            .events
            .lock()
            .iter()
            .filter(|e| changed_ids(e).is_some())
            .count()
    }
    /// Settings › Recompilations' rows.
    pub(super) async fn rows(&self) -> Vec<RecompRow> {
        let view = self.service.get_recomp_settings().await;
        view.expect("the settings view").rows
    }
    pub(super) async fn row(&self) -> RecompRow {
        self.rows().await.first().cloned().expect("a row")
    }
    pub(super) async fn row_of(&self, id: &str) -> RecompRow {
        let rows = self.rows().await;
        rows.into_iter()
            .find(|r| r.entry.id == id)
            .expect("the recompilation's row")
    }
    pub(super) async fn dir_of(&self, id: &str) -> PathBuf {
        PathBuf::from(self.row_of(id).await.installed.dir)
    }
    /// The UP button on the harness's game.
    pub(super) async fn launch(&self) -> RecompLaunchResult {
        self.service.launch_recomp(&self.game_id, None).await
    }
    pub(super) async fn launch_id(&self, id: &str) -> RecompLaunchResult {
        self.service.launch_recomp(&self.game_id, Some(id)).await
    }
    /// A start that runs while the test goes on.
    pub(super) fn launch_task(&self, id: &str) -> tokio::task::JoinHandle<RecompLaunchResult> {
        let (service, game_id, id) = (self.service.clone(), self.game_id.clone(), id.to_string());
        tokio::spawn(async move { service.launch_recomp(&game_id, Some(&id)).await })
    }
    pub(super) async fn image_offers(&self) -> Vec<RecompImageOffer> {
        let offers = self.service.get_recomp_image_offers().await;
        offers.expect("the waiting questions")
    }
    /// Every 'recomp:image-offers' event's questions.
    pub(super) fn offer_events(&self) -> Vec<Vec<RecompImageOffer>> {
        self.events()
            .into_iter()
            .filter_map(|e| match e {
                PlayOutEvent::RecompImageOffers(p) => Some(p.offers),
                _ => None,
            })
            .collect()
    }
}

/// Wait until the install (update, version switch) of `id` asked for after the first `from` events has finished: the
/// service reports 'done' once the record is stored and the library matched again ('failed' when it gave up), and
/// 'recomp:changed' for it follows as the last thing the install does.
pub(super) async fn install_finished(h: &Harness, id: &str, from: usize) {
    until(&format!("the install of {id} to end"), || async {
        let events = h.rec.events.lock();
        let mut after = events.iter().skip(from).skip_while(|e| {
            !matches!(e, PlayOutEvent::RecompProgress(p) if p.id == id
                && matches!(p.phase, RecompProgressPhase::Done | RecompProgressPhase::Failed))
        });
        after.next().is_some()
            && after.any(|e| changed_ids(e).is_some_and(|ids| ids.iter().any(|i| i == id)))
    })
    .await;
}

/// The `count`-th program the service started.
pub(super) async fn started(h: &Harness, count: usize) -> ChildProcess {
    until(&format!("program {count} to start"), || async {
        h.rec.spawned.lock().len() >= count
    })
    .await;
    h.child(count - 1)
}

pub(super) async fn install_tag(h: &Harness, id: &str, tag: Option<&str>) {
    let from = h.rec.events.lock().len();
    h.service.install_recomp(id, tag).await.expect("queued");
    install_finished(h, id, from).await;
}

pub(super) async fn install_and_wait(h: &Harness, id: &str) {
    install_tag(h, id, None).await;
}

/// Wait for one more 'recomp:changed' than `changes`.
pub(super) async fn changed_since(h: &Harness, changes: usize) {
    until("recomp:changed", || async { h.changes() > changes }).await;
}

/// Start recompilation `id` from the harness's game, let it close and wait for the after-play work ('recomp:changed'
/// is the last thing it does). `closed`: runs right after the exit (ends a play session that outlives the process).
pub(super) async fn play_and_close_then(h: &Harness, id: &str, closed: &(dyn Fn() + Sync)) {
    assert_eq!(h.launch_id(id).await, started_ok());
    let changes = h.changes();
    // Read on its own line: a guard in the call's arguments lives until the await ends, and `started` locks it too.
    let count = h.rec.spawned.lock().len();
    let child = started(h, count).await;
    child.emit_exit(Some(0), None);
    closed();
    changed_since(h, changes).await;
}

pub(super) async fn play_and_close(h: &Harness, id: &str) {
    play_and_close_then(h, id, &|| {}).await;
}

/// Start `id` STARTS_BEFORE_IMAGE_ASK times (each closing): no "Delete the original disc image?" question before the
/// last start, one at it. Answers the waiting question.
pub(super) async fn play_until_image_asked_then(
    h: &Harness,
    id: &str,
    closed: &(dyn Fn() + Sync),
) -> RecompImageOffer {
    for i in 1..STARTS_BEFORE_IMAGE_ASK {
        play_and_close_then(h, id, closed).await;
        assert_eq!(h.image_offers().await, vec![], "not asked after start {i}");
    }
    play_and_close_then(h, id, closed).await;
    until("one disc image question", || async {
        h.image_offers().await.len() == 1
    })
    .await;
    h.image_offers().await.remove(0)
}

pub(super) async fn play_until_image_asked(h: &Harness, id: &str) -> RecompImageOffer {
    play_until_image_asked_then(h, id, &|| {}).await
}

/// A path action that only records what it was asked (`openPath`).
pub(super) fn recording_path_action(
    seen: &Arc<Mutex<Vec<String>>>,
) -> super::service::PathActionFn {
    let seen = seen.clone();
    Arc::new(
        move |path: &Path| -> BoxFuture<'static, anyhow::Result<()>> {
            seen.lock().push(s(path));
            async { Ok(()) }.boxed()
        },
    )
}
