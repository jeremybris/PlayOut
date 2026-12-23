//! The upgrades service: what the Upgrade menu shows, and running one action per game at a time.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use async_trait::async_trait;
use base64::Engine;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{Game, PlayOutEvent, PlayOutEventName};
use playout_shared::upgrades::{
    CompressAlgorithm, CompressState, CompressStateState, DllKindSummary, DllUpgradeState,
    Dlss5State, FoundUpscalerDll, GpuInfoVendor, OptiScalerStateInstalled, UpgradeAction,
    UpgradeId, UpgradeProgress, UpgradeProgressState, UpgradeRisk, UpgradeStatus, UpscalerDllKind,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::aio::AioRelease;
use super::anticheat::{AntiCheatScan, AntiCheatScanError, AntiCheatScanFailure};
use super::compress::{
    CompressFolderOptions, CompressOutcome, CompressProgressReport, UncompressFolderOptions,
};
use super::dlls::{
    DllReplacement, DllVendor, RestoreDllsResult, SwapDllsResult, VendorDll, VendorDllSigner,
};
use super::gpu::VIDEO_CONTROLLER_SCRIPT;
use super::optiscaler::{install_opti_scaler, InstallOptiScalerOptions, OptiScalerRelease};
use super::scskiller::{ScsKillerRelease, ShaderResult, ShaderTarget};
use super::service::{
    anti_cheat_unknown, create_upgrades_service, display_version, dll_kind_summaries, format_size,
    not_opti_scalers, parse_subject, signature_matches, signature_script, HasRelPath, ScannedDll,
    UpgradeModules, UpgradeStatusOptions, UpgradesLibrary, UpgradesService, UpgradesServiceDeps,
    UpgradesServiceDepsArchive, UpgradesServiceDepsHttp, UpgradesServiceDepsPaths, VendorFiles,
    Work,
};
use crate::events::EventBus;
use crate::logger::Logger;
use crate::system::ps_worker::{PsRunOptions, PsRunner};

const GB: i64 = 1 << 30;
const MINUTE: i64 = 60_000;

fn gb(n: f64) -> i64 {
    (n * GB as f64) as i64
}

fn rtx_4070() -> Value {
    json!({
        "Name": "NVIDIA GeForce RTX 4070",
        "PNPDeviceID": "PCI\\VEN_10DE&DEV_2786&SUBSYS_00000000&REV_A1\\4&1",
        "DriverVersion": "32.0.15.8157",
        "AdapterCompatibility": "NVIDIA",
        "CurrentHorizontalResolution": 2560,
        "ConfigManagerErrorCode": 0,
        "DedicatedVideoMemory": "12884901888",
        "LocationInfo": "PCI bus 1, device 0, function 0"
    })
}

fn arc_b580() -> Value {
    json!({
        "Name": "Intel(R) Arc(TM) B580 Graphics",
        "PNPDeviceID": "PCI\\VEN_8086&DEV_E20B&SUBSYS_00000000&REV_00\\4&1",
        "DriverVersion": "32.0.101.6979",
        "AdapterCompatibility": "Intel Corporation",
        "CurrentHorizontalResolution": 2560,
        "ConfigManagerErrorCode": 0,
        "DedicatedVideoMemory": "12884901888",
        "LocationInfo": "PCI bus 3, device 0, function 0"
    })
}

fn dlss_310() -> VendorDll {
    VendorDll {
        kind: UpscalerDllKind::Dlss,
        version: "310.9.16.0".into(),
        file_name: "nvngx_dlss.dll".into(),
        url: "https://raw.githubusercontent.com/NVIDIA/DLSS/v310.9.16/lib/Windows_x86_64/rel/nvngx_dlss.dll"
            .into(),
        size: 100,
        git_blob_sha: Some("a".repeat(40)),
        sha256: None,
        signer: VendorDllSigner::Nvidia,
    }
}

fn xess_2() -> VendorDll {
    VendorDll {
        kind: UpscalerDllKind::Xess,
        version: "2.0.2.68".into(),
        file_name: "libxess.dll".into(),
        signer: VendorDllSigner::Intel,
        ..dlss_310()
    }
}

fn vendor_files(files: impl IntoIterator<Item = VendorDll>) -> VendorFiles {
    files.into_iter().map(|file| (file.kind, file)).collect()
}

fn make_game(dir: &Path, over: Value) -> Game {
    let mut game = json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "pc",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "owned": true,
        "installDir": dir,
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Value::Object(game), Value::Object(over)) = (&mut game, over) {
        game.extend(over);
    }
    serde_json::from_value(game).expect("a valid game")
}

// --- Fakes ---

/// A module call's answer.
fn answer<T: Send + 'static>(value: T) -> Work<T> {
    async move { Ok(value) }.boxed()
}

fn offline<T: Send + 'static>() -> Work<T> {
    async { Err(anyhow!("offline in tests")) }.boxed()
}

fn outcome(ok: bool, message: &str) -> CompressOutcome {
    CompressOutcome {
        ok,
        message: message.into(),
    }
}

/// A compress / uncompress that runs until the job is stopped (also when stopped before it started).
fn until_stopped(signal: CancellationToken, message: &'static str) -> Work<CompressOutcome> {
    async move {
        signal.cancelled().await;
        Ok(outcome(false, message))
    }
    .boxed()
}

/// How often a fake was called.
#[derive(Clone, Default)]
struct Calls(Arc<AtomicUsize>);

impl Calls {
    fn add(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// What a fake was called with.
struct Seen<T>(Arc<Mutex<Vec<T>>>);

impl<T> Clone for Seen<T> {
    fn clone(&self) -> Self {
        Seen(self.0.clone())
    }
}

impl<T> Default for Seen<T> {
    fn default() -> Self {
        Seen(Arc::default())
    }
}

impl<T: Clone> Seen<T> {
    fn add(&self, call: T) {
        self.0.lock().push(call);
    }

    fn all(&self) -> Vec<T> {
        self.0.lock().clone()
    }
}

/// An answer given later: `wait` is what the fake returns, `release` ends the last one waited for.
struct Gate<T>(Arc<Mutex<Option<oneshot::Sender<T>>>>);

impl<T> Clone for Gate<T> {
    fn clone(&self) -> Self {
        Gate(self.0.clone())
    }
}

impl<T: Send + 'static> Gate<T> {
    fn new() -> Self {
        Gate(Arc::new(Mutex::new(None)))
    }

    fn wait(&self) -> BoxFuture<'static, T> {
        let (tx, rx) = oneshot::channel();
        *self.0.lock() = Some(tx);
        async move {
            match rx.await {
                Ok(value) => value,
                // Never released: it never ends.
                Err(_) => futures::future::pending().await,
            }
        }
        .boxed()
    }

    fn release(&self, value: T) {
        let waiting = self.0.lock().take().expect("someone waits for it");
        assert!(waiting.send(value).is_ok(), "someone still waits for it");
    }
}

/// What the folder measure's PowerShell answers.
type MeasureFn = Arc<dyn Fn() -> BoxFuture<'static, Value> + Send + Sync>;

fn measure_value(
    size: i64,
    on_disk: i64,
    compressed: i64,
    eligible: i64,
    changed: Option<i64>,
) -> Value {
    json!({
        "size": size,
        "onDisk": on_disk,
        "compressedFiles": compressed,
        "eligible": eligible,
        "eligibleCompressed": compressed,
        "changed": changed
    })
}

/// A measure answering with the value kept in the returned cell.
fn measure_cell(value: Value) -> (Arc<Mutex<Value>>, MeasureFn) {
    let cell = Arc::new(Mutex::new(value));
    let read = cell.clone();
    let measure: MeasureFn = Arc::new(move || {
        let value = read.lock().clone();
        async move { value }.boxed()
    });
    (cell, measure)
}

/// A measure whose way of answering can be replaced.
fn measure_switch(first: MeasureFn) -> (Arc<Mutex<MeasureFn>>, MeasureFn) {
    let cell = Arc::new(Mutex::new(first));
    let read = cell.clone();
    let measure: MeasureFn = Arc::new(move || {
        let current = read.lock().clone();
        current()
    });
    (cell, measure)
}

fn measures(value: Value) -> MeasureFn {
    measure_cell(value).1
}

struct FakePs {
    gpus: Vec<Value>,
    measure: MeasureFn,
    scripts: Seen<String>,
}

#[async_trait]
impl PsRunner for FakePs {
    async fn run(&self, script: &str, _options: Option<PsRunOptions>) -> anyhow::Result<Value> {
        self.scripts.add(script.to_string());
        if script == VIDEO_CONTROLLER_SCRIPT {
            return Ok(Value::String(serde_json::to_string(&self.gpus)?));
        }
        if script.contains("PlayOutWof") {
            return Ok((self.measure)().await);
        }
        if script.contains("folderCompressed") {
            return Ok(
                json!({ "fileSystem": "NTFS", "network": false, "folderCompressed": false }),
            );
        }
        let start: String = script.chars().take(40).collect();
        Err(anyhow!("unexpected script: {start}"))
    }
}

