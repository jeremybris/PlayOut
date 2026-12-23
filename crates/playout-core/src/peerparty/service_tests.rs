//! Port of `src/main/peerparty/service.test.ts`.
//!
//! PORT-NOTE: the TS tests changed `deps` after the service was made (`deps.probe = …`, `deps.offlineMode = …`);
//! here the dependencies read the fixture's `Knobs`, the library and the launcher, which the tests change instead.
//! The paths are Windows paths (`D:\Games\Thing`), as in the original; the tests that compare a launch option's
//! program with the game's folder need Windows' path rules (as the TS ones needed Node's on Windows) and run there
//! only.
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use parking_lot::Mutex;
use playout_shared::peerparty::{
    OfflinePlayOutcome, PeerPartyMode, PeerPartyPlayOptions,
    PeerPartyService as PeerPartyServiceId, PeerPartySessionMode,
};
use playout_shared::types::{
    Game, LaunchError, LaunchErrorKind, LaunchResult, PlayOutEvent, RemoteGameInfo,
};
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::eligibility::PeerPartyProbe;
use super::exe::{ExeDirEntry, ExeIo};
use super::launch::ProcessEnv;
use super::offline_release::OFFLINE_RELEASE_URL;
use super::release::RELEASES_URL;
use super::service::{
    create_peer_party_service, AntiCheatProbe, AntiCheatProbeFn, CloseGentlyFn, PeerPartyIo,
    PeerPartyLibrary, PeerPartyService, PeerPartyServiceDeps, PeerPartySpawnOptions,
    PlayOfflineOptions, ProbeFn, ProcessesFn, RefreshOfflineOptions, SignalFn,
};
use crate::events::EventBus;
use crate::launcher::launcher::SpawnError;
use crate::launcher::process_monitor::ProcessInfo;
use crate::launcher::types::{
    BeforeGameLaunchFn, BeforeGameLaunchOptions, ChildProcess, LaunchOptions, LaunchedOption,
    LauncherService, RunningGame, TrackOptions,
};
use crate::logger::Logger;
use crate::metadata_cloud::github::{Fetch, FetchRequest, FetchResponse};

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

fn exe_bytes() -> Vec<u8> {
    let mut bytes = b"MZ".to_vec();
    bytes.extend(std::iter::repeat(1u8).take(300));
    bytes
}