/// A PowerShell whose graphics card script answers only once the gate is released.
struct SlowGpuPs {
    ps: Arc<dyn PsRunner>,
    gate: Gate<()>,
}

#[async_trait]
impl PsRunner for SlowGpuPs {
    async fn run(&self, script: &str, options: Option<PsRunOptions>) -> anyhow::Result<Value> {
        if script == VIDEO_CONTROLLER_SCRIPT {
            self.gate.wait().await;
        }
        self.ps.run(script, options).await
    }
}

type Games = Arc<Mutex<HashMap<String, Game>>>;

struct FakeLibrary(Games);

impl UpgradesLibrary for FakeLibrary {
    fn get_game(&self, id: &str) -> Option<Game> {
        self.0.lock().get(id).cloned()
    }
}

// --- The harness ---

struct Options {
    game: Value,
    gpus: Vec<Value>,
    modules: UpgradeModules,
    measure: MeasureFn,
    running: Arc<AtomicBool>,
    /// Changes the service's deps (TS `options.deps`).
    deps: Box<dyn FnOnce(&mut UpgradesServiceDeps)>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            game: json!({}),
            gpus: vec![rtx_4070()],
            modules: modules(),
            measure: measures(measure_value(10 * GB, 10 * GB, 0, 10, None)),
            running: Arc::default(),
            deps: Box::new(|_| {}),
        }
    }
}

/// The real modules, except the compression check: compressing is always possible.
fn modules() -> UpgradeModules {
    UpgradeModules {
        compress_unavailable: Arc::new(|_, _| answer(None)),
        ..UpgradeModules::default()
    }
}

struct Harness {
    service: UpgradesService,
    game: Game,
    games: Games,
    install_dir: PathBuf,
    root: TempDir,
    progress: Seen<UpgradeProgress>,
    ends: Arc<Mutex<VecDeque<oneshot::Sender<UpgradeProgress>>>>,
    scripts: Seen<String>,
    deps: UpgradesServiceDeps,
}

fn setup(options: Options) -> Harness {
    let root = tempfile::Builder::new()
        .prefix("playout-upgrades-")
        .tempdir()
        .unwrap();
    let install_dir = root.path().join("Game");
    std::fs::create_dir(&install_dir).unwrap();
    let game = make_game(&install_dir, options.game);
    let games: Games = Arc::new(Mutex::new(HashMap::from([(game.id.clone(), game.clone())])));
    let events = EventBus::default();
    let progress: Seen<UpgradeProgress> = Seen::default();
    let ends: Arc<Mutex<VecDeque<oneshot::Sender<UpgradeProgress>>>> = Arc::default();
    {
        let (progress, ends) = (progress.clone(), ends.clone());
        // Listens for as long as the bus lives.
        let _ = events.on(PlayOutEventName::UpgradesProgress, move |event| {
            let PlayOutEvent::UpgradesProgress(p) = event else {
                return;
            };
            progress.add(p.clone());
            if p.state != UpgradeProgressState::Running {
                if let Some(end) = ends.lock().pop_front() {
                    let _ = end.send(p.clone());
                }
            }
        });
    }
    let scripts: Seen<String> = Seen::default();
    let running = options.running;
    let mut deps = UpgradesServiceDeps {
        library: Arc::new(FakeLibrary(games.clone())),
        is_game_running: Arc::new(move |_| running.load(Ordering::SeqCst)),
        events,
        log: Logger::silent(),
        paths: UpgradesServiceDepsPaths {
            upgrades_dir: root.path().join("Upgrades"),
            fallback_upgrades_dir: None,
            facts_file: root.path().join("userData").join("upgrades.json"),
        },
        http: UpgradesServiceDepsHttp {
            fetch_json: Arc::new(|_| offline()),
            fetch_text: Arc::new(|_| offline()),
            download: Arc::new(|_, _, _| offline()),
        },
        powershell: Arc::new(FakePs {
            gpus: options.gpus,
            measure: options.measure,
            scripts: scripts.clone(),
        }),
        measure_powershell: None,
        archive: UpgradesServiceDepsArchive {
            extract: Arc::new(|_, _, _| offline()),
        },
        spawn_tool: Arc::new(|_, _, _| panic!("no programs run in tests")),
        spawn_detached: Arc::new(|_, _, _| async { Ok(()) }.boxed()),
        spawn_compact: Arc::new(|_, _, _| offline()),
        verify_signer: Arc::new(|_, _, _| async { true }.boxed()),
        is_process_running: None,
        sha256_file: None,
        free_space: Some(Arc::new(|_| answer(Some(1_000_000_000_000)))),
        now: None,
        modules: Some(options.modules),
        lookup_wait_ms: Some(50),
        measure_wait_ms: Some(200),
        scan_wait_ms: None,
    };
    (options.deps)(&mut deps);
    Harness {
        service: create_upgrades_service(deps.clone()),
        game,
        games,
        install_dir,
        root,
        progress,
        ends,
        scripts,
        deps,
    }
}

impl Harness {
    async fn status(&self) -> UpgradeStatus {
        self.service
            .upgrade_status(&self.game.id, None)
            .await
            .unwrap()
    }

    async fn run(&self, action: UpgradeAction) -> UpgradeStatus {
        self.service
            .run_upgrade(&self.game.id, action)
            .await
            .unwrap()
    }

    /// Why run_upgrade refused the action.
    async fn refused(&self, action: UpgradeAction) -> String {
        self.service
            .run_upgrade(&self.game.id, action)
            .await
            .unwrap_err()
            .to_string()
    }

    async fn cancel(&self) {
        self.service.cancel_upgrade(&self.game.id).await;
    }

    /// The next action's last progress event (asked for before the action starts).
    fn next_end(&self) -> impl Future<Output = UpgradeProgress> {
        let (tx, rx) = oneshot::channel();
        self.ends.lock().push_back(tx);
        async move {
            tokio::time::timeout(Duration::from_secs(20), rx)
                .await
                .expect("the action ends")
                .unwrap()
        }
    }

    fn upgrades(&self) -> PathBuf {
        self.root.path().join("Upgrades")
    }

    fn measure_scripts(&self) -> Vec<String> {
        let mut scripts = self.scripts.all();
        scripts.retain(|s| s.contains("PlayOutWof"));
        scripts
    }

    /// The facts file as saved for the game.
    async fn saved_facts(&self) -> Value {
        self.service.dispose().await;
        let text = std::fs::read_to_string(&self.deps.paths.facts_file).unwrap();
        let facts: Value = serde_json::from_str(&text).unwrap();
        facts["games"]["steam:620"].clone()
    }

    /// Pending writes of the facts file end before its folder goes.
    async fn done(self) {
        self.service.dispose().await;
    }
}

/// `vi.waitFor`: looks again until it is so.
async fn wait_for<F: Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    let started = Instant::now();
    while !check().await {
        assert!(started.elapsed() < Duration::from_secs(10), "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn assert_end(end: &UpgradeProgress, state: UpgradeProgressState, message: &str) {
    assert_eq!((end.state, end.message.as_str()), (state, message));
}

const DONE: UpgradeProgressState = UpgradeProgressState::Done;
const FAILED: UpgradeProgressState = UpgradeProgressState::Failed;
const XPRESS8K: UpgradeAction = UpgradeAction::Compress {
    algorithm: CompressAlgorithm::Xpress8k,
};

fn found_dll(
    kind: UpscalerDllKind,
    rel_path: &str,
    version: Option<&str>,
    swapped: bool,
) -> FoundUpscalerDll {
    FoundUpscalerDll {
        kind,
        rel_path: rel_path.into(),
        version: version.map(Into::into),
        swapped,
    }
}

type ScanDlls = Arc<dyn Fn(&Path) -> Work<Vec<ScannedDll>> + Send + Sync>;

/// A scan_dlls finding these files.
fn scan_finds(found: Vec<FoundUpscalerDll>) -> ScanDlls {
    Arc::new(move |dir: &Path| {
        let found = found.iter().map(|dll| ScannedDll {
            dll: dll.clone(),
            path: dir.join(&dll.rel_path),
        });
        answer(found.collect())
    })
}

/// The upscaler files found in many of these tests: one DLSS 3.5 file.
fn dlss_found() -> ScanDlls {
    scan_finds(vec![found_dll(
        UpscalerDllKind::Dlss,
        "nvngx_dlss.dll",
        Some("3.5.10.0"),
        false,
    )])
}

fn latest_dlss(version: Option<&str>) -> IndexMap<UpscalerDllKind, Option<String>> {
    IndexMap::from([(UpscalerDllKind::Dlss, version.map(Into::into))])
}

fn state_on_disk(status: &UpgradeStatus) -> (CompressStateState, Option<i64>) {
    (status.compress.state, status.compress.on_disk)
}

// --- upgradeStatus ---

#[tokio::test]
async fn blocks_roms_games_on_another_pc_games_not_installed_and_missing_folders() {
    let t = setup(Options::default());
    let remote = json!({
        "hostId": "h", "hostName": "PC", "hostGameId": "g", "streamable": true, "downloadable": false
    });
    let cases = [
        (json!({ "source": "rom" }), "Upgrades are for PC games."),
        (json!({ "remote": remote }), "This game is on another PC."),
        (json!({ "installed": false }), "The game is not installed."),
        (
            json!({ "installDir": t.root.path().join("gone") }),
            "The game's folder was not found.",
        ),
    ];
    for (over, blocked) in cases {
        let game = make_game(&t.install_dir, over);
        t.games.lock().insert(t.game.id.clone(), game);
        let status = t.status().await;
        assert_eq!(status.blocked.as_deref(), Some(blocked));
        assert_eq!(status.compress.unavailable.as_deref(), Some(blocked));
    }
    let unknown = t.service.upgrade_status("steam:1", None).await;
    assert!(unknown.unwrap_err().to_string().contains("Unknown game"));
    t.done().await;
}

#[tokio::test]
async fn says_to_close_a_running_game_but_still_shows_what_it_has() {
    let t = setup(Options {
        running: Arc::new(AtomicBool::new(true)),
        ..Options::default()
    });
    let status = t.status().await;
    assert_eq!(status.blocked.as_deref(), Some("Close the game first."));
    assert_eq!(status.dlss5.unavailable, None);
    t.done().await;
}

#[tokio::test]
async fn detects_the_graphics_card_once_and_offers_dlss_5_on_an_rtx_card() {
    let t = setup(Options::default());
    let first = t.status().await;
    t.status().await;
    let gpu = first.gpu.expect("a graphics card");
    assert_eq!(
        (gpu.vendor, gpu.rtx_series),
        (GpuInfoVendor::Nvidia, Some(40))
    );
    let dlss5 = Dlss5State {
        unavailable: None,
        app_ready: false,
    };
    assert_eq!(first.dlss5, dlss5);
    assert_eq!(first.shaders.unavailable, None);
    let scripts = t.scripts.all();
    let asked = scripts.iter().filter(|s| *s == VIDEO_CONTROLLER_SCRIPT);
    assert_eq!(asked.count(), 1);
    t.done().await;
}

#[tokio::test]
async fn turns_shaders_and_dlss_5_off_on_intel_graphics() {
    let t = setup(Options {
        gpus: vec![arc_b580()],
        ..Options::default()
    });
    let status = t.status().await;
    assert_eq!(status.gpu.map(|gpu| gpu.vendor), Some(GpuInfoVendor::Intel));
    assert!(status.shaders.unavailable.unwrap().contains("Intel"));
    assert!(status.dlss5.unavailable.unwrap().contains("RTX"));
    t.done().await;
}

#[tokio::test]
async fn shows_anti_cheat_as_unknown_when_the_folder_could_not_be_checked_and_the_risk_tags() {
    let t = setup(Options {
        game: json!({ "metadata": { "steamTags": { "tags": ["PvP", "Puzzle"] } } }),
        modules: UpgradeModules {
            scan_anti_cheat: Arc::new(|dir: &Path| {
                let err = AntiCheatScanError::new(AntiCheatScanFailure::Unreadable, dir);
                async move { Err(err.into()) }.boxed()
            }),
            ..modules()
        },
        ..Options::default()
    });
    let risk = UpgradeRisk {
        tags: vec!["PvP".into()],
        anti_cheat: vec![anti_cheat_unknown()],
    };
    assert_eq!(t.status().await.risk, risk);
    t.done().await;
}

#[tokio::test]
async fn finds_anti_cheat_in_the_folder() {
    let t = setup(Options::default());
    std::fs::create_dir(t.install_dir.join("EasyAntiCheat")).unwrap();
    assert_eq!(t.status().await.risk.anti_cheat, ["Easy Anti-Cheat"]);
    t.done().await;
}

#[tokio::test]
async fn answers_without_the_newest_dll_versions_while_their_lookup_is_slow() {
    let lookups = Calls::default();
    let counted = lookups.clone();
    let t = setup(Options {
        modules: UpgradeModules {
            scan_dlls: dlss_found(),
            latest_vendor_dlls: Arc::new(move |_, _| {
                counted.add();
                futures::future::pending().boxed()
            }),
            ..modules()
        },
        ..Options::default()
    });
    let started = Instant::now();
    let status = t.status().await;
    assert!(started.elapsed() < Duration::from_millis(2000));
    let dlls = DllUpgradeState {
        found: vec![found_dll(
            UpscalerDllKind::Dlss,
            "nvngx_dlss.dll",
            Some("3.5.10.0"),
            false,
        )],
        kinds: vec![DllKindSummary {
            kind: UpscalerDllKind::Dlss,
            version: Some("3.5.10".into()),
            latest: None,
            updatable: false,
        }],
        latest: latest_dlss(None),
        updatable: false,
        restorable: false,
    };
    assert_eq!(status.dlls, dlls);
    assert!(status.optiscaler.has_inputs);
    // A second status does not start a second lookup.
    t.status().await;
    assert_eq!(lookups.count(), 1);
    t.done().await;
}

#[tokio::test]
async fn offers_the_update_when_a_newer_official_file_exists_and_restore_for_swapped_files() {
    let dlss = UpscalerDllKind::Dlss;
    let t = setup(Options {
        modules: UpgradeModules {
            scan_dlls: scan_finds(vec![
                found_dll(dlss, "a\\nvngx_dlss.dll", Some("3.5.10.0"), false),
                found_dll(dlss, "b\\nvngx_dlss.dll", Some("310.9.16.0"), true),
            ]),
            latest_vendor_dlls: Arc::new(|_, _| answer(vendor_files([dlss_310()]))),
            ..modules()
        },
        ..Options::default()
    });
    let status = t.status().await;
    assert_eq!(status.dlls.latest, latest_dlss(Some("310.9.16.0")));
    assert!(status.dlls.updatable);
    assert!(status.dlls.restorable);
    t.done().await;
}

#[tokio::test]
async fn never_offers_dlss_1_files_an_update() {
    let t = setup(Options {
        modules: UpgradeModules {
            scan_dlls: scan_finds(vec![found_dll(
                UpscalerDllKind::Dlss,
                "nvngx_dlss.dll",
                Some("1.0.13.0"),
                false,
            )]),
            latest_vendor_dlls: Arc::new(|_, _| answer(vendor_files([dlss_310()]))),
            ..modules()
        },
        ..Options::default()
    });
    assert!(!t.status().await.dlls.updatable);
    t.done().await;
}

#[tokio::test]
async fn measures_the_folder_and_shows_compact_gui_estimates_for_steam_games() {
    let t = setup(Options {
        measure: measures(measure_value(40 * GB, 30 * GB, 5, 5, Some(0))),
        deps: Box::new(|deps| {
            deps.http.fetch_text = Arc::new(|_| {
                let database = json!([{
                    "SteamID": 620,
                    "CompressionResults": [
                        { "CompType": 1, "BeforeBytes": 100, "AfterBytes": 75, "TotalResults": 2 }
                    ]
                }]);
                answer(database.to_string())
            });
        }),
        ..Options::default()
    });
    let compress = CompressState {
        state: CompressStateState::Compressed,
        size: Some(40 * GB),
        on_disk: Some(30 * GB),
        estimated_saving: Some(0.25),
        unavailable: None,
    };
    assert_eq!(t.status().await.compress, compress);
    t.done().await;
}

#[tokio::test]
async fn shows_the_last_measure_while_a_slow_one_runs_again_in_the_background() {
    let (calls, gate) = (Calls::default(), Gate::new());
    let measure: MeasureFn = {
        let (calls, gate) = (calls.clone(), gate.clone());
        Arc::new(move || {
            calls.add();
            gate.wait()
        })
    };
    let t = setup(Options {
        measure,
        deps: Box::new(|deps| deps.measure_wait_ms = Some(20)),
        ..Options::default()
    });
    assert_eq!(
        state_on_disk(&t.status().await),
        (CompressStateState::None, None)
    );
    gate.release(measure_value(2 * GB, GB, 1, 1, None));
    wait_for("the measure is shown", || async {
        t.status().await.compress.on_disk == Some(GB)
    })
    .await;
    assert_eq!(calls.count(), 1);
    t.done().await;
}

#[tokio::test]
async fn fresh_measure_waits_for_a_measure_of_the_folder_now_instead_of_a_kept_one_a_reinstall() {
    let calls = Calls::default();
    let folder = Arc::new(Mutex::new(measure_value(2 * GB, GB, 1, 1, None)));
    let measure: MeasureFn = {
        let (calls, folder) = (calls.clone(), folder.clone());
        Arc::new(move || {
            calls.add();
            let folder = folder.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let now = folder.lock().clone();
                now
            }
            .boxed()
        })
    };
    let t = setup(Options {
        measure,
        deps: Box::new(|deps| deps.measure_wait_ms = Some(1000)),
        ..Options::default()
    });
    let compressed = CompressStateState::Compressed;
    assert_eq!(t.status().await.compress.state, compressed);
    // Uninstalled and installed again: nothing is compressed now. A plain status keeps the measure it has.
    *folder.lock() = measure_value(2 * GB, 2 * GB, 0, 1, None);
    assert_eq!(t.status().await.compress.state, compressed);
    let options = UpgradeStatusOptions {
        fresh_measure: Some(true),
    };
    let fresh = t.service.upgrade_status(&t.game.id, Some(options)).await;
    assert_eq!(
        state_on_disk(&fresh.unwrap()),
        (CompressStateState::None, Some(2 * GB))
    );
    assert_eq!(calls.count(), 2);
    t.done().await;
}