fn elf_bytes() -> Vec<u8> {
    let mut bytes = vec![0x7f, 0x45, 0x4c, 0x46];
    bytes.extend(std::iter::repeat(1u8).take(64));
    bytes
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn make_game(overrides: Value) -> Game {
    let mut value = json!({
        "id": "epic:thing",
        "source": "epic",
        "externalId": "thing",
        "platformId": "windows",
        "title": "Thing",
        "sortTitle": "thing",
        "installed": true,
        "installDir": "D:\\Games\\Thing",
        "launch": { "kind": "uri", "uri": "com.epicgames.launcher://apps/thing" },
        "tracking": { "mode": "installDir", "installDir": "D:\\Games\\Thing" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": { "steamTags": { "tags": ["Online Co-Op"] } },
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    merge(&mut value, &overrides);
    serde_json::from_value(value).expect("a game")
}

/// `{ ...base, ...overrides }`.
fn merge(base: &mut Value, overrides: &Value) {
    if let (Some(base), Some(overrides)) = (base.as_object_mut(), overrides.as_object()) {
        for (key, value) in overrides {
            base.insert(key.clone(), value.clone());
        }
    }
}

/// A fetch from the answers `route` gives by URL.
fn fetch_of(route: impl Fn(&str) -> FetchResponse + Send + Sync + 'static) -> Fetch {
    Arc::new(move |request: FetchRequest| {
        let answer = route(&request.url);
        async move { anyhow::Ok(answer) }.boxed()
    })
}

/// What the fake GitHub answers for PeerParty's own release (Windows).
fn github_answer(url: &str) -> FetchResponse {
    let exe = exe_bytes();
    if url == RELEASES_URL {
        return FetchResponse::new(
            200,
            json!([
                {
                    "tag_name": "v2.0.0-beta.1",
                    "assets": [
                        {
                            "name": "peerparty.exe",
                            "browser_download_url": "https://dl/x.exe",
                            "size": exe.len()
                        },
                        {
                            "name": "peerparty.exe.sha256",
                            "browser_download_url": "https://dl/x.sha256",
                            "size": 80
                        }
                    ]
                }
            ])
            .to_string(),
        );
    }
    if url.ends_with(".sha256") {
        return FetchResponse::new(200, format!("{}  peerparty.exe", sha(&exe)));
    }
    FetchResponse::new(200, exe)
}

fn github() -> Fetch {
    fetch_of(github_answer)
}

/// What the fake GitHub answers for PeerParty's Linux release.
fn linux_release() -> Fetch {
    fetch_of(|url| {
        let elf = elf_bytes();
        if url == RELEASES_URL {
            return FetchResponse::new(
                200,
                json!([
                    {
                        "tag_name": "v2.0.0-beta.1",
                        "assets": [
                            {
                                "name": "PeerParty-Linux-SteamOS.AppImage",
                                "browser_download_url": "https://dl/PeerParty-Linux-SteamOS.AppImage",
                                "size": elf.len(),
                                "digest": format!("sha256:{}", sha(&elf))
                            }
                        ]
                    }
                ])
                .to_string(),
            );
        }
        FetchResponse::new(200, elf)
    })
}

/// GitHub with the fork's nightly release too (the same bytes, so the same checksum).
fn with_nightly(base: Fetch, status: Option<u16>) -> Fetch {
    Arc::new(move |request: FetchRequest| {
        if request.url == OFFLINE_RELEASE_URL {
            let answer = match status {
                Some(status) => FetchResponse::new(status, "{}"),
                None => FetchResponse::new(
                    200,
                    json!({
                        "tag_name": "nightly",
                        "name": "PeerParty Nightly (111f72c)",
                        "assets": [
                            {
                                "name": "peerparty.exe",
                                "browser_download_url": "https://dl/offline.exe",
                                "size": exe_bytes().len()
                            },
                            {
                                "name": "peerparty.exe.sha256",
                                "browser_download_url": "https://dl/offline.sha256",
                                "size": 80
                            }
                        ]
                    })
                    .to_string(),
                ),
            };
            return async move { anyhow::Ok(answer) }.boxed();
        }
        base(request)
    })
}

struct Spawned {
    file: String,
    args: Vec<String>,
    env: ProcessEnv,
    child: ChildProcess,
}

type SpawnedList = Arc<Mutex<Vec<Spawned>>>;
type Emitted = Arc<Mutex<Vec<PlayOutEvent>>>;

/// `child.exitWith(code)` of the spawn at `index` (negative: from the end).
fn exit_with(spawned: &SpawnedList, index: isize, code: i32) {
    let list = spawned.lock();
    let at = if index < 0 {
        list.len() - index.unsigned_abs()
    } else {
        index as usize
    };
    list[at].child.emit_exit(Some(code), None);
}

struct FakeLibrary {
    games: Mutex<Vec<Game>>,
}

impl FakeLibrary {
    fn get(&self, id: &str) -> Game {
        self.games
            .lock()
            .iter()
            .find(|g| g.id == id)
            .cloned()
            .expect("the game")
    }

    fn add(&self, game: Game) {
        self.games.lock().push(game);
    }

    /// `Object.assign(game, fields)`.
    fn patch(&self, id: &str, fields: Value) {
        let mut games = self.games.lock();
        let game = games.iter_mut().find(|g| g.id == id).expect("the game");
        let mut value = serde_json::to_value(&*game).expect("game json");
        merge(&mut value, &fields);
        *game = serde_json::from_value(value).expect("a game");
    }
}

impl PeerPartyLibrary for FakeLibrary {
    fn get_game(&self, id: &str) -> Option<Game> {
        self.games.lock().iter().find(|g| g.id == id).cloned()
    }

    fn games(&self) -> Vec<Game> {
        self.games.lock().clone()
    }
}

type LaunchFn = Arc<dyn Fn(&Game, Option<LaunchOptions>) -> LaunchResult + Send + Sync>;

#[derive(Default)]
struct FakeLauncher {
    running: Mutex<Option<RunningGame>>,
    tracked: Mutex<Vec<(Game, ChildProcess, Option<TrackOptions>)>>,
    stopped: Mutex<Vec<String>>,
    launch: Mutex<Option<LaunchFn>>,
    launched: Mutex<Vec<(Game, Option<LaunchOptions>)>>,
}

#[async_trait]
impl LauncherService for FakeLauncher {
    async fn launch(&self, game: &Game, options: Option<LaunchOptions>) -> LaunchResult {
        self.launched.lock().push((game.clone(), options.clone()));
        let launch = self.launch.lock().clone();
        match launch {
            Some(launch) => launch(game, options),
            None => LaunchResult {
                ok: false,
                error: None,
                started_at: None,
            },
        }
    }

    fn running(&self) -> Option<RunningGame> {
        self.running.lock().clone()
    }

    fn track(&self, game: &Game, child: ChildProcess, options: Option<TrackOptions>) {
        self.tracked.lock().push((game.clone(), child, options));
    }

    async fn stop(&self, game_id: &str) -> bool {
        self.stopped.lock().push(game_id.to_string());
        true
    }

    fn dispose(&self) {}
}

/// What the TS tests set on `deps` after the service was made.
#[derive(Default)]
struct Knobs {
    offline_mode: AtomicBool,
    probe: Mutex<Option<ProbeFn>>,
    launch_blocked: Mutex<Option<String>>,
    before_game_launch: Mutex<Option<BeforeGameLaunchFn>>,
    opened: Mutex<Vec<String>>,
    on_open: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

#[derive(Default)]
struct Options {
    probe: Option<PeerPartyProbe>,
    stderr: Option<&'static str>,
    processes: Option<ProcessesFn>,
    probe_anti_cheat: Option<AntiCheatProbeFn>,
    fetch: Option<Fetch>,
    exe_io: Option<Arc<dyn ExeIo>>,
    platform: Option<&'static str>,
    close_gently: Option<CloseGentlyFn>,
    signal: Option<SignalFn>,
    /// The spawn fails with this error code.
    spawn_error: Option<&'static str>,
    /// The list the spawns are noted in (for a seam that needs it before the fixture exists).
    spawned: Option<SpawnedList>,
}

struct Fixture {
    service: Arc<PeerPartyService>,
    library: Arc<FakeLibrary>,
    launcher: Arc<FakeLauncher>,
    knobs: Arc<Knobs>,
    emitted: Emitted,
    spawned: SpawnedList,
    user_data: PathBuf,
    game: Game,
    other: Game,
    _scratch: TempDir,
}

fn probe(
    anti_cheat: &[&str],
    complete: bool,
    exe: Option<&str>,
    services: &[PeerPartyServiceId],
) -> PeerPartyProbe {
    PeerPartyProbe {
        anti_cheat: anti_cheat.iter().map(|s| s.to_string()).collect(),
        anti_cheat_complete: complete,
        anti_cheat_error: None,
        exe: exe.map(str::to_string),
        services: services.to_vec(),
        sdk_complete: None,
    }
}

fn default_probe() -> PeerPartyProbe {
    probe(
        &[],
        true,
        Some("D:\\Games\\Thing\\Thing.exe"),
        &[PeerPartyServiceId::Eos],
    )
}

fn process(pid: u32, name: &str, path: Option<&str>) -> ProcessInfo {
    ProcessInfo {
        pid,
        parent_pid: None,
        name: name.to_string(),
        path: path.map(str::to_string),
        session_id: 1,
        created_at: None,
    }
}

fn processes_of(list: Vec<ProcessInfo>) -> ProcessesFn {
    Arc::new(move || {
        let list = list.clone();
        async move { anyhow::Ok(list) }.boxed()
    })
}

/// A process list the test changes while the service runs.
fn live_processes(list: &Arc<Mutex<Vec<ProcessInfo>>>) -> ProcessesFn {
    let list = Arc::clone(list);
    Arc::new(move || {
        let now = list.lock().clone();
        async move { anyhow::Ok(now) }.boxed()
    })
}

fn setup(options: Options) -> Fixture {
    let scratch = tempfile::Builder::new()
        .prefix("playout-pp-service-")
        .tempdir()
        .expect("a scratch folder");
    let user_data = scratch.path().to_path_buf();
    let emitted: Emitted = Arc::new(Mutex::new(Vec::new()));
    let events = {
        let emitted = Arc::clone(&emitted);
        EventBus::with_broadcast(move |_channel, event| emitted.lock().push(event.clone()))
    };
    let spawned: SpawnedList = options.spawned.clone().unwrap_or_default();
    let spawn = {
        let spawned = Arc::clone(&spawned);
        let stderr = options.stderr;
        let spawn_error = options.spawn_error;
        Arc::new(
            move |file: &str, args: &[String], mut opts: PeerPartySpawnOptions| {
                if let Some(code) = spawn_error {
                    return Err(SpawnError::new(code, "spawn failed"));
                }
                let mut list = spawned.lock();
                let child = ChildProcess::new(Some(5000 + list.len() as u32));
                if let (Some(file), Some(text)) = (opts.stderr.as_mut(), stderr) {
                    file.write_all(text.as_bytes()).expect("the launch log");
                }
                list.push(Spawned {
                    file: file.to_string(),
                    args: args.to_vec(),
                    env: opts.env.clone(),
                    child: child.clone(),
                });
                Ok(child)
            },
        )
    };
    let game = make_game(json!({}));
    let other = make_game(json!({
        "id": "epic:other",
        "title": "Other",
        "installDir": "D:\\Games\\Other"
    }));
    let library = Arc::new(FakeLibrary {
        games: Mutex::new(vec![game.clone(), other.clone()]),
    });
    let launcher = Arc::new(FakeLauncher::default());
    let knobs = Arc::new(Knobs::default());
    let scanned = options.probe.clone().unwrap_or_else(default_probe);
    let deps = PeerPartyServiceDeps {
        library: library.clone(),
        launcher: launcher.clone(),
        platform: Some(options.platform.unwrap_or("win32").to_string()),
        close_gently: options.close_gently.clone(),
        signal: options.signal.clone(),
        events,
        log: Logger::silent(),
        user_data: user_data.clone(),
        processes: options
            .processes
            .clone()
            .unwrap_or_else(|| processes_of(vec![process(1, "steam.exe", None)])),
        open_external: {
            let knobs = Arc::clone(&knobs);
            Arc::new(move |url: &str| {
                knobs.opened.lock().push(url.to_string());
                if let Some(on_open) = knobs.on_open.lock().clone() {
                    on_open();
                }
                async { anyhow::Ok(()) }.boxed()
            })
        },
        fetch: Some(options.fetch.clone().unwrap_or_else(github)),
        spawn: Some(spawn),
        sleep: Some(Arc::new(|_ms: u64| async {}.boxed())),
        probe_anti_cheat: options.probe_anti_cheat.clone(),
        io: options.exe_io.clone().map(|exe| PeerPartyIo {
            fs: None,
            exe: Some(exe),
        }),
        probe: Some({
            let knobs = Arc::clone(&knobs);
            Arc::new(move |game: &Game| {
                let replaced = knobs.probe.lock().clone();
                match replaced {
                    Some(probe) => probe(game),
                    None => {
                        let scanned = scanned.clone();
                        async move { anyhow::Ok(scanned) }.boxed()
                    }
                }
            })
        }),
        launch_blocked: Some({
            let knobs = Arc::clone(&knobs);
            Arc::new(move |_game: &Game| knobs.launch_blocked.lock().clone())
        }),
        offline_mode: Some({
            let knobs = Arc::clone(&knobs);
            Arc::new(move || knobs.offline_mode.load(Ordering::SeqCst))
        }),
        before_game_launch: Some({
            let knobs = Arc::clone(&knobs);
            Arc::new(
                move |game: &Game,
                      context: BeforeGameLaunchOptions|
                      -> BoxFuture<'static, Option<LaunchError>> {
                    let hook = knobs.before_game_launch.lock().clone();
                    match hook {
                        Some(hook) => hook(game, context),
                        None => async { None }.boxed(),
                    }
                },
            )
        }),
    };
    let service = Arc::new(create_peer_party_service(deps));
    Fixture {
        service,
        library,
        launcher,
        knobs,
        emitted,
        spawned,
        user_data,
        game,
        other,
        _scratch: scratch,
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// Waits until `check` gives a value (the scan and the exit check read files, which takes a few turns).
async fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    for _ in 0..4000 {
        if let Some(value) = check() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("no {what} yet");
}

/// The payloads of every `name` event sent so far.
fn payloads(emitted: &Emitted, name: &str) -> Vec<Value> {
    emitted
        .lock()
        .iter()
        .filter(|event| event.name().as_str() == name)
        .map(|event| event.payload_json().expect("a payload"))
        .collect()
}

/// Waits until an event was sent: its first payload.
async fn sent_event(emitted: &Emitted, name: &str) -> Value {
    wait_for(name, || payloads(emitted, name).into_iter().next()).await
}

fn last_event(emitted: &Emitted) -> (String, Value) {
    let list = emitted.lock();
    let event = list.last().expect("an event");
    (
        event.name().as_str().to_string(),
        event.payload_json().expect("a payload"),
    )
}

fn phases(emitted: &Emitted) -> Vec<String> {
    payloads(emitted, "peerparty:progress")
        .iter()
        .map(|p| p["phase"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn json_of<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("json")
}

fn error_message(result: &LaunchResult) -> String {
    result
        .error
        .as_ref()
        .map(|error| error.message.clone())
        .unwrap_or_default()
}

fn matches(pattern: &str, text: &str) -> bool {
    Regex::new(pattern).expect("a pattern").is_match(text)
}

fn split(pads: i64) -> Option<PeerPartyPlayOptions> {
    Some(PeerPartyPlayOptions {
        mode: PeerPartyMode::Split,
        pads: Some(pads),
    })
}

fn lan() -> Option<PeerPartyPlayOptions> {
    Some(PeerPartyPlayOptions {
        mode: PeerPartyMode::Lan,
        pads: None,
    })
}

/// `expect(deps.launcher.track).toHaveBeenCalledWith(game, spawned[index].child, { handoffDir, reason, launched })`.
fn assert_tracked(
    fx: &Fixture,
    index: usize,
    game_id: &str,
    handoff_dir: &str,
    reason: &str,
    option_id: &str,
    exe: Option<&str>,
) {
    let tracked = fx.launcher.tracked.lock();
    let (game, child, options) = &tracked[index];
    assert_eq!(game, &fx.library.get(game_id));
    assert!(child.same(&fx.spawned.lock()[index].child));
    assert_eq!(
        options,
        &Some(TrackOptions {
            handoff_dir: Some(PathBuf::from(handoff_dir)),
            reason: Some(reason.to_string()),
            launched: Some(LaunchedOption {
                option_id: option_id.to_string(),
                exe: exe.map(str::to_string),
            }),
        })
    );
}

/// An ExeIo from what `is_file` answers and the folder's ranked programs.
struct FakeExeIo {
    is_file: Box<dyn Fn(&str) -> bool + Send + Sync>,
    ranked: Vec<String>,
}

#[async_trait]
impl ExeIo for FakeExeIo {
    async fn readdir(&self, _dir: &str) -> std::io::Result<Vec<ExeDirEntry>> {
        Ok(Vec::new())
    }

    async fn is_file(&self, path: &str) -> bool {
        (self.is_file)(path)
    }

    async fn read_text(&self, _path: &str) -> Option<String> {
        None
    }

    async fn ranked_exes(&self, _dir: &str) -> Vec<String> {
        self.ranked.clone()
    }
}

fn exe_io(
    is_file: impl Fn(&str) -> bool + Send + Sync + 'static,
    ranked: &[&str],
) -> Arc<dyn ExeIo> {
    Arc::new(FakeExeIo {
        is_file: Box::new(is_file),
        ranked: strings(ranked),
    })
}

// ---------------------------------------------------------------------------
// createPeerPartyService
// ---------------------------------------------------------------------------

#[tokio::test]
async fn answers_checking_first_then_sends_the_scanned_status() {
    let fx = setup(Options::default());
    let first = json_of(&fx.service.status(&fx.game.id, None).await);
    assert_eq!(first["checking"], json!(true));
    assert_eq!(first["supported"], json!(false));
    let sent = sent_event(&fx.emitted, "peerparty:status").await;
    assert_eq!(sent["gameId"], json!(fx.game.id));
    assert_eq!(sent["supported"], json!(true));
    assert_eq!(sent["services"], json!(["eos"]));
    assert_eq!(sent["checking"], json!(false));
    assert!(fx.service.status(&fx.game.id, None).await.supported);
    fx.service.dispose();
}

#[tokio::test]
async fn lists_the_games_l_a_n_party_shows_scanning_unscanned_folders_in_the_background() {
    let fx = setup(Options::default());
    assert_eq!(
        json_of(&fx.service.compatible().await),
        json!({ "ids": [], "scanning": true })
    );
    assert_eq!(
        sent_event(&fx.emitted, "peerparty:compatible").await,
        json!({ "ids": [fx.game.id, fx.other.id], "scanning": false })
    );
    assert_eq!(payloads(&fx.emitted, "peerparty:status").len(), 2);
    // Cached now: answered at once, with no new sweep.
    assert_eq!(
        json_of(&fx.service.compatible().await),
        json!({ "ids": [fx.game.id, fx.other.id], "scanning": false })
    );
    fx.service.dispose();
}

#[tokio::test]
async fn scans_a_game_installed_while_a_sweep_runs_once_that_sweep_ends() {
    let fx = setup(Options::default());
    let third = make_game(json!({
        "id": "epic:third",
        "title": "Third",
        "installDir": "D:\\Games\\Third"
    }));
    assert!(fx.service.compatible().await.scanning);
    // Installed during the sweep: the Library asks again (the installed count changed).
    fx.library.add(third.clone());
    assert!(fx.service.compatible().await.scanning);
    assert_eq!(
        sent_event(&fx.emitted, "peerparty:compatible").await,
        json!({ "ids": [fx.game.id, fx.other.id, third.id], "scanning": false })
    );
    assert_eq!(payloads(&fx.emitted, "peerparty:compatible").len(), 1);
    fx.service.dispose();
}

#[tokio::test]
async fn blocks_a_game_whose_folder_has_anti_cheat() {
    let fx = setup(Options {
        probe: Some(probe(
            &["BattlEye"],
            true,
            Some("x.exe"),
            &[PeerPartyServiceId::Eos],
        )),
        ..Options::default()
    });
    fx.service.status(&fx.game.id, None).await;
    sent_event(&fx.emitted, "peerparty:status").await;
    let status = json_of(&fx.service.status(&fx.game.id, None).await);
    assert_eq!(status["supported"], json!(false));
    assert_eq!(status["blocked"], json!("anti-cheat"));
    assert!(!fx.service.play(&fx.game.id, None).await.ok);
    fx.service.dispose();
}

#[tokio::test]
async fn downloads_peerparty_writes_its_portable_settings_starts_the_game_through_it_and_tracks_the_session(
) {
    let fx = setup(Options::default());
    let result = fx.service.play(&fx.game.id, None).await;
    assert!(result.ok);
    let root = fx.user_data.join("PeerParty");
    assert_eq!(
        std::fs::read(root.join("peerparty.exe")).expect("peerparty.exe"),
        exe_bytes()
    );
    let ui: Value = serde_json::from_slice(
        &std::fs::read(root.join("peerparty-data").join("ui.json")).expect("ui.json"),
    )
    .expect("ui.json as json");
    assert_eq!(ui, json!({ "prefs": { "hotkeys": { "guide": false } } }));
    {
        let spawned = fx.spawned.lock();
        assert_eq!(spawned[0].file, text(&root.join("peerparty.exe")));
        assert_eq!(
            spawned[0].args,
            vec![
                "--log-dir".to_string(),
                text(&root.join("logs")),
                "D:\\Games\\Thing\\Thing.exe".to_string()
            ]
        );
    }
    assert_tracked(
        &fx,
        0,
        &fx.game.id,
        "D:\\Games\\Thing",
        "PeerParty",
        "default",
        None,
    );
    let session = json_of(&fx.service.session());
    assert_eq!(session["gameId"], json!(fx.game.id));
    assert_eq!(session["title"], json!("Thing"));
    assert_eq!(session["pid"], json!(5000));
    assert_eq!(
        phases(&fx.emitted),
        strings(&[
            "checking",
            "checking",
            "downloading",
            "verifying",
            "installing",
            "starting",
            "done"
        ])
    );
    let again = fx.service.play(&fx.game.id, None).await;
    assert!(matches("already running", &error_message(&again)));
    exit_with(&fx.spawned, 0, 0);
    assert_eq!(fx.service.session(), None);
    assert_eq!(
        last_event(&fx.emitted),
        ("peerparty:session".to_string(), json!({ "session": null }))
    );
    fx.service.dispose();
}

#[cfg(windows)]
#[tokio::test]
async fn starts_the_remembered_launch_options_program_with_its_arguments_and_records_it() {
    let loader = "D:\\Games\\Thing\\ThingLoader.exe";
    let fx = setup(Options {
        exe_io: Some(exe_io(
            move |p| p.to_lowercase() == loader.to_lowercase(),
            &[],
        )),
        ..Options::default()
    });
    fx.library.patch(
        &fx.game.id,
        json!({
            "launchOptions": [
                {
                    "id": "scan:aaaaaaaaaa",
                    "name": "Loader",
                    "spec": { "kind": "exec", "file": loader, "args": ["-mods"], "cwd": "D:\\Games\\Thing" },
                    "isPlay": true,
                    "source": "scan"
                }
            ],
            "user": { "launch": { "defaultId": "scan:aaaaaaaaaa" } }
        }),
    );
    let result = fx.service.play(&fx.game.id, None).await;
    assert!(result.ok);
    assert_eq!(
        fx.spawned.lock()[0].args[2..].to_vec(),
        strings(&[loader, "-mods"])
    );
    assert_tracked(
        &fx,
        0,
        &fx.game.id,
        "D:\\Games\\Thing",
        "PeerParty",
        "scan:aaaaaaaaaa",
        Some(loader),
    );
    exit_with(&fx.spawned, 0, 0);
    fx.service.dispose();
}

#[tokio::test]
async fn shows_peerpartys_own_error_when_it_ends_right_away() {
    let fx = setup(Options {
        stderr: Some("peerparty: Steam is not running\n"),
        ..Options::default()
    });
    assert!(fx.service.play(&fx.game.id, None).await.ok);
    exit_with(&fx.spawned, 0, 1);
    assert_eq!(
        sent_event(&fx.emitted, "launch:error").await,
        json!({
            "gameId": fx.game.id,
            "error": { "kind": "failed", "message": "PeerParty could not start Thing: Steam is not running" }
        })
    );
    fx.service.dispose();
}

#[tokio::test]
async fn starts_one_game_at_a_time_so_a_second_start_cannot_download_peerparty_beside_the_first() {
    let held = Arc::new(tokio::sync::Notify::new());
    let asked = Arc::new(AtomicBool::new(false));
    let slow: Fetch = {
        let held = Arc::clone(&held);
        let asked = Arc::clone(&asked);
        Arc::new(move |request: FetchRequest| {
            let held = Arc::clone(&held);
            let asked = Arc::clone(&asked);
            async move {
                if request.url == RELEASES_URL {
                    asked.store(true, Ordering::SeqCst);
                    held.notified().await;
                }
                anyhow::Ok(github_answer(&request.url))
            }
            .boxed()
        })
    };
    let fx = setup(Options {
        fetch: Some(slow),
        ..Options::default()
    });
    let first = {
        let service = Arc::clone(&fx.service);
        let id = fx.game.id.clone();
        tokio::spawn(async move { service.play(&id, None).await })
    };
    wait_for("request to GitHub", || {
        asked.load(Ordering::SeqCst).then_some(())
    })
    .await;
    let second = fx.service.play(&fx.other.id, None).await;
    assert!(!second.ok);
    assert_eq!(
        error_message(&second),
        "Thing is already being started with PeerParty."
    );
    held.notify_one();
    assert!(first.await.expect("the first start").ok);
    assert_eq!(fx.spawned.lock().len(), 1);
    fx.service.dispose();
}

/// Not in the TS tests: a promise runs on when nobody awaits it, a dropped future does not.
#[tokio::test]
async fn a_start_nobody_waits_for_any_more_still_runs_to_its_end() {
    let held = Arc::new(tokio::sync::Notify::new());
    let asked = Arc::new(AtomicBool::new(false));
    let slow: Fetch = {
        let held = Arc::clone(&held);
        let asked = Arc::clone(&asked);
        Arc::new(move |request: FetchRequest| {
            let held = Arc::clone(&held);
            let asked = Arc::clone(&asked);
            async move {
                if request.url == RELEASES_URL {
                    asked.store(true, Ordering::SeqCst);
                    held.notified().await;
                }
                anyhow::Ok(github_answer(&request.url))
            }
            .boxed()
        })
    };
    let fx = setup(Options {
        fetch: Some(slow),
        ..Options::default()
    });
    let caller = {
        let service = Arc::clone(&fx.service);
        let id = fx.game.id.clone();
        tokio::spawn(async move { service.play(&id, None).await })
    };
    wait_for("request to GitHub", || {
        asked.load(Ordering::SeqCst).then_some(())
    })
    .await;
    caller.abort();
    assert!(caller.await.is_err());
    held.notify_one();
    wait_for("end of the start", || {
        phases(&fx.emitted).last().filter(|p| *p == "done").cloned()
    })
    .await;
    assert_eq!(fx.spawned.lock().len(), 1);
    exit_with(&fx.spawned, 0, 0);
    fx.service.dispose();
}

/// Not in the TS tests: the system error under "could not be downloaded" is its cause, not its own code.
#[tokio::test]
async fn a_download_the_system_refused_is_shown_as_a_failed_download() {
    let refused: Fetch = Arc::new(|_request: FetchRequest| {
        async {
            Err::<FetchResponse, _>(anyhow::Error::from(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied,
            )))
        }
        .boxed()
    });
    let fx = setup(Options {
        fetch: Some(refused),
        ..Options::default()
    });
    let result = fx.service.play(&fx.game.id, None).await;
    assert!(!result.ok);
    let message = error_message(&result);
    assert!(matches("could not be downloaded", &message), "{message}");
    assert!(!matches("Windows security", &message), "{message}");
    assert_eq!(fx.spawned.lock().len(), 0);
    fx.service.dispose();
}

#[tokio::test(start_paused = true)]
async fn answers_a_start_with_the_real_scan_even_when_the_scan_takes_long() {
    let scanned = Arc::new(tokio::sync::Notify::new());
    let fx = setup(Options::default());
    *fx.knobs.probe.lock() = Some({
        let scanned = Arc::clone(&scanned);
        Arc::new(move |_game: &Game| {
            let scanned = Arc::clone(&scanned);
            async move {
                scanned.notified().await;
                anyhow::Ok(default_probe())
            }
            .boxed()
        })
    });
    let started = {
        let service = Arc::clone(&fx.service);
        let id = fx.game.id.clone();
        tokio::spawn(async move { service.play(&id, None).await })
    };
    tokio::time::sleep(Duration::from_millis(45_000)).await;
    scanned.notify_one();
    assert!(started.await.expect("the start").ok);
    fx.service.dispose();
}

#[tokio::test]
async fn treats_a_peerparty_exe_with_no_path_as_ours_no_second_start() {
    let fx = setup(Options {
        processes: Some(processes_of(vec![
            process(1, "steam.exe", None),
            process(2, "PeerParty.exe", None),
        ])),
        ..Options::default()
    });
    let result = fx.service.play(&fx.game.id, None).await;
    assert!(matches("already running a game", &error_message(&result)));
    assert_eq!(fx.spawned.lock().len(), 0);
    fx.service.dispose();
}

#[tokio::test]
async fn checks_the_folder_for_anti_cheat_again_before_every_start() {
    let anti_cheat: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fx = setup(Options {
        probe_anti_cheat: Some({
            let anti_cheat = Arc::clone(&anti_cheat);
            Arc::new(move |_game: &Game| {
                let found = anti_cheat.lock().clone();
                async move {
                    anyhow::Ok(AntiCheatProbe {
                        anti_cheat: found,
                        anti_cheat_complete: true,
                        anti_cheat_error: None,
                    })
                }
                .boxed()
            })
        }),
        ..Options::default()
    });
    fx.service.status(&fx.game.id, None).await;
    sent_event(&fx.emitted, "peerparty:status").await;
    assert!(fx.service.status(&fx.game.id, None).await.supported);
    // A game update added anti-cheat in a subfolder; the folder's cache key did not change.
    *anti_cheat.lock() = strings(&["Easy Anti-Cheat"]);
    let result = fx.service.play(&fx.game.id, None).await;
    assert!(!result.ok);
    assert!(error_message(&result).contains("Easy Anti-Cheat"));
    assert_eq!(fx.spawned.lock().len(), 0);
    fx.service.dispose();
}

#[tokio::test]
async fn starts_split_screen_with_one_player_per_controller_before_the_game_and_tracks_it_as_split_screen(
) {
    let fx = setup(Options::default());
    let result = fx.service.play(&fx.game.id, split(3)).await;
    assert!(result.ok);
    let root = fx.user_data.join("PeerParty");
    {
        let spawned = fx.spawned.lock();
        let logs = text(&root.join("logs"));
        assert_eq!(
            spawned[0].args,
            strings(&[
                "--log-dir",
                &logs,
                "--copy-saves",
                "--split-screen",
                "--instances",
                "3",
                "--inputs",
                "auto",
                "--no-kbm",
                "--stagger",
                "smart",
                "D:\\Games\\Thing\\Thing.exe"
            ])
        );
        assert!(!spawned[0].args.contains(&"--player".to_string()));
    }
    assert_tracked(
        &fx,
        0,
        &fx.game.id,
        "D:\\Games\\Thing",
        "PeerParty split-screen",
        "default",
        None,
    );
    let session = fx.service.session().expect("a session");
    assert_eq!(session.game_id, fx.game.id);
    assert_eq!(session.mode, Some(PeerPartySessionMode::Split));
    assert_eq!(session.players, Some(3));
    let progress = payloads(&fx.emitted, "peerparty:progress");
    assert!(progress.iter().all(|p| p["mode"] == json!("split")));
    // One session at a time: LAN play waits for split-screen to end.
    let again = fx.service.play(&fx.game.id, lan()).await;
    assert!(matches("already running", &error_message(&again)));
    exit_with(&fx.spawned, 0, 0);
    fx.service.dispose();
}

#[tokio::test]
async fn starts_2_players_at_least_keeping_the_keyboard_and_mouse_for_player_1_without_a_pad_each()
{
    let fx = setup(Options::default());
    assert!(fx.service.play(&fx.game.id, split(0)).await.ok);
    let args = fx.spawned.lock()[0].args.clone();
    let at = args
        .iter()
        .position(|a| a == "--instances")
        .expect("--instances");
    assert_eq!(args[at + 1], "2");
    assert!(!args.contains(&"--no-kbm".to_string()));
    let session = fx.service.session().expect("a session");
    assert_eq!(session.mode, Some(PeerPartySessionMode::Split));
    assert_eq!(session.players, Some(2));
    exit_with(&fx.spawned, 0, 0);
    fx.service.dispose();
}

#[tokio::test]
async fn caps_the_players_at_the_games_local_maximum_and_at_16() {
    let fx = setup(Options::default());
    fx.library.patch(
        &fx.game.id,
        json!({ "metadata": { "steamTags": { "tags": ["Online Co-Op"] }, "localPlayers": { "max": 4 } } }),
    );
    assert!(fx.service.play(&fx.game.id, split(6)).await.ok);
    let args = fx.spawned.lock()[0].args.clone();
    let at = args
        .iter()
        .position(|a| a == "--instances")
        .expect("--instances");
    assert_eq!(args[at + 1], "4");
    assert!(args.contains(&"--no-kbm".to_string()));
    exit_with(&fx.spawned, 0, 0);
    fx.library.patch(
        &fx.game.id,
        json!({ "metadata": { "steamTags": { "tags": ["Online Co-Op"] }, "localPlayers": { "max": 1 } } }),
    );
    assert!(fx.service.play(&fx.game.id, split(20)).await.ok);
    let args = fx.spawned.lock()[1].args.clone();
    let at = args
        .iter()
        .position(|a| a == "--instances")
        .expect("--instances");
    assert_eq!(args[at + 1], "16");
    exit_with(&fx.spawned, 1, 0);
    fx.service.dispose();
}

#[tokio::test]
async fn refuses_split_screen_for_a_game_with_anti_cheat_like_lan_play() {
    let fx = setup(Options {
        probe: Some(probe(
            &["EasyAntiCheat"],
            true,
            Some("x.exe"),
            &[PeerPartyServiceId::Eos],
        )),
        ..Options::default()
    });
    assert!(!fx.service.play(&fx.game.id, split(2)).await.ok);
    assert_eq!(fx.spawned.lock().len(), 0);
    fx.service.dispose();
}

#[tokio::test]
async fn refuses_split_screen_while_a_peerparty_this_playout_did_not_start_runs() {
    // The process list names the fixture's own folder, which exists only once the fixture does.
    let list: Arc<Mutex<Vec<ProcessInfo>>> = Arc::new(Mutex::new(Vec::new()));
    let fx = setup(Options {
        processes: Some(live_processes(&list)),
        ..Options::default()
    });
    *list.lock() = vec![
        process(1, "steam.exe", None),
        process(
            77,
            "peerparty.exe",
            Some(&text(&fx.user_data.join("PeerParty").join("peerparty.exe"))),
        ),
    ];
    let result = fx.service.play(&fx.game.id, split(2)).await;
    assert!(matches("already running a game", &error_message(&result)));
    assert_eq!(fx.spawned.lock().len(), 0);
    fx.service.dispose();
}

#[tokio::test]
async fn closes_a_split_screen_session_gently_first_and_leaves_lan_play_to_the_launchers_stop() {
    let closed: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let spawned: SpawnedList = SpawnedList::default();
    let fx = setup(Options {
        spawned: Some(Arc::clone(&spawned)),
        close_gently: Some({
            let closed = Arc::clone(&closed);
            let spawned = Arc::clone(&spawned);
            Arc::new(move |pid: u32| {
                closed.lock().push(pid);
                exit_with(&spawned, -1, 0);
                async { anyhow::Ok(()) }.boxed()
            })
        }),
        ..Options::default()
    });
    assert_eq!(fx.service.stop(&fx.game.id).await, None);
    fx.service.play(&fx.game.id, split(2)).await;
    assert_eq!(fx.service.stop(&fx.game.id).await, Some(true));
    assert_eq!(*closed.lock(), vec![5000]);
    assert!(fx.launcher.stopped.lock().is_empty());
    fx.service.play(&fx.game.id, None).await;
    assert_eq!(fx.service.stop(&fx.game.id).await, None);
    exit_with(&fx.spawned, -1, 0);
    fx.service.dispose();
}

#[tokio::test]
async fn ends_a_split_screen_session_that_does_not_close_by_itself_through_the_launcher() {
    let fx = setup(Options {
        close_gently: Some(Arc::new(|_pid: u32| async { anyhow::Ok(()) }.boxed())),
        ..Options::default()
    });
    fx.service.play(&fx.game.id, split(2)).await;
    assert_eq!(fx.service.stop(&fx.game.id).await, Some(true));
    assert_eq!(*fx.launcher.stopped.lock(), vec![fx.game.id.clone()]);
    exit_with(&fx.spawned, 0, 0);
    fx.service.dispose();
}

// --- Close game on Linux ------------------------------------------------------------------------------------

fn linux_proc(pid: u32, parent_pid: Option<u32>, name: &str) -> ProcessInfo {
    ProcessInfo {
        pid,
        parent_pid,
        name: name.to_string(),
        path: None,
        session_id: 1,
        created_at: Some(i64::from(pid) * 10),
    }
}

/// PeerParty is pid 5000 (the first spawn); each copy runs in a process group of its own, below it.
fn linux_session() -> Vec<ProcessInfo> {
    vec![
        linux_proc(1, None, "steam"),
        linux_proc(5000, Some(1), "PeerParty-Linux-SteamOS.AppImage"),
        linux_proc(6001, Some(5000), "wine64-preloader"),
        linux_proc(6002, Some(6001), "Game.exe"),
        linux_proc(6003, Some(5000), "wine64-preloader"),
        linux_proc(7000, Some(1), "other"),
    ]
}

type Signals = Arc<Mutex<Vec<(u32, String)>>>;

fn kills(signals: &Signals) -> Vec<u32> {
    signals
        .lock()
        .iter()
        .filter(|(_, signal)| signal == "SIGKILL")
        .map(|(pid, _)| *pid)
        .collect()
}

#[tokio::test]
async fn close_game_on_linux_never_sends_peerparty_sigterm_its_copies_are_asked_to_close_and_peerparty_ends_by_itself(
) {
    let list = Arc::new(Mutex::new(vec![linux_proc(1, None, "steam")]));
    let signals: Signals = Signals::default();
    let spawned: SpawnedList = SpawnedList::default();
    let fx = setup(Options {
        platform: Some("linux"),
        fetch: Some(linux_release()),
        processes: Some(live_processes(&list)),
        spawned: Some(Arc::clone(&spawned)),
        signal: Some({
            let list = Arc::clone(&list);
            let signals = Arc::clone(&signals);
            let spawned = Arc::clone(&spawned);
            Arc::new(move |pid: u32, signal: &str| {
                signals.lock().push((pid, signal.to_string()));
                let mut list = list.lock();
                list.retain(|p| p.pid != pid);
                if !list.iter().any(|p| p.pid > 6000 && p.pid < 7000) {
                    exit_with(&spawned, 0, 0);
                }
            })
        }),
        ..Options::default()
    });
    assert!(fx.service.play(&fx.game.id, split(2)).await.ok);
    *list.lock() = linux_session();
    assert_eq!(fx.service.stop(&fx.game.id).await, Some(true));
    assert_eq!(
        *signals.lock(),
        vec![
            (6001, "SIGTERM".to_string()),
            (6003, "SIGTERM".to_string()),
            (6002, "SIGTERM".to_string())
        ]
    );
    assert!(fx.launcher.stopped.lock().is_empty());
    fx.service.dispose();
}

#[tokio::test]
async fn close_game_on_linux_ends_copies_left_behind_then_peerparty_when_the_session_does_not_close_in_time(
) {
    let list = Arc::new(Mutex::new(vec![linux_proc(1, None, "steam")]));
    let signals: Signals = Signals::default();
    let fx = setup(Options {
        platform: Some("linux"),
        fetch: Some(linux_release()),
        processes: Some(live_processes(&list)),
        signal: Some({
            let signals = Arc::clone(&signals);
            Arc::new(move |pid: u32, signal: &str| signals.lock().push((pid, signal.to_string())))
        }),
        ..Options::default()
    });
    assert!(fx.service.play(&fx.game.id, split(2)).await.ok);
    *list.lock() = linux_session();
    assert_eq!(fx.service.stop(&fx.game.id).await, Some(true));
    assert_eq!(kills(&signals), vec![6001, 6003, 6002, 5000]);
    assert!(!signals
        .lock()
        .iter()
        .any(|(pid, signal)| *pid == 5000 && signal == "SIGTERM"));
    assert!(!signals
        .lock()
        .iter()
        .any(|(pid, _)| *pid == 7000 || *pid == 1));
    assert_eq!(*fx.launcher.stopped.lock(), vec![fx.game.id.clone()]);
    fx.service.dispose();
}

#[tokio::test]
async fn close_game_on_linux_still_ends_the_copies_when_peerparty_exits_before_them() {
    let list = Arc::new(Mutex::new(vec![linux_proc(1, None, "steam")]));
    let signals: Signals = Signals::default();
    let spawned: SpawnedList = SpawnedList::default();
    let fx = setup(Options {
        platform: Some("linux"),
        fetch: Some(linux_release()),
        processes: Some(live_processes(&list)),
        spawned: Some(Arc::clone(&spawned)),
        signal: Some({
            let list = Arc::clone(&list);
            let signals = Arc::clone(&signals);
            let spawned = Arc::clone(&spawned);
            Arc::new(move |pid: u32, signal: &str| {
                signals.lock().push((pid, signal.to_string()));
                if signal == "SIGTERM" && pid == 6001 {
                    list.lock().retain(|p| p.pid != 5000);
                    exit_with(&spawned, 0, 0);
                }
            })
        }),
        ..Options::default()
    });
    assert!(fx.service.play(&fx.game.id, split(2)).await.ok);
    *list.lock() = linux_session();
    assert_eq!(fx.service.stop(&fx.game.id).await, Some(true));
    assert_eq!(kills(&signals), vec![6001, 6003, 6002]);
    fx.service.dispose();
}

#[tokio::test]
async fn downloads_the_appimage_on_linux_and_counts_a_peerparty_running_from_its_mount_as_busy() {
    let list = Arc::new(Mutex::new(vec![process(1, "steam", None)]));
    let fx = setup(Options {
        platform: Some("linux"),
        fetch: Some(linux_release()),
        processes: Some(live_processes(&list)),
        ..Options::default()
    });
    assert!(fx.service.play(&fx.game.id, split(2)).await.ok);
    assert_eq!(
        fx.spawned.lock()[0].file,
        text(
            &fx.user_data
                .join("PeerParty")
                .join("PeerParty-Linux-SteamOS.AppImage")
        )
    );
    exit_with(&fx.spawned, 0, 0);
    list.lock().push(process(
        90,
        "peerparty",
        Some("/tmp/.mount_PeerPaX/usr/bin/peerparty"),
    ));
    let again = fx.service.play(&fx.game.id, split(2)).await;
    assert!(matches("already running a game", &error_message(&again)));
    fx.service.dispose();
}

// ---------------------------------------------------------------------------
// Offline Mode
// ---------------------------------------------------------------------------

fn offline_exe(user_data: &Path) -> PathBuf {
    user_data.join("PeerPartyOffline").join("peerparty.exe")
}

/// The single-player game of the Offline Mode tests, with `overrides` laid over.
fn solo(overrides: Value) -> Game {
    let mut fields = json!({
        "id": "epic:solo",
        "title": "Solo",
        "installDir": "D:\\Games\\Solo",
        "metadata": { "steamTags": { "tags": ["Puzzle"] } }
    });
    merge(&mut fields, &overrides);
    make_game(fields)
}

fn offline_setup(options: Options, game: Game) -> Fixture {
    let fx = setup(Options {
        fetch: Some(
            options
                .fetch
                .clone()
                .unwrap_or_else(|| with_nightly(github(), None)),
        ),
        ..options
    });
    fx.library.add(game);
    fx.knobs.offline_mode.store(true, Ordering::SeqCst);
    fx
}

fn progress_of(emitted: &Emitted, game_id: &str) -> Vec<Value> {
    payloads(emitted, "peerparty:progress")
        .into_iter()
        .filter(|p| p["gameId"] == json!(game_id))
        .collect()
}

fn normal_without_notice() -> OfflinePlayOutcome {
    OfflinePlayOutcome::Normal { notice: None }
}

fn notice_of(outcome: &OfflinePlayOutcome) -> String {
    match outcome {
        OfflinePlayOutcome::Normal { notice } => notice.clone().unwrap_or_default(),
        other => panic!("not started normally: {other:?}"),
    }
}

fn option_id(id: &str) -> Option<PlayOfflineOptions> {
    Some(PlayOfflineOptions {
        launch_option_id: Some(id.to_string()),
    })
}

#[tokio::test]
async fn does_nothing_while_off_play_starts_normally_and_the_status_has_no_offline_part() {
    let fx = setup(Options::default());
    assert_eq!(
        fx.service.play_offline(&fx.game.id, None).await,
        normal_without_notice()
    );
    assert!(fx.spawned.lock().is_empty());
    assert_eq!(fx.service.status(&fx.game.id, None).await.offline, None);
    fx.knobs.offline_mode.store(false, Ordering::SeqCst);
    assert_eq!(fx.service.status(&fx.game.id, None).await.offline, None);
    fx.service.dispose();
}

#[tokio::test]
async fn downloads_the_forks_build_and_starts_a_single_player_game_through_it_tracked_as_a_session()
{
    let fx = offline_setup(Options::default(), solo(json!({})));
    let outcome = fx.service.play_offline("epic:solo", None).await;
    assert!(matches!(outcome, OfflinePlayOutcome::Started { .. }));
    assert_eq!(
        std::fs::read(offline_exe(&fx.user_data)).expect("the offline build"),
        exe_bytes()
    );
    {
        let spawned = fx.spawned.lock();
        assert_eq!(spawned[0].file, text(&offline_exe(&fx.user_data)));
        let logs = text(&fx.user_data.join("PeerPartyOffline").join("logs"));
        assert_eq!(
            spawned[0].args,
            strings(&[
                "--log-dir",
                &logs,
                "--room",
                "off",
                "--set",
                "internet=off",
                "D:\\Games\\Thing\\Thing.exe"
            ])
        );
        assert_eq!(
            spawned[0].env.get("PEERPARTY_INTERNET").map(String::as_str),
            Some("0")
        );
    }
    assert_tracked(
        &fx,
        0,
        "epic:solo",
        "D:\\Games\\Solo",
        "PeerParty Offline Mode",
        "default",
        None,
    );
    let session = fx.service.session().expect("a session");
    assert_eq!(session.game_id, "epic:solo");
    assert_eq!(session.mode, Some(PeerPartySessionMode::Offline));
    let progress = progress_of(&fx.emitted, "epic:solo");
    assert!(progress.iter().all(|p| p["mode"] == json!("offline")));
    assert!(progress.iter().any(|p| p["phase"] == json!("downloading")));
    assert_eq!(progress.last().expect("progress")["phase"], json!("done"));
    // Its own portable data folder, with the Home button left to PlayOut.
    let ui: Value = serde_json::from_slice(
        &std::fs::read(
            fx.user_data
                .join("PeerPartyOffline")
                .join("peerparty-data")
                .join("ui.json"),
        )
        .expect("ui.json"),
    )
    .expect("ui.json as json");
    assert_eq!(ui, json!({ "prefs": { "hotkeys": { "guide": false } } }));
    // The LAN copy was never downloaded.
    assert!(std::fs::read(fx.user_data.join("PeerParty").join("peerparty.exe")).is_err());
    // Started twice: refused; a LAN start meanwhile too.
    assert!(matches!(
        fx.service.play_offline("epic:solo", None).await,
        OfflinePlayOutcome::Failed { .. }
    ));
    let lan_start = fx.service.play("epic:solo", None).await;
    assert!(matches("already running", &error_message(&lan_start)));
    // Another game while it runs: that one starts normally, with a notice.
    let other = fx.service.play_offline("epic:other", None).await;
    assert!(matches(
        "PeerParty is already running Solo",
        &notice_of(&other)
    ));
    exit_with(&fx.spawned, 0, 0);
    assert_eq!(fx.service.session(), None);
    fx.service.dispose();
}

#[tokio::test]
async fn starts_steam_first_when_it_is_not_running() {
    let steam_up = Arc::new(AtomicBool::new(false));
    let processes: ProcessesFn = {
        let steam_up = Arc::clone(&steam_up);
        Arc::new(move || {
            let list = if steam_up.load(Ordering::SeqCst) {
                vec![process(1, "steam.exe", None)]
            } else {
                Vec::new()
            };
            async move { anyhow::Ok(list) }.boxed()
        })
    };
    let fx = offline_setup(
        Options {
            processes: Some(processes),
            ..Options::default()
        },
        solo(json!({
            "source": "steam",
            "externalId": "400",
            "metadata": { "steamTags": { "tags": [], "vac": false } }
        })),
    );
    *fx.knobs.on_open.lock() = Some({
        let steam_up = Arc::clone(&steam_up);
        Arc::new(move || steam_up.store(true, Ordering::SeqCst))
    });
    assert!(matches!(
        fx.service.play_offline("epic:solo", None).await,
        OfflinePlayOutcome::Started { .. }
    ));
    assert_eq!(*fx.knobs.opened.lock(), strings(&["steam://open/main"]));
    fx.service.dispose();
}

/// `it.each(...)('starts normally with a notice for %s')`.
async fn starts_normally_with_a_notice(options: Options, game: Game, notice: &str) {
    let fx = offline_setup(options, game);
    let outcome = fx.service.play_offline("epic:solo", None).await;
    let said = notice_of(&outcome);
    assert!(
        matches(r"^Solo started normally, without Offline Mode\.", &said),
        "{said}"
    );
    assert!(matches(notice, &said), "{said}");
    if !matches("EPERM|Windows", notice) {
        assert!(fx.spawned.lock().is_empty());
    }
    assert_eq!(fx.service.session(), None);
    // The game page is not left "busy".
    assert_eq!(
        progress_of(&fx.emitted, "epic:solo")
            .last()
            .expect("progress")["phase"],
        json!("done")
    );
    fx.service.dispose();
}

#[tokio::test]
async fn starts_normally_with_a_notice_for_anti_cheat_in_its_folder() {
    starts_normally_with_a_notice(
        Options {
            probe: Some(probe(&["EasyAntiCheat"], true, Some("x.exe"), &[])),
            ..Options::default()
        },
        solo(json!({})),
        "EasyAntiCheat",
    )
    .await;
}

#[tokio::test]
async fn starts_normally_with_a_notice_for_an_anti_cheat_scan_that_did_not_finish() {
    starts_normally_with_a_notice(
        Options {
            probe: Some(probe(&[], false, Some("x.exe"), &[])),
            ..Options::default()
        },
        solo(json!({})),
        "could not be fully checked",
    )
    .await;
}

#[tokio::test]
async fn starts_normally_with_a_notice_for_steam_not_asked_about_valve_anti_cheat_yet() {
    starts_normally_with_a_notice(
        Options::default(),
        solo(json!({ "source": "steam", "externalId": "400" })),
        "Valve Anti-Cheat",
    )
    .await;
}

#[tokio::test]
async fn starts_normally_with_a_notice_for_a_competitive_tag() {
    starts_normally_with_a_notice(
        Options::default(),
        solo(json!({ "metadata": { "steamTags": { "tags": ["Free to Play"] } } })),
        "free-to-play",
    )
    .await;
}

#[tokio::test]
async fn starts_normally_with_a_notice_for_no_program() {
    starts_normally_with_a_notice(
        Options {
            probe: Some(probe(&[], true, None, &[])),
            ..Options::default()
        },
        solo(json!({})),
        "could not find the game's program",
    )
    .await;
}

#[tokio::test]
async fn starts_normally_with_a_notice_for_a_peerparty_playout_did_not_start() {
    starts_normally_with_a_notice(
        Options {
            processes: Some(processes_of(vec![process(9, "peerparty.exe", None)])),
            ..Options::default()
        },
        solo(json!({})),
        "already running a game",
    )
    .await;
}

#[tokio::test]
async fn starts_normally_with_a_notice_for_a_build_that_cannot_be_downloaded() {
    starts_normally_with_a_notice(
        Options {
            fetch: Some(with_nightly(github(), Some(500))),
            ..Options::default()
        },
        solo(json!({})),
        "could not be downloaded.*HTTP 500",
    )
    .await;
}

#[tokio::test]
async fn starts_normally_with_a_notice_for_windows_refusing_to_start_it() {
    starts_normally_with_a_notice(
        Options {
            spawn_error: Some("EPERM"),
            ..Options::default()
        },
        solo(json!({})),
        "Windows security",
    )
    .await;
}

#[tokio::test]
async fn starts_normally_without_a_notice_for_a_rom_another_pc_game_a_tool_and_a_running_game() {
    let rom = offline_setup(Options::default(), solo(json!({ "source": "rom" })));
    assert_eq!(
        rom.service.play_offline("epic:solo", None).await,
        normal_without_notice()
    );
    rom.service.dispose();
    let mut another_pcs = solo(json!({}));
    another_pcs.remote = Some(RemoteGameInfo::default());
    let remote = offline_setup(Options::default(), another_pcs);
    assert_eq!(
        remote.service.play_offline("epic:solo", None).await,
        normal_without_notice()
    );
    remote.service.dispose();
    let tool = offline_setup(
        Options::default(),
        solo(json!({
            "launchOptions": [
                {
                    "id": "scan:bbbbbbbbbb",
                    "name": "Editor",
                    "spec": { "kind": "exec", "file": "D:\\Games\\Solo\\Editor.exe", "args": [] },
                    "isPlay": false,
                    "source": "scan"
                }
            ]
        })),
    );
    assert_eq!(
        tool.service
            .play_offline("epic:solo", option_id("scan:bbbbbbbbbb"))
            .await,
        normal_without_notice()
    );
    assert!(tool.spawned.lock().is_empty());
    tool.service.dispose();
    let running = offline_setup(Options::default(), solo(json!({})));
    *running.launcher.running.lock() = Some(RunningGame {
        game_id: "epic:solo".to_string(),
        ..RunningGame::default()
    });
    assert_eq!(
        running.service.play_offline("epic:solo", None).await,
        normal_without_notice()
    );
    running.service.dispose();
}

#[tokio::test]
async fn refuses_while_an_upgrade_runs_and_passes_on_the_saves_question_with_its_kind() {
    let blocked = offline_setup(Options::default(), solo(json!({})));
    *blocked.knobs.launch_blocked.lock() = Some("An upgrade is running.".to_string());
    assert_eq!(
        json_of(&blocked.service.play_offline("epic:solo", None).await),
        json!({
            "kind": "failed",
            "result": { "ok": false, "error": { "kind": "failed", "message": "An upgrade is running." } }
        })
    );
    blocked.service.dispose();
    let saves = offline_setup(Options::default(), solo(json!({})));
    let asked: Arc<Mutex<Vec<(String, BeforeGameLaunchOptions)>>> =
        Arc::new(Mutex::new(Vec::new()));
    *saves.knobs.before_game_launch.lock() = Some({
        let asked = Arc::clone(&asked);
        Arc::new(
            move |game: &Game,
                  context: BeforeGameLaunchOptions|
                  -> BoxFuture<'static, Option<LaunchError>> {
                asked.lock().push((game.id.clone(), context));
                async {
                    Some(LaunchError {
                        kind: LaunchErrorKind::SaveConflict,
                        message: "Pick the saves.".to_string(),
                        emulator_id: None,
                        core_file: None,
                    })
                }
                .boxed()
            },
        )
    });
    assert_eq!(
        json_of(&saves.service.play_offline("epic:solo", None).await),
        json!({
            "kind": "failed",
            "result": { "ok": false, "error": { "kind": "save-conflict", "message": "Pick the saves." } }
        })
    );
    assert_eq!(
        *asked.lock(),
        vec![(
            "epic:solo".to_string(),
            BeforeGameLaunchOptions { streamed: false }
        )]
    );
    assert!(saves.spawned.lock().is_empty());
    saves.service.dispose();
}

#[cfg(windows)]
#[tokio::test]
async fn an_option_peerparty_cannot_start_starts_normally_not_the_games_default_program() {
    let fx = offline_setup(
        Options {
            exe_io: Some(exe_io(|_| false, &[])),
            ..Options::default()
        },
        solo(json!({
            "launchOptions": [
                {
                    "id": "scan:cccccccccc",
                    "name": "Elsewhere",
                    "spec": { "kind": "uri", "uri": "thing://run" },
                    "isPlay": true,
                    "source": "scan"
                }
            ]
        })),
    );
    let outcome = fx
        .service
        .play_offline("epic:solo", option_id("scan:cccccccccc"))
        .await;
    assert!(matches("program", &notice_of(&outcome)));
    assert!(fx.spawned.lock().is_empty());
    fx.service.dispose();
}

/// Every file exists; the folder's top-ranked program is Solo.exe (resolve_peer_party_exe's last fallback).
fn any_file() -> Arc<dyn ExeIo> {
    exe_io(|_| true, &["D:\\Games\\Solo\\Solo.exe"])
}

fn with_option(file: &str) -> Value {
    json!({
        "launchOptions": [
            {
                "id": "scan:dddddddddd",
                "name": "Mod loader",
                "spec": { "kind": "exec", "file": file, "args": ["-mod"] },
                "isPlay": true,
                "source": "scan"
            }
        ]
    })
}

#[cfg(windows)]
#[tokio::test]
async fn an_option_whose_program_is_outside_the_games_folder_starts_normally_never_the_folders_main_program(
) {
    let fx = offline_setup(
        Options {
            exe_io: Some(any_file()),
            ..Options::default()
        },
        solo(with_option("E:\\Mods\\Loader.exe")),
    );
    let outcome = fx
        .service
        .play_offline("epic:solo", option_id("scan:dddddddddd"))
        .await;
    assert!(matches(
        "could not find the game's program",
        &notice_of(&outcome)
    ));
    assert!(fx.spawned.lock().is_empty());
    fx.service.dispose();
}

#[cfg(windows)]
#[tokio::test]
async fn an_options_own_program_in_the_game_folder_starts_through_it_with_the_options_arguments() {
    let fx = offline_setup(
        Options {
            exe_io: Some(any_file()),
            ..Options::default()
        },
        solo(with_option("D:\\Games\\Solo\\Alt.exe")),
    );
    let outcome = fx
        .service
        .play_offline("epic:solo", option_id("scan:dddddddddd"))
        .await;
    assert!(matches!(outcome, OfflinePlayOutcome::Started { .. }));
    {
        let spawned = fx.spawned.lock();
        let args = &spawned[0].args;
        assert_eq!(
            args[args.len() - 2..].to_vec(),
            strings(&["D:\\Games\\Solo\\Alt.exe", "-mod"])
        );
    }
    assert_tracked(
        &fx,
        0,
        "epic:solo",
        "D:\\Games\\Solo",
        "PeerParty Offline Mode",
        "scan:dddddddddd",
        Some("D:\\Games\\Solo\\Alt.exe"),
    );
    exit_with(&fx.spawned, 0, 0);
    fx.service.dispose();
}

#[tokio::test]
async fn starts_the_game_normally_with_a_notice_when_peerparty_refuses_it_or_fails_early() {
    let fx = offline_setup(
        Options {
            stderr: Some(
                "peerparty: refusing to start: anti-cheat module EasyAntiCheat.dll found\n",
            ),
            ..Options::default()
        },
        solo(json!({})),
    );
    *fx.launcher.launch.lock() = Some(Arc::new(|_game: &Game, _options: Option<LaunchOptions>| {
        LaunchResult {
            ok: true,
            error: None,
            started_at: Some("2026-12-20T10:00:00.000Z".to_string()),
        }
    }));
    assert!(matches!(
        fx.service.play_offline("epic:solo", None).await,
        OfflinePlayOutcome::Started { .. }
    ));
    exit_with(&fx.spawned, 0, 1);
    let notice = sent_event(&fx.emitted, "peerparty:offline-notice").await;
    let message = notice["message"].as_str().unwrap_or_default();
    assert!(matches(
        r"^Solo started normally, without Offline Mode\.",
        message
    ));
    assert!(matches("EasyAntiCheat", message));
    assert_eq!(
        *fx.launcher.launched.lock(),
        vec![(
            fx.library.get("epic:solo"),
            Some(LaunchOptions {
                launch_option_id: Some("default".to_string()),
                ..LaunchOptions::default()
            })
        )]
    );
    assert!(payloads(&fx.emitted, "launch:error").is_empty());
    fx.service.dispose();
}

#[tokio::test]
async fn an_early_peerparty_failure_that_also_fails_the_normal_start_reports_the_launchers_error() {
    let fx = offline_setup(
        Options {
            stderr: Some("peerparty: no Proton\n"),
            ..Options::default()
        },
        solo(json!({})),
    );
    *fx.launcher.launch.lock() = Some(Arc::new(|_game: &Game, _options: Option<LaunchOptions>| {
        LaunchResult {
            ok: false,
            error: Some(LaunchError {
                kind: LaunchErrorKind::Failed,
                message: "Could not start Solo".to_string(),
                emulator_id: None,
                core_file: None,
            }),
            started_at: None,
        }
    }));
    fx.service.play_offline("epic:solo", None).await;
    exit_with(&fx.spawned, 0, 1);
    let sent = sent_event(&fx.emitted, "launch:error").await;
    assert_eq!(sent["gameId"], json!("epic:solo"));
    assert_eq!(sent["error"]["message"], json!("Could not start Solo"));
    assert!(payloads(&fx.emitted, "peerparty:offline-notice").is_empty());
    fx.service.dispose();
}

#[tokio::test]
async fn starts_the_game_normally_while_another_game_is_being_started_through_peerparty() {
    let held = Arc::new(tokio::sync::Notify::new());
    let asked = Arc::new(AtomicBool::new(false));
    let slow_lan: Fetch = {
        let held = Arc::clone(&held);
        let asked = Arc::clone(&asked);
        Arc::new(move |request: FetchRequest| {
            let held = Arc::clone(&held);
            let asked = Arc::clone(&asked);
            async move {
                if request.url == RELEASES_URL {
                    asked.store(true, Ordering::SeqCst);
                    held.notified().await;
                }
                anyhow::Ok(github_answer(&request.url))
            }
            .boxed()
        })
    };
    let fx = offline_setup(
        Options {
            fetch: Some(with_nightly(slow_lan, None)),
            ..Options::default()
        },
        solo(json!({})),
    );
    // The LAN start is under way (it waits for its download) when Play is pressed for another game.
    let lan_start = {
        let service = Arc::clone(&fx.service);
        let id = fx.game.id.clone();
        tokio::spawn(async move { service.play(&id, None).await })
    };
    wait_for("request to GitHub", || {
        asked.load(Ordering::SeqCst).then_some(())
    })
    .await;
    let outcome = fx.service.play_offline("epic:solo", None).await;
    assert!(matches(
        r"^Solo started normally, without Offline Mode\. Thing is already being started",
        &notice_of(&outcome)
    ));
    // The same game twice is still refused.
    assert!(matches!(
        fx.service.play_offline(&fx.game.id, None).await,
        OfflinePlayOutcome::Failed { .. }
    ));
    held.notify_one();
    assert!(lan_start.await.expect("the LAN start").ok);
    exit_with(&fx.spawned, 0, 0);
    fx.service.dispose();
}

#[cfg(windows)]
#[tokio::test]
async fn the_status_says_play_starts_normally_while_another_games_session_runs_or_for_an_option_it_cant_start(
) {
    let other = offline_setup(Options::default(), solo(json!({})));
    other.service.status("epic:solo", None).await;
    sent_event(&other.emitted, "peerparty:status").await;
    let through = |status: playout_shared::peerparty::PeerPartyStatus| {
        status.offline.map(|offline| offline.through)
    };
    assert_eq!(
        through(other.service.status("epic:solo", None).await),
        Some(true)
    );
    assert!(other.service.play(&other.game.id, None).await.ok);
    assert_eq!(
        json_of(&other.service.status("epic:solo", None).await.offline),
        json!({ "through": false, "checking": false, "reason": "PeerParty is already running Thing." })
    );
    exit_with(&other.spawned, 0, 0);
    assert_eq!(
        through(other.service.status("epic:solo", None).await),
        Some(true)
    );
    other.service.dispose();

    let mut fields = with_option("E:\\Mods\\Loader.exe");
    merge(
        &mut fields,
        &json!({ "user": { "launch": { "defaultId": "scan:dddddddddd" } } }),
    );
    let outside = offline_setup(
        Options {
            exe_io: Some(any_file()),
            ..Options::default()
        },
        solo(fields),
    );
    outside.service.status("epic:solo", None).await;
    sent_event(&outside.emitted, "peerparty:status").await;
    let offline = outside
        .service
        .status("epic:solo", None)
        .await
        .offline
        .expect("an offline part");
    assert!(!offline.through);
    assert!(matches("program", &offline.reason.unwrap_or_default()));
    outside.service.dispose();
}

#[tokio::test]
async fn an_explicit_lan_start_keeps_the_maximumfreak_build_while_offline_mode_is_on() {
    let fx = offline_setup(Options::default(), solo(json!({})));
    assert!(fx.service.play(&fx.game.id, None).await.ok);
    {
        let spawned = fx.spawned.lock();
        assert_eq!(
            spawned[0].file,
            text(&fx.user_data.join("PeerParty").join("peerparty.exe"))
        );
        assert!(!spawned[0].args.contains(&"--room".to_string()));
    }
    assert_eq!(
        fx.service.session().and_then(|session| session.mode),
        Some(PeerPartySessionMode::Lan)
    );
    // An Offline Mode start of another game meanwhile: normally, with a notice.
    assert!(matches!(
        fx.service.play_offline("epic:solo", None).await,
        OfflinePlayOutcome::Normal { .. }
    ));
    exit_with(&fx.spawned, 0, 0);
    fx.service.dispose();
}

#[tokio::test]
async fn says_in_the_status_whether_play_goes_through_offline_mode_after_scanning_a_single_player_game(
) {
    let fx = offline_setup(Options::default(), solo(json!({})));
    let first = fx.service.status("epic:solo", None).await;
    assert_eq!(
        json_of(&first.offline),
        json!({ "through": false, "checking": true, "reason": null })
    );
    sent_event(&fx.emitted, "peerparty:status").await;
    let scanned = fx.service.status("epic:solo", None).await;
    assert_eq!(
        json_of(&scanned.offline),
        json!({ "through": true, "checking": false, "reason": null })
    );
    // The LAN square is still not offered (no multiplayer).
    assert!(!scanned.supported);
    fx.service.dispose();
    let ac = offline_setup(
        Options {
            probe: Some(probe(&["BattlEye"], true, Some("x.exe"), &[])),
            ..Options::default()
        },
        solo(json!({})),
    );
    ac.service.status("epic:solo", None).await;
    sent_event(&ac.emitted, "peerparty:status").await;
    let offline = ac
        .service
        .status("epic:solo", None)
        .await
        .offline
        .expect("an offline part");
    assert!(!offline.through);
    ac.service.dispose();
    let rom = offline_setup(Options::default(), solo(json!({ "source": "rom" })));
    assert_eq!(rom.service.status("epic:solo", None).await.offline, None);
    rom.service.dispose();
}

#[tokio::test]
async fn refresh_offline_downloads_the_build_and_sends_every_step_as_peerparty_offline() {
    let fx = offline_setup(Options::default(), solo(json!({})));
    assert!(!fx.service.offline_status().await.installed);
    let status = fx
        .service
        .refresh_offline(Some(RefreshOfflineOptions { force: Some(true) }))
        .await
        .expect("a status");
    assert!(status.installed);
    assert_eq!(status.name.as_deref(), Some("PeerParty Nightly (111f72c)"));
    assert_eq!(status.commit.as_deref(), Some("111f72c"));
    assert_eq!(status.progress, None);
    assert_eq!(status.error, None);
    let sent = payloads(&fx.emitted, "peerparty:offline");
    assert!(sent.len() > 1);
    let last = sent.last().expect("a status");
    assert_eq!(last["installed"], json!(true));
    assert_eq!(last["progress"], Value::Null);
    // No LAN progress for a background download.
    assert!(payloads(&fx.emitted, "peerparty:progress").is_empty());
    fx.service.dispose();
    let failing = offline_setup(
        Options {
            fetch: Some(with_nightly(github(), Some(503))),
            ..Options::default()
        },
        solo(json!({})),
    );
    let failed = failing
        .service
        .refresh_offline(Some(RefreshOfflineOptions { force: Some(true) }))
        .await
        .expect("a status");
    assert!(!failed.installed);
    assert!(matches("HTTP 503", &failed.error.unwrap_or_default()));
    failing.service.dispose();
}