// --- runUpgrade ---

#[tokio::test]
async fn updates_the_dlls_downloads_the_newer_kinds_swaps_them_and_reports_the_versions() {
    type VerifySigner = super::service::VerifySignerFn;
    let ensured: Seen<(VendorDll, PathBuf, VerifySigner)> = Seen::default();
    let swapped: Seen<(PathBuf, IndexMap<UpscalerDllKind, DllReplacement>)> = Seen::default();
    let t = setup(Options {
        modules: UpgradeModules {
            scan_dlls: dlss_found(),
            latest_vendor_dlls: Arc::new(|_, _| answer(vendor_files([dlss_310()]))),
            ensure_vendor_dll: {
                let ensured = ensured.clone();
                Arc::new(move |file: &VendorDll, cache_dir: &Path, deps| {
                    ensured.add((file.clone(), cache_dir.to_path_buf(), deps.verify_signer));
                    answer(PathBuf::from("C:\\cache\\nvngx_dlss.dll"))
                })
            },
            swap_dlls: {
                let swapped = swapped.clone();
                Arc::new(move |dir: &Path, _found: &[ScannedDll], files| {
                    swapped.add((dir.to_path_buf(), files));
                    answer(SwapDllsResult {
                        replaced: vec!["nvngx_dlss.dll".into()],
                        skipped: vec![],
                    })
                })
            },
            ..modules()
        },
        ..Options::default()
    });
    let end = t.next_end();
    let status = t.run(UpgradeAction::DllsUpdate).await;
    assert_eq!(status.busy, Some(UpgradeId::Dlls));
    let end = end.await;
    assert_end(&end, DONE, "Portal 2: DLSS 3.5.10 → 310.9.16");
    assert_eq!(end.upgrade, UpgradeId::Dlls);
    let ensured = ensured.all();
    assert_eq!(ensured.len(), 1);
    let (file, cache_dir, verify_signer) = &ensured[0];
    assert_eq!(*file, dlss_310());
    assert_eq!(*cache_dir, t.upgrades().join("DLLs"));
    assert!(Arc::ptr_eq(verify_signer, &t.deps.verify_signer));
    let new_file = DllReplacement {
        path: "C:\\cache\\nvngx_dlss.dll".into(),
        version: "310.9.16.0".into(),
    };
    assert_eq!(
        swapped.all(),
        [(
            t.install_dir.clone(),
            IndexMap::from([(UpscalerDllKind::Dlss, new_file)])
        )]
    );
    assert_end(
        &t.progress.all()[0],
        UpgradeProgressState::Running,
        "Starting…",
    );
    assert_eq!(t.status().await.busy, None);
    t.done().await;
}

#[tokio::test]
async fn fails_with_a_clear_line_when_the_newest_versions_cannot_be_looked_up() {
    let t = setup(Options {
        modules: UpgradeModules {
            scan_dlls: dlss_found(),
            ..modules()
        },
        ..Options::default()
    });
    let end = t.next_end();
    t.run(UpgradeAction::DllsUpdate).await;
    assert_end(
        &end.await,
        FAILED,
        "The newest versions could not be looked up. Check the internet connection, then try again.",
    );
    t.done().await;
}

/// Modules whose compression runs until it is stopped, counting its starts.
fn compress_until_stopped(message: &'static str) -> (Calls, UpgradeModules) {
    let calls = Calls::default();
    let counted = calls.clone();
    let modules = UpgradeModules {
        compress_folder: Arc::new(move |_, _, _, signal, _, _| {
            counted.add();
            until_stopped(signal, message)
        }),
        ..modules()
    };
    (calls, modules)
}

#[tokio::test]
async fn runs_one_action_per_game_refuses_while_the_game_runs_and_stops_on_cancel() {
    let running = Arc::new(AtomicBool::new(false));
    let (started, modules) = compress_until_stopped("Compression was stopped.");
    let t = setup(Options {
        modules,
        running: running.clone(),
        ..Options::default()
    });
    let end = t.next_end();
    t.run(XPRESS8K).await;
    assert!(t
        .refused(UpgradeAction::Uncompress)
        .await
        .contains("An upgrade is already running for this game."));
    wait_for("the compression runs", || async { started.count() > 0 }).await;
    t.cancel().await;
    let end = end.await;
    assert_end(&end, FAILED, "Compression was stopped.");
    assert_eq!(end.upgrade, UpgradeId::Compress);
    running.store(true, Ordering::SeqCst);
    assert!(t
        .refused(UpgradeAction::DllsRestore)
        .await
        .contains("Close the game first."));
    t.done().await;
}

#[tokio::test]
async fn compresses_with_the_sizes_in_its_line_and_remembers_the_algorithm_and_the_time() {
    let runs: Seen<CompressFolderOptions> = Seen::default();
    let (folder, measure) = measure_cell(measure_value(gb(41.2), gb(41.2), 0, 10, None));
    let t = setup(Options {
        modules: UpgradeModules {
            compress_folder: {
                let runs = runs.clone();
                Arc::new(move |_, _, _, _, _, options| {
                    runs.add(options);
                    answer(outcome(true, "Compressed 10 files."))
                })
            },
            ..modules()
        },
        measure,
        ..Options::default()
    });
    t.status().await;
    *folder.lock() = measure_value(gb(41.2), gb(30.8), 10, 10, None);
    let end = t.next_end();
    t.run(XPRESS8K).await;
    assert_end(&end.await, DONE, "Portal 2 compressed: 41.2 GB → 30.8 GB");
    assert_eq!(runs.all()[0], CompressFolderOptions::default());
    assert_eq!(
        state_on_disk(&t.status().await),
        (CompressStateState::Compressed, Some(gb(30.8)))
    );

    let end = t.next_end();
    t.run(UpgradeAction::Compress {
        algorithm: CompressAlgorithm::Lzx,
    })
    .await;
    end.await;
    let after_xpress8k = CompressFolderOptions {
        force: None,
        previous_algorithm: Some(CompressAlgorithm::Xpress8k),
    };
    assert_eq!(runs.all()[1], after_xpress8k);
    // The measure after a compression knows when it was done (a later game update shows as 'partial').
    let last = t.measure_scripts().pop().unwrap();
    assert!(!last.contains("$sinceMs = [double]0"));

    let facts = t.saved_facts().await;
    assert_eq!(facts["compressAlgorithm"], "lzx");
    assert!(facts["compressedAt"].is_number());
}

#[tokio::test]
async fn uncompresses_with_the_last_bytes_on_disk_for_the_free_space_check() {
    let runs: Seen<UncompressFolderOptions> = Seen::default();
    let (folder, measure) = measure_cell(measure_value(40 * GB, 30 * GB, 10, 10, None));
    let t = setup(Options {
        modules: UpgradeModules {
            uncompress_folder: {
                let runs = runs.clone();
                Arc::new(move |_, _, _, _, options| {
                    runs.add(options);
                    answer(outcome(true, "Uncompressed 10 files."))
                })
            },
            ..modules()
        },
        measure,
        ..Options::default()
    });
    t.status().await;
    *folder.lock() = measure_value(40 * GB, 40 * GB, 0, 10, None);
    let end = t.next_end();
    t.run(UpgradeAction::Uncompress).await;
    assert_end(&end.await, DONE, "Portal 2 uncompressed: 30.0 GB → 40.0 GB");
    let options = UncompressFolderOptions {
        on_disk: Some(30 * GB),
    };
    assert_eq!(runs.all()[0], options);
    t.done().await;
}

fn shaders(ok: bool, unsupported: Option<bool>, message: &str) -> ShaderResult {
    ShaderResult {
        ok,
        message: message.into(),
        unsupported,
    }
}

#[tokio::test]
async fn precompiles_shaders_for_a_steam_game_and_remembers_a_game_scs_killer_cannot_do() {
    let compiled: Seen<ShaderTarget> = Seen::default();
    let recorder_off: Seen<PathBuf> = Seen::default();
    let ensured: Seen<PathBuf> = Seen::default();
    let t = setup(Options {
        modules: UpgradeModules {
            latest_scs_killer: Arc::new(|_| {
                answer(Some(ScsKillerRelease {
                    version: "1.4.8".into(),
                    zip_url:
                        "https://github.com/BlueHeisenberg/SCSKiller/releases/download/v1.4.8/x.zip"
                            .into(),
                    sums_url: None,
                    file_name: "SCSKiller-1.4.8-Portable.zip".into(),
                    size: Some(1),
                    sha256: Some("b".repeat(64)),
                }))
            }),
            ensure_scs_killer: {
                let ensured = ensured.clone();
                Arc::new(move |_, tools_dir: &Path, _| {
                    ensured.add(tools_dir.to_path_buf());
                    answer(PathBuf::from(
                        "C:\\Up\\SCSKiller\\current\\cli\\scskiller.exe",
                    ))
                })
            },
            disable_recorder: {
                let recorder_off = recorder_off.clone();
                Arc::new(move |state_dir: &Path| {
                    recorder_off.add(state_dir.to_path_buf());
                    answer(())
                })
            },
            compile_shaders: {
                let compiled = compiled.clone();
                Arc::new(move |_, target, _, _, _| {
                    compiled.add(target);
                    // The second time it works.
                    answer(if compiled.all().len() == 2 {
                        shaders(true, None, "Precompiled 12 shaders (0 failed)")
                    } else {
                        shaders(false, Some(true), "SCSKiller doesn't list this game")
                    })
                })
            },
            ..modules()
        },
        ..Options::default()
    });
    let end = t.next_end();
    t.run(UpgradeAction::ShadersCompile).await;
    assert_end(
        &end.await,
        FAILED,
        "Portal 2: SCSKiller doesn't list this game",
    );
    assert_eq!(ensured.all()[0], t.upgrades());
    assert_eq!(recorder_off.all(), [Path::new("C:\\Up\\SCSKiller\\data")]);
    let target = ShaderTarget {
        steam_app_id: Some("620".into()),
        install_dir: t.install_dir.clone(),
        title: "Portal 2".into(),
        exe_path: None,
    };
    assert_eq!(compiled.all()[0], target);
    let status = t.status().await;
    // A note, not a lock: a later SCSKiller scan or driver update can change the answer, so the row stays usable.
    assert_eq!(status.shaders.unavailable, None);
    assert_eq!(
        status.shaders.note.as_deref(),
        Some("SCSKiller doesn't list this game")
    );

    // Trying again works, and a successful run clears the note.
    let again = t.next_end();
    t.run(UpgradeAction::ShadersCompile).await;
    assert_eq!(again.await.state, DONE);
    let after = t.status().await;
    assert_eq!(after.shaders.note, None);
    assert!(after.shaders.compiled_at.is_some());
    t.done().await;
}

fn millis(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso)
        .unwrap()
        .timestamp_millis()
}

#[tokio::test]
async fn remembers_when_the_shaders_were_precompiled() {
    let t = setup(Options {
        deps: Box::new(|deps| {
            deps.now = Some(Arc::new(|| millis("2026-11-19T10:00:00.000Z")));
        }),
        modules: UpgradeModules {
            latest_scs_killer: Arc::new(|_| answer(None)),
            disable_recorder: Arc::new(|_| answer(())),
            compile_shaders: Arc::new(|_, _, _, _, _| {
                answer(shaders(true, None, "Precompiled 4816 shaders (0 failed)"))
            }),
            ..modules()
        },
        ..Options::default()
    });
    let cli = t.upgrades().join("SCSKiller").join("current").join("cli");
    std::fs::create_dir_all(&cli).unwrap();
    std::fs::write(cli.join("scskiller.exe"), "").unwrap();
    let end = t.next_end();
    t.run(UpgradeAction::ShadersCompile).await;
    assert_end(
        &end.await,
        DONE,
        "Portal 2: Precompiled 4816 shaders (0 failed)",
    );
    assert_eq!(
        t.status().await.shaders.compiled_at.as_deref(),
        Some("2026-11-19T10:00:00.000Z")
    );
    t.done().await;
}

#[tokio::test]
async fn installs_opti_scaler_into_the_game_folder_for_the_graphics_card_with_the_signer_check() {
    let ensured: Seen<PathBuf> = Seen::default();
    let checked: Seen<(PathBuf, String, Option<String>)> = Seen::default();
    let installed: Seen<(PathBuf, PathBuf, InstallOptiScalerOptions)> = Seen::default();
    let verify_signer: super::service::VerifySignerFn = {
        let checked = checked.clone();
        Arc::new(move |path: &Path, signer: &str, company: Option<&str>| {
            checked.add((path.into(), signer.into(), company.map(Into::into)));
            async { true }.boxed()
        })
    };
    let t = setup(Options {
        gpus: vec![arc_b580()],
        deps: Box::new(move |deps| deps.verify_signer = verify_signer),
        modules: UpgradeModules {
            scan_dlls: scan_finds(vec![found_dll(
                UpscalerDllKind::Xess,
                "bin\\libxess.dll",
                Some("1.3.0.28"),
                false,
            )]),
            pick_exe_dir: Arc::new(|dir: &Path, _| answer(Some(dir.join("bin")))),
            latest_opti_scaler: Arc::new(|_| {
                answer(Some(OptiScalerRelease {
                    version: "0.9.5".into(),
                    url: "https://github.com/optiscaler/OptiScaler/releases/download/v0.9.5/o.7z"
                        .into(),
                    size: 10,
                    sha256: Some("c".repeat(64)),
                    file_name: "Optiscaler_0.9.5.7z".into(),
                }))
            }),
            ensure_opti_scaler: {
                let ensured = ensured.clone();
                Arc::new(move |_, cache_dir: &Path, deps| {
                    ensured.add(cache_dir.to_path_buf());
                    async move {
                        // PORT-NOTE: the check handed over is wrapped (it may fail there), so it is called instead of
                        // compared with the service's.
                        let verify = deps.verify_signer.expect("the signer check is handed over");
                        assert!(verify(Path::new("x.dll"), "AMD", Some("Intel")).await?);
                        Ok(PathBuf::from("C:\\Up\\OptiScaler\\OptiScaler-0.9.5"))
                    }
                    .boxed()
                })
            },
            install_opti_scaler: {
                let installed = installed.clone();
                Arc::new(move |exe_dir: &Path, package_dir: &Path, options| {
                    installed.add((exe_dir.into(), package_dir.into(), options));
                    answer(OptiScalerStateInstalled {
                        rel_dir: "bin".into(),
                        as_name: "dxgi.dll".into(),
                        version: "0.9.5".into(),
                    })
                })
            },
            ..modules()
        },
        ..Options::default()
    });
    let end = t.next_end();
    t.run(UpgradeAction::OptiscalerInstall).await;
    assert_eq!(end.await.state, DONE);
    let last = t.progress.all().pop().unwrap();
    assert!(last.message.contains("OptiScaler 0.9.5"));
    assert_eq!(ensured.all()[0], t.upgrades().join("OptiScaler"));
    assert_eq!(
        checked.all(),
        [("x.dll".into(), "AMD".into(), Some("Intel".into()))]
    );
    let options = InstallOptiScalerOptions {
        gpu_vendor: GpuInfoVendor::Intel,
        version: "0.9.5".into(),
        install_dir: Some(t.install_dir.clone()),
    };
    assert_eq!(
        installed.all(),
        [(
            t.install_dir.join("bin"),
            PathBuf::from("C:\\Up\\OptiScaler\\OptiScaler-0.9.5"),
            options
        )]
    );
    t.done().await;
}

#[tokio::test]
async fn refuses_opti_scaler_for_a_game_without_upscaler_files() {
    let t = setup(Options::default());
    let end = t.next_end();
    t.run(UpgradeAction::OptiscalerInstall).await;
    let end = end.await;
    assert_eq!(end.state, FAILED);
    assert!(end.message.contains("needs DLSS"));
    t.done().await;
}

#[tokio::test]
async fn downloads_and_opens_dlss_aio_swapper_with_the_game_folder() {
    let ensured: Seen<PathBuf> = Seen::default();
    let opened: Seen<(PathBuf, PathBuf)> = Seen::default();
    let asked: Seen<String> = Seen::default();
    let is_running = {
        let asked = asked.clone();
        move |name: &str| {
            asked.add(name.to_string());
            async { false }.boxed()
        }
    };
    let t = setup(Options {
        deps: Box::new(move |deps| deps.is_process_running = Some(Arc::new(is_running))),
        modules: UpgradeModules {
            latest_aio_swapper: Arc::new(|_| {
                answer(Some(AioRelease {
                    version: "3.0.15".into(),
                    url: "https://github.com/machiavelli31/DLSS-AiO-Swapper/releases/download/v3.0.15/x.exe"
                        .into(),
                    size: Some(1),
                    sha256: Some("d".repeat(64)),
                    file_name: "DLSS-AiO-Swapper-3.0.15-portable.exe".into(),
                }))
            }),
            ensure_aio_swapper: {
                let ensured = ensured.clone();
                Arc::new(move |_, tools_dir: &Path, _| {
                    ensured.add(tools_dir.to_path_buf());
                    answer(PathBuf::from("C:\\Up\\DLSS-AiO-Swapper\\x.exe"))
                })
            },
            open_aio_swapper: {
                let opened = opened.clone();
                Arc::new(move |exe: &Path, dir: &Path, deps| {
                    opened.add((exe.to_path_buf(), dir.to_path_buf()));
                    async move {
                        let is_app_running = deps.is_app_running.expect("a check is handed over");
                        assert!(!is_app_running().await);
                        Ok(())
                    }
                    .boxed()
                })
            },
            ..modules()
        },
        ..Options::default()
    });
    let end = t.next_end();
    t.run(UpgradeAction::Dlss5Open).await;
    assert_end(&end.await, DONE, "DLSS AiO Swapper opened for Portal 2");
    assert_eq!(ensured.all()[0], t.upgrades());
    let exe = PathBuf::from("C:\\Up\\DLSS-AiO-Swapper\\x.exe");
    assert_eq!(opened.all(), [(exe, t.install_dir.clone())]);
    assert_eq!(asked.all(), ["x.exe"]);
    t.done().await;
}

#[tokio::test]
async fn puts_the_original_dlls_back_and_removes_opti_scaler() {
    let t = setup(Options {
        modules: UpgradeModules {
            restore_dlls: Arc::new(|_, _| {
                answer(RestoreDllsResult {
                    restored: vec!["a.dll".into(), "b.dll".into()],
                    failed: vec![],
                })
            }),
            remove_opti_scaler: Arc::new(|_| answer(vec![])),
            ..modules()
        },
        ..Options::default()
    });
    let end = t.next_end();
    t.run(UpgradeAction::DllsRestore).await;
    assert_end(&end.await, DONE, "Portal 2: 2 original files put back");
    let end = t.next_end();
    t.run(UpgradeAction::OptiscalerRemove).await;
    assert_end(&end.await, DONE, "Portal 2: OptiScaler removed");
    t.done().await;
}

// --- compress and uncompress that do not finish ---

fn uncompressed() -> Value {
    measure_value(60 * GB, 60 * GB, 0, 10, None)
}

/// Half the files compressed: compress_state_of reads this as 'partial' when no compression time is known.
fn half() -> Value {
    measure_value(60 * GB, 45 * GB, 5, 10, None)
}

/// Waits until the menu shows the folder as partly compressed, taking `on_disk`.
async fn shows_partial(t: &Harness, on_disk: i64) {
    wait_for("the folder is measured again", || async {
        state_on_disk(&t.status().await) == (CompressStateState::Partial, Some(on_disk))
    })
    .await;
}

#[tokio::test]
async fn a_stopped_compression_ends_at_once_is_not_saved_as_done_and_then_reads_as_partial() {
    let (folder, measure) = measure_switch(measures(uncompressed()));
    let (started, modules) = compress_until_stopped("Compression was stopped.");
    let t = setup(Options {
        measure,
        modules,
        ..Options::default()
    });
    assert_eq!(t.status().await.compress.state, CompressStateState::None);
    // The measure after the stop takes long (a huge game) until released.
    let gate = Gate::new();
    let waiting = gate.clone();
    *folder.lock() = Arc::new(move || waiting.wait());
    let end = t.next_end();
    t.run(XPRESS8K).await;
    wait_for("the compression runs", || async { started.count() > 0 }).await;
    t.cancel().await;
    // The job ends without waiting for the measure: the menu is usable again.
    assert_end(&end.await, FAILED, "Compression was stopped.");
    assert_eq!(t.status().await.busy, None);
    gate.release(half());
    shows_partial(&t, 45 * GB).await;
    // No compression time or algorithm was saved for the stopped run (the measure looked at every file).
    let last = t.measure_scripts().pop().unwrap();
    assert!(last.contains("$sinceMs = [double]0"));
    let facts = t.saved_facts().await;
    assert!(facts.is_object());
    assert_eq!(facts.get("compressedAt"), None);
    assert_eq!(facts.get("compressAlgorithm"), None);
}

#[tokio::test]
async fn a_stopped_uncompress_ends_without_waiting_for_the_measure() {
    let (folder, measure) = measure_switch(measures(half()));
    let t = setup(Options {
        measure,
        modules: UpgradeModules {
            uncompress_folder: Arc::new(|_, _, signal, _, _| {
                until_stopped(signal, "Uncompressing was stopped.")
            }),
            ..modules()
        },
        ..Options::default()
    });
    t.status().await;
    *folder.lock() = Arc::new(|| futures::future::pending().boxed());
    let end = t.next_end();
    t.run(UpgradeAction::Uncompress).await;
    t.cancel().await;
    assert_end(&end.await, FAILED, "Uncompressing was stopped.");
    // The job is gone although the measure never ends: another action can start.
    assert_eq!(t.status().await.busy, None);
    let next = t.next_end();
    t.run(UpgradeAction::DllsRestore).await;
    assert_eq!(next.await.state, DONE);
    t.done().await;
}

#[tokio::test]
async fn a_failed_compression_measures_again_so_the_menu_does_not_keep_the_state_from_before() {
    let (folder, measure) = measure_cell(uncompressed());
    let t = setup(Options {
        measure,
        modules: UpgradeModules {
            compress_folder: Arc::new(|_, _, _, _, _, _| {
                answer(outcome(false, "1 file could not be compressed."))
            }),
            ..modules()
        },
        ..Options::default()
    });
    assert_eq!(t.status().await.compress.state, CompressStateState::None);
    *folder.lock() = measure_value(60 * GB, 34 * GB, 9, 10, None);
    let end = t.next_end();
    t.run(XPRESS8K).await;
    assert_eq!(end.await.state, FAILED);
    shows_partial(&t, 34 * GB).await;
    t.done().await;
}

#[tokio::test]
async fn a_failed_uncompress_measures_again_too() {
    let (folder, measure) = measure_cell(measure_value(60 * GB, 30 * GB, 10, 10, None));
    let t = setup(Options {
        measure,
        modules: UpgradeModules {
            uncompress_folder: Arc::new(|_, _, _, _, _| {
                answer(outcome(false, "1 file could not be uncompressed."))
            }),
            ..modules()
        },
        ..Options::default()
    });
    assert_eq!(
        t.status().await.compress.state,
        CompressStateState::Compressed
    );
    *folder.lock() = measure_value(60 * GB, 59 * GB, 1, 10, None);
    let end = t.next_end();
    t.run(UpgradeAction::Uncompress).await;
    assert_eq!(end.await.state, FAILED);
    shows_partial(&t, 59 * GB).await;
    t.done().await;
}

// --- upgrades running while the game starts ---

#[tokio::test]
async fn still_reports_the_running_job_so_the_menu_keeps_stop_when_the_game_is_started_meanwhile() {
    let running = Arc::new(AtomicBool::new(false));
    let t = setup(Options {
        running: running.clone(),
        modules: compress_until_stopped("stopped").1,
        ..Options::default()
    });
    let end = t.next_end();
    t.run(XPRESS8K).await;
    running.store(true, Ordering::SeqCst);
    let status = t.status().await;
    assert_eq!(status.blocked.as_deref(), Some("Close the game first."));
    assert_eq!(status.busy, Some(UpgradeId::Compress));
    t.cancel().await;
    assert_eq!(end.await.state, FAILED);
    t.done().await;
}

/// Added by the port: `busy` is read after the graphics card and the facts, as in the original.
#[tokio::test]
async fn sees_an_action_that_starts_while_the_graphics_card_is_read_and_does_not_measure_meanwhile()
{
    let gate: Gate<()> = Gate::new();
    let slow = gate.clone();
    let (started, modules) = compress_until_stopped("stopped");
    let t = setup(Options {
        modules,
        deps: Box::new(move |deps| {
            let ps = deps.powershell.clone();
            deps.powershell = Arc::new(SlowGpuPs { ps, gate: slow });
        }),
        ..Options::default()
    });
    let end = t.next_end();
    // The status asks for the graphics card first; the compression starts before that answers.
    let (status, run, ()) = tokio::join!(t.status(), t.run(XPRESS8K), async {
        wait_for("the compression runs", || async { started.count() > 0 }).await;
        gate.release(());
    });
    assert_eq!(status.busy, Some(UpgradeId::Compress));
    assert_eq!(run.busy, Some(UpgradeId::Compress));
    assert!(t.measure_scripts().is_empty());
    t.cancel().await;
    assert_eq!(end.await.state, FAILED);
    t.done().await;
}

// --- DLL update with OptiScaler installed ---

/// A tiny fake Windows program file carrying a version resource with the given file version.
fn make_pe(version: &str) -> Vec<u8> {
    let parts: Vec<u32> = version.split('.').map(|n| n.parse().unwrap()).collect();
    let mut out = vec![0x11u8; 64];
    out[..2].copy_from_slice(b"MZ");
    out.extend("VS_VERSION_INFO".encode_utf16().flat_map(u16::to_le_bytes));
    out.extend([0u8; 2]);
    let mut fixed = [0u8; 52];
    fixed[0..4].copy_from_slice(&0xfeef_04bd_u32.to_le_bytes());
    fixed[4..8].copy_from_slice(&0x0001_0000_u32.to_le_bytes());
    fixed[8..12].copy_from_slice(&((parts[0] << 16) | parts[1]).to_le_bytes());
    fixed[12..16].copy_from_slice(&((parts[2] << 16) | parts[3]).to_le_bytes());
    out.extend(fixed);
    out.extend([0u8; 16]);
    out
}

/// Every file and folder under `dir` with its content, relative with forward slashes.
fn snapshot(dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path.strip_prefix(dir).unwrap().to_string_lossy();
            let rel = rel.replace('\\', "/");
            if entry.file_type().unwrap().is_dir() {
                out.insert(rel, "<dir>".to_string());
                folders.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                let text = base64::engine::general_purpose::STANDARD.encode(bytes);
                out.insert(rel, text);
            }
        }
    }
    out
}

#[tokio::test]
async fn leaves_opti_scaler_s_files_alone_so_remove_and_restore_put_the_folder_back_exactly() {
    let t = setup(Options {
        modules: UpgradeModules {
            latest_vendor_dlls: Arc::new(|_, _| {
                let xess = VendorDll {
                    kind: UpscalerDllKind::Xess,
                    file_name: "libxess.dll".into(),
                    version: "2.0.2.68".into(),
                    ..dlss_310()
                };
                answer(vendor_files([dlss_310(), xess]))
            }),
            // The checked official files (no network): written into the test's own cache folder.
            ensure_vendor_dll: Arc::new(|file: &VendorDll, cache_dir: &Path, _| {
                let folder = cache_dir.join(file.kind.as_str());
                std::fs::create_dir_all(&folder).unwrap();
                let path = folder.join(&file.file_name);
                std::fs::write(&path, make_pe(&file.version)).unwrap();
                answer(path)
            }),
            ..modules()
        },
        ..Options::default()
    });
    let game_file = |name: &str| t.install_dir.join(name);
    // A game shipping only DLSS.
    std::fs::write(game_file("Game.exe"), "exe").unwrap();
    std::fs::write(game_file("nvngx_dlss.dll"), make_pe("3.5.10.0")).unwrap();
    let original = snapshot(&t.install_dir);

    // OptiScaler for an AMD card adds its own (older) XeSS file.
    let pkg = t.root.path().join("pkg");
    std::fs::create_dir(&pkg).unwrap();
    std::fs::write(pkg.join("OptiScaler.dll"), "optiscaler").unwrap();
    std::fs::write(pkg.join("libxess.dll"), make_pe("1.3.0.0")).unwrap();
    let options = InstallOptiScalerOptions {
        gpu_vendor: GpuInfoVendor::Amd,
        version: "0.9.5".into(),
        install_dir: Some(t.install_dir.clone()),
    };
    install_opti_scaler(&t.install_dir, &pkg, options, None)
        .await
        .unwrap();
    let read = |name: &str| std::fs::read(game_file(name)).unwrap();
    assert_eq!(read("libxess.dll"), make_pe("1.3.0.0"));

    // The update offers and replaces only the game's own DLSS file.
    assert!(t.status().await.dlls.updatable);
    let end = t.next_end();
    t.run(UpgradeAction::DllsUpdate).await;
    assert_end(&end.await, DONE, "Portal 2: DLSS 3.5.10 → 310.9.16");
    assert_eq!(read("libxess.dll"), make_pe("1.3.0.0"));
    assert_eq!(read("nvngx_dlss.dll"), make_pe("310.9.16.0"));
    // Nothing left to update: OptiScaler's XeSS file is not offered.
    assert!(!t.status().await.dlls.updatable);

    let end = t.next_end();
    t.run(UpgradeAction::OptiscalerRemove).await;
    assert_end(&end.await, DONE, "Portal 2: OptiScaler removed");
    let end = t.next_end();
    t.run(UpgradeAction::DllsRestore).await;
    assert_eq!(end.await.state, DONE);
    assert_eq!(snapshot(&t.install_dir), original);
    t.done().await;
}

#[derive(Debug, Clone, PartialEq)]
struct Rel(&'static str);

impl HasRelPath for Rel {
    fn rel_path(&self) -> &str {
        self.0
    }
}

#[test]
fn leaves_out_the_files_opti_scaler_lists_by_either_slash_and_any_letter_case() {
    let found = [Rel("Bin\\LIBXESS.dll"), Rel("Bin\\nvngx_dlss.dll")];
    assert_eq!(
        not_opti_scalers(&found, &["bin/libxess.dll"]),
        [Rel("Bin\\nvngx_dlss.dll")]
    );
    assert_eq!(not_opti_scalers::<_, &str>(&found, &[]), found);
}

// --- signatures ---

#[test]
fn parses_certificate_subjects_quoted_values_included() {
    let parts = [
        ("CN", "NVIDIA Corporation"),
        ("O", "Big, Inc."),
        ("C", "US"),
    ]
    .map(|(key, value)| (key.to_string(), value.to_string()));
    assert_eq!(
        parse_subject("CN=NVIDIA Corporation, O=\"Big, Inc.\", C=US"),
        parts
    );
}

#[test]
fn accepts_the_pinned_signers_and_refuses_anything_else() {
    let matches = |result: Value, signer: &str, company: Option<&str>| {
        signature_matches(Some(&result), signer, company)
    };
    let nvidia =
        "CN=NVIDIA Corporation, OU=1005bk6, O=NVIDIA Corporation, L=Santa Clara, S=California, C=US";
    let valid = json!({ "status": "Valid", "subject": nvidia });
    assert!(matches(valid.clone(), "NVIDIA Corporation", None));
    let not_signed = json!({ "status": "NotSigned", "subject": nvidia });
    assert!(!matches(not_signed, "NVIDIA Corporation", None));
    assert!(!matches(valid, "Intel Corporation", None));
    assert!(matches(
        json!({
            "status": "Valid",
            "subject": "CN=Advanced Micro Devices, O=Advanced Micro Devices, C=US"
        }),
        "Advanced Micro Devices, Inc.",
        None
    ));
    let whcp =
        "CN=Microsoft Windows Hardware Compatibility Publisher, O=Microsoft Corporation, C=US";
    let signer = "Microsoft Windows Hardware Compatibility Publisher";
    let by = |company: &str| json!({ "status": "Valid", "subject": whcp, "company": company });
    let intel = Some("Intel Corporation");
    assert!(matches(by("Intel Corporation"), signer, intel));
    assert!(!matches(by("Someone"), signer, intel));
    assert!(!signature_matches(None, "NVIDIA Corporation", None));
    assert!(!matches(Value::Null, "NVIDIA Corporation", None));
}

#[test]
fn passes_the_path_single_quoted_with_its_quotes_doubled() {
    let script = signature_script("C:\\Games\\Tom's Game\\x.dll");
    assert!(script.contains("-LiteralPath 'C:\\Games\\Tom''s Game\\x.dll'"));
}

// --- formatting ---

#[test]
fn writes_sizes_and_versions_as_the_player_reads_them() {
    assert_eq!(format_size(gb(41.2)), "41.2 GB");
    assert_eq!(format_size(300 << 20), "300 MB");
    assert_eq!(
        display_version(UpscalerDllKind::Dlss, "310.9.16.0"),
        "310.9.16"
    );
    assert_eq!(
        display_version(UpscalerDllKind::Xess, "2.0.2.68"),
        "2.0.2.68"
    );
}

// --- newest vendor versions ---

/// The service with a clock the test moves and an NVIDIA that can be down: (harness, clock, NVIDIA is down, lookups).
fn vendor_lookups(down: bool) -> (Harness, Arc<AtomicI64>, Arc<AtomicBool>, Calls) {
    let clock = Arc::new(AtomicI64::new(millis("2026-11-19T10:00:00Z")));
    let nvidia_down = Arc::new(AtomicBool::new(down));
    let lookups = Calls::default();
    let (now, is_down, counted) = (clock.clone(), nvidia_down.clone(), lookups.clone());
    let t = setup(Options {
        modules: UpgradeModules {
            scan_dlls: dlss_found(),
            latest_vendor_dlls: Arc::new(move |_, on_vendor_failed| {
                counted.add();
                if !is_down.load(Ordering::SeqCst) {
                    return answer(vendor_files([dlss_310(), xess_2()]));
                }
                on_vendor_failed(DllVendor::Nvidia, &anyhow!("rate limited"));
                answer(vendor_files([xess_2()]))
            }),
            ..modules()
        },
        deps: Box::new(move |deps| {
            deps.now = Some(Arc::new(move || now.load(Ordering::SeqCst)));
        }),
        ..Options::default()
    });
    (t, clock, nvidia_down, lookups)
}

#[tokio::test]
async fn asks_again_soon_when_a_vendor_could_not_be_reached_instead_of_keeping_the_partial_answer_for_12_hours(
) {
    let (t, clock, nvidia_down, lookups) = vendor_lookups(true);
    assert_eq!(t.status().await.dlls.latest, latest_dlss(None));
    clock.fetch_add(MINUTE, Ordering::SeqCst);
    t.status().await;
    assert_eq!(lookups.count(), 1);
    // Some minutes later NVIDIA is asked again (a complete answer would be kept for 12 hours).
    nvidia_down.store(false, Ordering::SeqCst);
    clock.fetch_add(10 * MINUTE, Ordering::SeqCst);
    wait_for("NVIDIA's version is shown", || async {
        t.status().await.dlls.latest == latest_dlss(Some("310.9.16.0"))
    })
    .await;
    assert_eq!(lookups.count(), 2);
    // The complete answer is kept.
    clock.fetch_add(60 * MINUTE, Ordering::SeqCst);
    t.status().await;
    assert_eq!(lookups.count(), 2);
    t.done().await;
}

#[tokio::test]
async fn keeps_a_vendor_s_last_files_when_only_that_vendor_fails_the_next_time() {
    let (t, clock, nvidia_down, lookups) = vendor_lookups(false);
    let newest = latest_dlss(Some("310.9.16.0"));
    assert_eq!(t.status().await.dlls.latest, newest);
    nvidia_down.store(true, Ordering::SeqCst);
    clock.fetch_add(13 * 60 * MINUTE, Ordering::SeqCst);
    t.status().await;
    wait_for("a second lookup", || async { lookups.count() == 2 }).await;
    assert_eq!(t.status().await.dlls.latest, newest);
    t.done().await;
}

// --- the DLL row summary ---

#[test]
fn sums_up_each_kind_with_display_versions_only_the_game_s_own_files_count_as_updatable() {
    use UpscalerDllKind::{Dlss, FsrDx12, Xell, Xess};
    let found = vec![
        found_dll(Dlss, "a\\nvngx_dlss.dll", Some("3.5.10.0"), false),
        found_dll(Dlss, "b\\nvngx_dlss.dll", Some("310.9.16.0"), true),
        found_dll(
            FsrDx12,
            "amd_fidelityfx_dx12.dll",
            Some("1.0.1.37507"),
            false,
        ),
        found_dll(Xess, "opti\\libxess.dll", Some("1.3.0.28"), false),
        found_dll(Xell, "libxell.dll", None, false),
    ];
    let mut own = found.clone();
    own.retain(|f| !f.rel_path.starts_with("opti"));
    let fsr = VendorDll {
        kind: FsrDx12,
        version: "1.0.1.41314".into(),
        ..dlss_310()
    };
    let summary = |kind, version: Option<&str>, latest: Option<&str>, updatable| DllKindSummary {
        kind,
        version: version.map(Into::into),
        latest: latest.map(Into::into),
        updatable,
    };
    assert_eq!(
        dll_kind_summaries(&found, &own, &vendor_files([dlss_310(), fsr, xess_2()])),
        [
            summary(Dlss, Some("3.5.10"), Some("310.9.16"), true),
            summary(FsrDx12, Some("3.1.1"), Some("3.1.4"), true),
            // OptiScaler's file: never updated by the DLL update.
            summary(Xess, Some("1.3.0.28"), Some("2.0.2.68"), false),
            summary(Xell, None, None, false),
        ]
    );
}

// --- measures and compression ---

#[tokio::test]
async fn never_keeps_a_measure_that_started_before_a_compression_even_when_the_compression_throws()
{
    let (old_measure, compression) = (Gate::new(), Gate::<anyhow::Error>::new());
    let started = Calls::default();
    let waiting = old_measure.clone();
    let (folder, measure) = measure_switch(Arc::new(move || waiting.wait()));
    let t = setup(Options {
        measure,
        modules: UpgradeModules {
            compress_folder: {
                let (started, compression) = (started.clone(), compression.clone());
                Arc::new(move |_, _, _, _, _, _| {
                    started.add();
                    compression.wait().map(Err).boxed()
                })
            },
            ..modules()
        },
        deps: Box::new(|deps| deps.measure_wait_ms = Some(10)),
        ..Options::default()
    });
    // A slow measure starts with the menu, then the player compresses.
    t.status().await;
    let end = t.next_end();
    t.run(XPRESS8K).await;
    wait_for("the compression runs", || async { started.count() > 0 }).await;
    // The old measure ends part way through with the numbers from before, then compact.exe fails.
    *folder.lock() = measures(half());
    old_measure.release(uncompressed());
    compression.release(anyhow!("compact.exe could not be started"));
    assert_eq!(end.await.state, FAILED);
    // The folder is measured again: the stale numbers were not kept.
    shows_partial(&t, 45 * GB).await;
    t.done().await;
}

// --- folder walks of the status ---

#[tokio::test]
async fn answers_within_the_time_limit_with_anti_cheat_unknown_then_keeps_the_walk_for_next_time() {
    let gate: Gate<AntiCheatScan> = Gate::new();
    // Nothing found, at once: after the first walk was released.
    let nothing_found = Arc::new(AtomicBool::new(false));
    let (anti_cheat_walks, dll_walks) = (Calls::default(), Calls::default());
    let t = setup(Options {
        modules: UpgradeModules {
            scan_anti_cheat: {
                let (walks, gate) = (anti_cheat_walks.clone(), gate.clone());
                let nothing_found = nothing_found.clone();
                Arc::new(move |_| {
                    walks.add();
                    if nothing_found.load(Ordering::SeqCst) {
                        return answer(AntiCheatScan {
                            names: vec![],
                            complete: true,
                        });
                    }
                    gate.wait().map(Ok).boxed()
                })
            },
            scan_dlls: {
                let walks = dll_walks.clone();
                Arc::new(move |_| {
                    walks.add();
                    answer(vec![])
                })
            },
            ..modules()
        },
        deps: Box::new(|deps| deps.scan_wait_ms = Some(30)),
        ..Options::default()
    });
    let started = Instant::now();
    let first = t.status().await;
    assert!(started.elapsed() < Duration::from_millis(2000));
    // Not checked in time: unknown, so the ban warning still shows.
    assert_eq!(first.risk.anti_cheat, [anti_cheat_unknown()]);
    gate.release(AntiCheatScan {
        names: vec!["BattlEye".into()],
        complete: true,
    });
    wait_for("the walk's answer is shown", || async {
        t.status().await.risk.anti_cheat == ["BattlEye"]
    })
    .await;
    // Kept: the folder was walked once for each part.
    assert_eq!(anti_cheat_walks.count(), 1);
    assert_eq!(dll_walks.count(), 1);

    // An action on the game drops what was kept: the next status walks again.
    nothing_found.store(true, Ordering::SeqCst);
    let end = t.next_end();
    t.run(UpgradeAction::DllsRestore).await;
    end.await;
    // BattlEye was dropped: the folder was walked again after the action.
    assert!(t.status().await.risk.anti_cheat.is_empty());
    assert!(anti_cheat_walks.count() > 1);
    t.done().await;
}

// --- progress while an upgrade runs ---

#[tokio::test]
async fn sends_the_last_running_line_held_back_by_the_throttle_even_when_the_action_then_pauses() {
    let t = setup(Options {
        modules: UpgradeModules {
            compress_folder: Arc::new(|_, _, on_progress, signal, _, _| {
                for (progress, message) in [(0.1, "Compressing 10%"), (0.2, "Compressing 20%")] {
                    on_progress(CompressProgressReport {
                        progress: Some(progress),
                        message: message.into(),
                    });
                }
                until_stopped(signal, "stopped")
            }),
            ..modules()
        },
        ..Options::default()
    });
    let end = t.next_end();
    t.run(XPRESS8K).await;
    wait_for("the held line is sent", || async {
        t.progress.all().last().is_some_and(|p| {
            p.state == UpgradeProgressState::Running
                && p.progress == Some(0.2)
                && p.message == "Compressing 20%"
        })
    })
    .await;
    t.cancel().await;
    end.await;
    t.done().await;
}

#[tokio::test]
async fn tells_which_upgrade_runs_for_a_game_play_peer_party_and_deleting_wait_for_it() {
    let t = setup(Options {
        modules: compress_until_stopped("stopped").1,
        ..Options::default()
    });
    assert_eq!(t.service.busy_for(&t.game.id), None);
    let end = t.next_end();
    t.run(XPRESS8K).await;
    assert_eq!(t.service.busy_for(&t.game.id), Some(UpgradeId::Compress));
    t.cancel().await;
    end.await;
    assert_eq!(t.service.busy_for(&t.game.id), None);
    t.done().await;
}
