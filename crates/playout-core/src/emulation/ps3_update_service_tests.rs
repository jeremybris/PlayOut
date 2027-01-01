// Port of src/main/emulation/ps3-update-service.test.ts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    Game, PlayOutEvent, Ps3UpdateProgress, Ps3UpdateProgressPhase, Ps3UpdateResultOutcome,
};
use serde_json::json;
use sha1::{Digest, Sha1};
use tempfile::TempDir;

use super::ps3_hdd::ps3_dev0_dir;
use super::ps3_update_service::{
    create_ps3_update_service, Ps3UpdateLibrary, Ps3UpdateService, Ps3UpdateServiceDeps,
};
use super::ps3_updates::{update_list_url, FileFetch, FileFetchResponse, TextGet, TextGetResponse};
use crate::emulator_setup::types::{Runner, RunnerResult};
use crate::events::EventBus;
use crate::logger::Logger;

fn latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| c as u32 as u8).collect()
}

/// A PARAM.SFO with these string entries (format 0x0204, utf8 with a trailing null).
fn sfo(entries: &[(&str, &str)]) -> Vec<u8> {
    let key_table: Vec<u8> = entries
        .iter()
        .flat_map(|(k, _)| latin1(&format!("{k}\0")))
        .collect();
    let values: Vec<Vec<u8>> = entries
        .iter()
        .map(|(_, v)| latin1(&format!("{v}\0")))
        .collect();
    let index_size = 16 * entries.len();
    let key_start = 20 + index_size;
    let data_start = key_start + key_table.len();
    let mut header = vec![0u8; 20];
    header[0..4].copy_from_slice(&0x0050_5346u32.to_be_bytes());
    header[4..8].copy_from_slice(&0x0101u32.to_le_bytes());
    header[8..12].copy_from_slice(&(key_start as u32).to_le_bytes());
    header[12..16].copy_from_slice(&(data_start as u32).to_le_bytes());
    header[16..20].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    let mut index = vec![0u8; index_size];
    let mut key_offset = 0usize;
    let mut data_offset = 0usize;
    for (i, (k, _)) in entries.iter().enumerate() {
        let at = i * 16;
        let length = values[i].len() as u32;
        index[at..at + 2].copy_from_slice(&(key_offset as u16).to_le_bytes());
        index[at + 2..at + 4].copy_from_slice(&0x0204u16.to_le_bytes());
        index[at + 4..at + 8].copy_from_slice(&length.to_le_bytes());
        index[at + 8..at + 12].copy_from_slice(&length.to_le_bytes());
        index[at + 12..at + 16].copy_from_slice(&(data_offset as u32).to_le_bytes());
        key_offset += k.len() + 1;
        data_offset += values[i].len();
    }
    let mut out = header;
    out.extend(index);
    out.extend(key_table);
    for value in values {
        out.extend(value);
    }
    out
}

const SERIAL: &str = "BLUS30443";
const VERSION: &str = "01.02";
const DRAIN_ID: &str = "rom:drain";

/// The package: some bytes and a 32-byte trailer starting with their SHA-1, as a real PKG.
fn body() -> Vec<u8> {
    (0..2000usize).map(|i| ((i * 7) % 256) as u8).collect()
}

fn sha1_hex() -> String {
    hex::encode(Sha1::digest(body()))
}

fn pkg() -> Vec<u8> {
    let mut trailer = vec![0u8; 32];
    let digest = Sha1::digest(body());
    trailer[..digest.len()].copy_from_slice(&digest);
    let mut pkg = body();
    pkg.extend(trailer);
    pkg
}

fn pkg_url() -> String {
    format!(
        "http://b0.ww.np.dl.playstation.net/tppkg/np/{SERIAL}/x/UP0001-{SERIAL}_00-PATCH-A0102-V0100-PE.pkg"
    )
}

fn xml() -> String {
    format!(
        "<?xml version='1.0' encoding='UTF-8'?><titlepatch status=\"alive\" titleid=\"{SERIAL}\"><tag name=\"{SERIAL}_T2\"><package version=\"{VERSION}\" size=\"{}\" sha1sum=\"{}\" url=\"{}\" ps3_system_ver=\"04.4000\"/></tag></titlepatch>",
        pkg().len(),
        sha1_hex(),
        pkg_url()
    )
}

fn put(path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, data).expect("write");
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// What the fake `get` answers (the TS `get.mockImplementation`).
#[derive(Clone)]
enum GetMode {
    /// Sony's list for SERIAL, 404 for any other title.
    Sony,
    Throws(&'static str),
    Answers(u16, &'static str),
}

/// What the fake RPCS3 does (the TS `run.mockImplementation`).
#[derive(Clone)]
enum RunMode {
    /// Installs the package: its PARAM.SFO lands in dev_hdd0\game\<serial> with the package's version.
    Installs,
    Answers(i32, &'static str),
}

struct State {
    roms: PathBuf,
    emu: PathBuf,
    cache: PathBuf,
    games: Mutex<IndexMap<String, Game>>,
    events: Mutex<Vec<Ps3UpdateProgress>>,
    /// Every broadcast's channel-independent event name (the TS `emit` mock's first argument).
    emitted: Mutex<Vec<String>>,
    get_mode: Mutex<GetMode>,
    get_calls: Mutex<Vec<String>>,
    fetch_calls: Mutex<Vec<String>>,
    run_mode: Mutex<RunMode>,
    run_calls: Mutex<Vec<(String, Vec<String>)>>,
    rpcs3_running: AtomicBool,
    rpcs3_exe: Mutex<Option<PathBuf>>,
    auto_update: AtomicBool,
    /// How often automatic updates were asked about (the TS `auto` mock's calls).
    auto_calls: AtomicUsize,
    clock: AtomicI64,
    /// The end of the test is waiting for the services: the ROM folder reads as unset, so a job queued now
    /// touches no file.
    draining: AtomicBool,
    /// The dev_hdd0 the fake RPCS3 installs into (what its vfs.yml names).
    install_dev0: Mutex<PathBuf>,
}

struct FakeLibrary(Arc<State>);

impl Ps3UpdateLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.0.games.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.0.games.lock().get(id).cloned()
    }
}

/// The TS module state and `beforeEach`.
struct Env {
    tmp: TempDir,
    state: Arc<State>,
    /// Every service a test made, so the end of the test can wait for each one's work before the temp folder
    /// goes.
    services: Mutex<Vec<Arc<Ps3UpdateService>>>,
}

fn game_json(id: &str, title: &str, system_id: &str, rom_path: &str) -> serde_json::Value {
    json!({
        "id": id,
        "source": "rom",
        "externalId": format!("ps3/{id}"),
        "platformId": "ps3",
        "title": title,
        "sortTitle": title,
        "installed": true,
        "romPath": rom_path,
        "launch": { "kind": "emulator", "systemId": system_id, "romPath": rom_path },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    })
}

fn game_of(value: serde_json::Value) -> Game {
    serde_json::from_value(value).expect("a game record")
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("playout-ps3-update-service-")
            .tempdir()
            .expect("temp dir");
        let dir = tmp.path().to_path_buf();
        let emu = dir.join("Emulation");
        let state = Arc::new(State {
            roms: dir.join("roms"),
            cache: dir.join("cache"),
            games: Mutex::new(IndexMap::new()),
            events: Mutex::new(Vec::new()),
            emitted: Mutex::new(Vec::new()),
            get_mode: Mutex::new(GetMode::Sony),
            get_calls: Mutex::new(Vec::new()),
            fetch_calls: Mutex::new(Vec::new()),
            run_mode: Mutex::new(RunMode::Installs),
            run_calls: Mutex::new(Vec::new()),
            rpcs3_running: AtomicBool::new(false),
            rpcs3_exe: Mutex::new(None),
            auto_update: AtomicBool::new(true),
            auto_calls: AtomicUsize::new(0),
            clock: AtomicI64::new(1_000_000_000_000),
            draining: AtomicBool::new(false),
            install_dev0: Mutex::new(ps3_dev0_dir(&emu)),
            emu,
        });
        let env = Env {
            tmp,
            state,
            services: Mutex::new(Vec::new()),
        };
        let dev0 = env.state.install_dev0.lock().clone();
        let exe = env.fake_rpcs3("RPCS3", Some(&dev0));
        *env.state.rpcs3_exe.lock() = Some(exe);
        env
    }

    fn dir(&self) -> &Path {
        self.tmp.path()
    }

    /// A fake rpcs3.exe whose config\vfs.yml points /dev_hdd0/ at `dev0` (None: no vfs.yml, RPCS3's default).
    fn fake_rpcs3(&self, folder: &str, dev0: Option<&Path>) -> PathBuf {
        let exe = self.dir().join(folder).join("rpcs3.exe");
        put(&exe, "MZ");
        if let Some(dev0) = dev0 {
            put(
                self.dir().join(folder).join("config").join("vfs.yml"),
                [
                    "$(EmulatorDir): \"\"".to_string(),
                    format!("/dev_hdd0/: {}/", text(dev0).replace('\\', "/")),
                    "/dev_hdd1/: $(EmulatorDir)dev_hdd1/".to_string(),
                    String::new(),
                ]
                .join("\n"),
            );
        }
        exe
    }

    /// A PS3 disc folder game in the ROM folder (PS3_GAME\PARAM.SFO with its serial at 01.00).
    fn ps3_game(&self, id: &str, serial: &str, title: Option<&str>) -> Game {
        let folder: String = {
            // id.replace(/[^a-z0-9]+/gi, '_')
            let mut out = String::new();
            let mut in_run = false;
            for c in id.chars() {
                if c.is_ascii_alphanumeric() {
                    out.push(c);
                    in_run = false;
                } else if !in_run {
                    out.push('_');
                    in_run = true;
                }
            }
            out
        };
        let rom_path = self.state.roms.join("ps3").join(folder);
        put(
            rom_path.join("PS3_GAME").join("PARAM.SFO"),
            sfo(&[("TITLE_ID", serial), ("APP_VER", "01.00")]),
        );
        let game = game_of(game_json(id, title.unwrap_or(id), "ps3", &text(&rom_path)));
        self.state.games.lock().insert(id.to_string(), game.clone());
        game
    }

    fn deps(&self) -> Ps3UpdateServiceDeps {
        let state = &self.state;
        let events = {
            let state = state.clone();
            EventBus::with_broadcast(move |_channel, event| {
                state.emitted.lock().push(
                    serde_json::to_value(event)
                        .ok()
                        .and_then(|v| v.get("event").and_then(|e| e.as_str()).map(String::from))
                        .unwrap_or_default(),
                );
                if let PlayOutEvent::Ps3UpdateProgress(p) = event {
                    state.events.lock().push(p.clone());
                }
            })
        };
        let get: TextGet = {
            let state = state.clone();
            Arc::new(move |url, _signal| {
                state.get_calls.lock().push(url.clone());
                let mode = state.get_mode.lock().clone();
                async move {
                    match mode {
                        GetMode::Sony => Ok(if url == update_list_url(SERIAL) {
                            TextGetResponse {
                                status: 200,
                                body: xml(),
                            }
                        } else {
                            TextGetResponse {
                                status: 404,
                                body: String::new(),
                            }
                        }),
                        GetMode::Throws(message) => Err(anyhow::anyhow!(message)),
                        GetMode::Answers(status, body) => Ok(TextGetResponse {
                            status,
                            body: body.to_string(),
                        }),
                    }
                }
                .boxed()
            })
        };
        let fetch: FileFetch = {
            let state = state.clone();
            Arc::new(move |url, _signal| {
                state.fetch_calls.lock().push(url);
                async move {
                    let chunks: Vec<std::io::Result<Bytes>> = vec![Ok(Bytes::from(pkg()))];
                    Ok(FileFetchResponse {
                        status: 200,
                        content_length: None,
                        body: Some(futures::stream::iter(chunks).boxed()),
                    })
                }
                .boxed()
            })
        };
        let run: Runner = {
            let state = state.clone();
            Arc::new(move |exe, args, _options| {
                state
                    .run_calls
                    .lock()
                    .push((exe.to_string(), args.to_vec()));
                let mode = state.run_mode.lock().clone();
                let state = state.clone();
                let args = args.to_vec();
                async move {
                    match mode {
                        RunMode::Installs => {
                            let name = Path::new(&args[2])
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let version = name.split('-').next().unwrap_or_default().to_string();
                            let sfo_path = state
                                .install_dev0
                                .lock()
                                .join("game")
                                .join(SERIAL)
                                .join("PARAM.SFO");
                            put(
                                sfo_path,
                                sfo(&[("TITLE_ID", SERIAL), ("APP_VER", &version)]),
                            );
                            Ok(RunnerResult {
                                code: Some(0),
                                stdout: String::new(),
                                stderr: String::new(),
                            })
                        }
                        RunMode::Answers(code, stderr) => Ok(RunnerResult {
                            code: Some(code),
                            stdout: String::new(),
                            stderr: stderr.to_string(),
                        }),
                    }
                }
                .boxed()
            })
        };
        let (roots, emus, exes, running, auto, clock) = (
            state.clone(),
            state.clone(),
            state.clone(),
            state.clone(),
            state.clone(),
            state.clone(),
        );
        Ps3UpdateServiceDeps {
            library: Arc::new(FakeLibrary(state.clone())),
            roms_root: Arc::new(move || {
                (!roots.draining.load(Ordering::SeqCst)).then(|| roots.roms.clone())
            }),
            emulation_dir: Arc::new(move || emus.emu.clone()),
            rpcs3_exe: Arc::new(move || {
                let exe = exes.rpcs3_exe.lock().clone();
                async move { exe }.boxed()
            }),
            rpcs3_running: Arc::new(move || {
                let is_running = running.rpcs3_running.load(Ordering::SeqCst);
                async move { is_running }.boxed()
            }),
            auto_update: Arc::new(move || {
                auto.auto_calls.fetch_add(1, Ordering::SeqCst);
                auto.auto_update.load(Ordering::SeqCst)
            }),
            game_running: None,
            is_online: None,
            cache_dir: state.cache.clone(),
            events: Arc::new(events),
            log: Logger::silent(),
            run,
            get: Some(get),
            fetch: Some(fetch),
            now: Some(Arc::new(move || clock.clock.load(Ordering::SeqCst))),
            start_delay_ms: None,
            every_ms: None,
            kick_debounce_ms: None,
        }
    }

    /// The TS `make(over)`: `over` changes the deps.
    fn make(&self, over: impl FnOnce(&mut Ps3UpdateServiceDeps)) -> Arc<Ps3UpdateService> {
        let mut deps = self.deps();
        over(&mut deps);
        let service = Arc::new(create_ps3_update_service(deps));
        self.services.lock().push(service.clone());
        service
    }

    fn events(&self) -> Vec<Ps3UpdateProgress> {
        self.state.events.lock().clone()
    }

    fn phases(&self) -> Vec<Ps3UpdateProgressPhase> {
        self.events().into_iter().map(|e| e.phase).collect()
    }

    fn get_calls(&self) -> Vec<String> {
        self.state.get_calls.lock().clone()
    }

    fn fetch_calls(&self) -> Vec<String> {
        self.state.fetch_calls.lock().clone()
    }

    fn run_calls(&self) -> Vec<(String, Vec<String>)> {
        self.state.run_calls.lock().clone()
    }

    fn auto_calls(&self) -> usize {
        self.state.auto_calls.load(Ordering::SeqCst)
    }

    fn rpcs3_exe(&self) -> String {
        text(self.state.rpcs3_exe.lock().clone().expect("an rpcs3.exe"))
    }

    /// The TS `afterEach`: stops every service, then resolves once none is working in the temp folder any more.
    /// An automatic pass runs in the background and a test may end while its game is still being updated (the
    /// fake RPCS3 writing its PARAM.SFO, the package being deleted). dispose() lets no further game start, and the
    /// service updates one game at a time, so a menu update queued now runs after whatever is in flight; with the
    /// ROM folder unset it returns at once without touching a file.
    async fn settled(&self) {
        let services: Vec<Arc<Ps3UpdateService>> = self.services.lock().clone();
        for service in &services {
            service.dispose();
        }
        self.state.draining.store(true, Ordering::SeqCst);
        self.state.games.lock().insert(
            DRAIN_ID.to_string(),
            game_of(game_json(DRAIN_ID, "Drain", "ps3", "")),
        );
        for service in &services {
            assert_eq!(
                service.update_ps3_game(DRAIN_ID).await.message,
                "No ROM folder is set"
            );
        }
    }
}

async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// `vi.waitFor(() => expect(condition), { timeout })`.
async fn wait_for(what: &str, timeout_ms: u64, condition: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    while !condition() {
        assert!(
            started.elapsed() < Duration::from_millis(timeout_ms),
            "timed out waiting for {what}"
        );
        sleep(5).await;
    }
}

// --- createPs3UpdateService: Update PS3 game ---

#[tokio::test]
async fn downloads_installs_through_rpcs3_and_deletes_the_package() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, Some("The Game"));
    let result = env.make(|_| {}).update_ps3_game("rom:tlou").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Installed);
    assert_eq!(result.version.as_deref(), Some(VERSION));
    assert!(result.message.contains(VERSION));
    assert!(env.get_calls().contains(&update_list_url(SERIAL)));
    assert!(env.fetch_calls().contains(&pkg_url()));
    let runs = env.run_calls();
    assert_eq!(runs.len(), 1);
    let (exe, args) = &runs[0];
    assert_eq!(*exe, env.rpcs3_exe());
    assert_eq!(args[..2], ["--headless", "--installpkg"]);
    assert_eq!(
        args[2],
        text(
            env.state
                .cache
                .join(format!("{VERSION}-{}.pkg", sha1_hex()))
        )
    );
    // The package is gone once installed.
    assert_eq!(
        std::fs::read_dir(&env.state.cache)
            .expect("readdir")
            .count(),
        0
    );
    env.settled().await;
}

#[tokio::test]
async fn says_up_to_date_the_second_time() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    let s = env.make(|_| {});
    s.update_ps3_game("rom:tlou").await;
    let again = s.update_ps3_game("rom:tlou").await;
    assert_eq!(again.outcome, Ps3UpdateResultOutcome::UpToDate);
    assert_eq!(again.version.as_deref(), Some(VERSION));
    assert_eq!(env.run_calls().len(), 1);
    assert_eq!(env.fetch_calls().len(), 1);
    env.settled().await;
}

#[tokio::test]
async fn says_when_sony_lists_no_updates() {
    let env = Env::new();
    env.ps3_game("rom:x", "BLES00001", None);
    let result = env.make(|_| {}).update_ps3_game("rom:x").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::NoUpdates);
    assert_eq!(result.version, None);
    assert!(env.run_calls().is_empty());
    env.settled().await;
}

#[tokio::test]
async fn reports_its_progress_as_manual() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, Some("The Game"));
    env.make(|_| {}).update_ps3_game("rom:tlou").await;
    assert!(env
        .state
        .emitted
        .lock()
        .iter()
        .any(|name| name == "ps3-update:progress"));
    assert_eq!(
        env.phases(),
        vec![
            Ps3UpdateProgressPhase::Checking,
            Ps3UpdateProgressPhase::Downloading,
            Ps3UpdateProgressPhase::Installing,
            Ps3UpdateProgressPhase::Done
        ]
    );
    let events = env.events();
    assert!(events
        .iter()
        .all(|e| e.manual && e.game_id == "rom:tlou" && e.title == "The Game"));
    let size = pkg().len() as i64;
    assert_eq!(events[1].bytes, Some(size));
    assert_eq!(events[1].total, Some(size));
    assert_eq!(events[1].version.as_deref(), Some(VERSION));
    assert_eq!(events[3].version.as_deref(), Some(VERSION));
    env.settled().await;
}

#[tokio::test]
async fn refuses_while_rpcs3_is_running_without_running_anything() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    env.state.rpcs3_running.store(true, Ordering::SeqCst);
    let result = env.make(|_| {}).update_ps3_game("rom:tlou").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Failed);
    assert!(result.message.contains("RPCS3"));
    assert!(env.run_calls().is_empty());
    assert!(env.fetch_calls().is_empty());
    let last = env.events().pop().expect("an event");
    assert_eq!(last.phase, Ps3UpdateProgressPhase::Failed);
    assert!(last.manual);
    env.settled().await;
}

#[tokio::test]
async fn fails_without_rpcs3() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    *env.state.rpcs3_exe.lock() = None;
    let result = env.make(|_| {}).update_ps3_game("rom:tlou").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Failed);
    assert!(result.message.contains("RPCS3 is not installed"));
    assert!(env.run_calls().is_empty());
    env.settled().await;
}

#[tokio::test]
async fn fails_when_rpcs3_does_not_install_the_package() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    *env.state.run_mode.lock() = RunMode::Answers(1, "bad pkg\n");
    let result = env.make(|_| {}).update_ps3_game("rom:tlou").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Failed);
    assert_eq!(result.version.as_deref(), Some("01.00"));
    assert!(result.message.contains("did not install"));
    assert!(result.message.contains("exit 1: bad pkg"));
    env.settled().await;
}

#[tokio::test]
async fn fails_when_sonys_server_cannot_be_reached() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    *env.state.get_mode.lock() = GetMode::Throws("ECONNRESET");
    let service = env.make(|_| {});
    let result = service.update_ps3_game("rom:tlou").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Failed);
    let at = result
        .message
        .find("could not be reached")
        .expect("could not be reached");
    assert!(result.message[at..].contains("ECONNRESET"));
    // A server error answer fails too.
    *env.state.get_mode.lock() = GetMode::Answers(503, "busy");
    assert!(service
        .update_ps3_game("rom:tlou")
        .await
        .message
        .contains("503"));
    env.settled().await;
}

#[tokio::test]
async fn fails_for_a_game_that_is_not_a_ps3_game_on_this_pc() {
    let env = Env::new();
    let s = env.make(|_| {});
    assert_eq!(
        s.update_ps3_game("missing").await.outcome,
        Ps3UpdateResultOutcome::Failed
    );
    let g = env.ps3_game("rom:psx", SERIAL, None);
    let rom_path = g.rom_path.clone().expect("a rom path");
    env.state.games.lock().insert(
        "rom:psx".to_string(),
        game_of(game_json("rom:psx", "rom:psx", "psx", &rom_path)),
    );
    let psx = s.update_ps3_game("rom:psx").await;
    assert_eq!(psx.outcome, Ps3UpdateResultOutcome::Failed);
    assert_eq!(psx.message, "That is not a PS3 game on this PC");
    let mut remote = game_json("rom:remote", "rom:psx", "ps3", &rom_path);
    remote["remote"] = json!({
        "hostId": "host",
        "hostName": "Host",
        "hostGameId": "rom:psx",
        "streamable": true,
        "downloadable": true
    });
    env.state
        .games
        .lock()
        .insert("rom:remote".to_string(), game_of(remote));
    assert_eq!(
        s.update_ps3_game("rom:remote").await.outcome,
        Ps3UpdateResultOutcome::Failed
    );
    assert!(env.get_calls().is_empty());
    env.settled().await;
}

#[tokio::test]
async fn fails_for_a_ps3_game_without_a_serial() {
    let env = Env::new();
    let rom_path = env.state.roms.join("ps3").join("NoSerial.iso");
    put(&rom_path, "not a disc image");
    env.state.games.lock().insert(
        "rom:n".to_string(),
        game_of(game_json("rom:n", "No Serial", "ps3", &text(&rom_path))),
    );
    let result = env.make(|_| {}).update_ps3_game("rom:n").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Failed);
    assert!(result.message.contains("No PS3 serial"));
    env.settled().await;
}

/// Not in the TS tests: a promise runs whoever waits for it, a Rust future only while it is polled.
#[tokio::test]
async fn finishes_the_update_when_the_caller_goes_away() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    let s = env.make(|_| {});
    // Asked once, then dropped.
    assert!(s.update_ps3_game("rom:tlou").now_or_never().is_none());
    wait_for("the done report", 5000, || {
        env.phases().last() == Some(&Ps3UpdateProgressPhase::Done)
    })
    .await;
    assert_eq!(env.run_calls().len(), 1);
    env.settled().await;
}

// --- createPs3UpdateService: automatic updates ---

#[tokio::test]
async fn does_nothing_when_automatic_updates_are_off() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    env.state.auto_update.store(false, Ordering::SeqCst);
    env.make(|d| d.start_delay_ms = Some(1)).start();
    sleep(60).await;
    assert!(env.get_calls().is_empty());
    assert!(env.run_calls().is_empty());
    env.settled().await;
}

#[tokio::test]
async fn does_nothing_while_the_pc_is_offline() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    env.make(|d| {
        d.start_delay_ms = Some(1);
        d.is_online = Some(Arc::new(|| false));
    })
    .start();
    sleep(60).await;
    assert!(env.get_calls().is_empty());
    env.settled().await;
}

#[tokio::test]
async fn installs_after_start_reporting_as_automatic() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    env.make(|d| d.start_delay_ms = Some(1)).start();
    wait_for("the done report", 5000, || {
        env.phases().last() == Some(&Ps3UpdateProgressPhase::Done)
    })
    .await;
    assert_eq!(env.run_calls().len(), 1);
    let events = env.events();
    assert!(!events.is_empty());
    assert!(events.iter().all(|e| !e.manual));
    // The automatic pass does not report checking.
    assert!(!env.phases().contains(&Ps3UpdateProgressPhase::Checking));
    env.settled().await;
}

#[tokio::test]
async fn kick_checks_only_the_ps3_games_added_since() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    let s = env.make(|d| {
        d.start_delay_ms = Some(1);
        d.kick_debounce_ms = Some(1);
    });
    s.start();
    wait_for("the install", 5000, || env.run_calls().len() == 1).await;
    wait_for("the list request", 1000, || env.get_calls().len() == 1).await;
    // The first pass has finished (a kick before that runs a full pass, by design).
    wait_for("the done report", 5000, || {
        env.phases().contains(&Ps3UpdateProgressPhase::Done)
    })
    .await;
    sleep(30).await;
    // A day later, so the first game would be asked for again by a full pass.
    env.state
        .clock
        .fetch_add(2 * 24 * 60 * 60 * 1000, Ordering::SeqCst);
    env.ps3_game("rom:new", "BLES00002", None);
    s.kick();
    wait_for("the second list request", 5000, || {
        env.get_calls().len() == 2
    })
    .await;
    sleep(50).await;
    assert_eq!(env.get_calls().len(), 2);
    assert_eq!(env.get_calls()[1], update_list_url("BLES00002"));
    env.settled().await;
}

#[tokio::test]
async fn kick_does_nothing_when_no_ps3_game_was_added() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    let s = env.make(|d| {
        d.start_delay_ms = Some(1);
        d.kick_debounce_ms = Some(1);
    });
    s.start();
    wait_for("the install", 5000, || env.run_calls().len() == 1).await;
    // The first pass has finished (a kick before that runs a full pass, by design).
    wait_for("the done report", 5000, || {
        env.phases().contains(&Ps3UpdateProgressPhase::Done)
    })
    .await;
    sleep(30).await;
    env.state
        .clock
        .fetch_add(2 * 24 * 60 * 60 * 1000, Ordering::SeqCst);
    s.kick();
    sleep(60).await;
    assert_eq!(env.get_calls().len(), 1);
    env.settled().await;
}

#[tokio::test]
async fn waits_while_rpcs3_is_running_as_automatic() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    env.state.rpcs3_running.store(true, Ordering::SeqCst);
    env.make(|d| d.start_delay_ms = Some(1)).start();
    wait_for("the waiting report", 5000, || {
        env.phases().last() == Some(&Ps3UpdateProgressPhase::Waiting)
    })
    .await;
    let last = env.events().pop().expect("an event");
    assert!(!last.manual);
    assert!(last.message.is_some_and(|m| m.contains("RPCS3")));
    assert!(env.run_calls().is_empty());
    env.settled().await;
}

#[tokio::test]
async fn dispose_stops_the_timers() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    let s = env.make(|d| {
        d.start_delay_ms = Some(20);
        d.kick_debounce_ms = Some(20);
    });
    s.start();
    s.kick();
    s.dispose();
    sleep(100).await;
    assert!(env.get_calls().is_empty());
    // Starting or kicking after dispose does nothing either.
    s.start();
    s.kick();
    sleep(60).await;
    assert!(env.get_calls().is_empty());
    env.settled().await;
}

#[tokio::test]
async fn dispose_stops_the_periodic_pass() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    env.state.auto_update.store(false, Ordering::SeqCst);
    let s = env.make(|d| {
        d.start_delay_ms = Some(1);
        d.every_ms = Some(10);
    });
    s.start();
    wait_for("two passes", 5000, || env.auto_calls() >= 2).await;
    s.dispose();
    // A pass that was already running may still ask once more; then nothing.
    sleep(20).await;
    let calls = env.auto_calls();
    sleep(80).await;
    assert_eq!(env.auto_calls(), calls);
    env.settled().await;
}

#[tokio::test]
async fn does_nothing_while_a_game_is_running_but_the_menu_still_updates() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    let s = env.make(|d| {
        d.start_delay_ms = Some(1);
        d.game_running = Some(Arc::new(|| true));
    });
    s.start();
    sleep(60).await;
    assert!(env.get_calls().is_empty());
    let result = s.update_ps3_game("rom:tlou").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Installed);
    assert_eq!(result.version.as_deref(), Some(VERSION));
    env.settled().await;
}

#[tokio::test]
async fn kick_does_nothing_before_the_first_pass() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    let s = env.make(|d| {
        d.start_delay_ms = Some(60_000);
        d.kick_debounce_ms = Some(1);
    });
    s.start();
    s.kick();
    sleep(60).await;
    assert!(env.get_calls().is_empty());
    // Without start() at all, too.
    env.make(|d| d.kick_debounce_ms = Some(1)).kick();
    sleep(30).await;
    assert!(env.get_calls().is_empty());
    env.settled().await;
}

#[tokio::test]
async fn kick_runs_a_full_pass_when_the_first_pass_found_automatic_updates_off() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    env.state.auto_update.store(false, Ordering::SeqCst);
    let s = env.make(|d| {
        d.start_delay_ms = Some(1);
        d.kick_debounce_ms = Some(1);
    });
    s.start();
    wait_for("the first pass", 5000, || env.auto_calls() > 0).await;
    assert!(env.get_calls().is_empty());
    // Turned on later: the next library change checks every PS3 game, not only new ones.
    env.state.auto_update.store(true, Ordering::SeqCst);
    s.kick();
    wait_for("the install", 5000, || env.run_calls().len() == 1).await;
    assert!(env.get_calls().contains(&update_list_url(SERIAL)));
    env.settled().await;
}

/// Not in the TS tests: the library may tell its changes from a thread outside the runtime.
#[tokio::test]
async fn kick_works_from_a_thread_outside_the_runtime() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    env.state.auto_update.store(false, Ordering::SeqCst);
    let s = env.make(|d| {
        d.start_delay_ms = Some(1);
        d.kick_debounce_ms = Some(1);
    });
    s.start();
    wait_for("the first pass", 5000, || env.auto_calls() > 0).await;
    env.state.auto_update.store(true, Ordering::SeqCst);
    let kicked = {
        let s = s.clone();
        std::thread::spawn(move || s.kick()).join()
    };
    assert!(kicked.is_ok());
    wait_for("the install", 5000, || env.run_calls().len() == 1).await;
    env.settled().await;
}

#[tokio::test]
async fn kick_runs_a_full_pass_when_the_first_pass_found_a_game_running() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    let playing = Arc::new(AtomicBool::new(true));
    let s = env.make(|d| {
        let playing = playing.clone();
        d.start_delay_ms = Some(1);
        d.kick_debounce_ms = Some(1);
        d.game_running = Some(Arc::new(move || playing.load(Ordering::SeqCst)));
    });
    s.start();
    sleep(40).await;
    assert!(env.get_calls().is_empty());
    playing.store(false, Ordering::SeqCst);
    s.kick();
    wait_for("the install", 5000, || env.run_calls().len() == 1).await;
    env.settled().await;
}

#[tokio::test]
async fn dispose_cancels_a_pending_kick() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    env.state.auto_update.store(false, Ordering::SeqCst);
    let s = env.make(|d| {
        d.start_delay_ms = Some(1);
        d.kick_debounce_ms = Some(30);
    });
    s.start();
    wait_for("the first pass", 5000, || env.auto_calls() > 0).await;
    env.state.auto_update.store(true, Ordering::SeqCst);
    s.kick();
    s.dispose();
    sleep(100).await;
    assert!(env.get_calls().is_empty());
    env.settled().await;
}

// --- createPs3UpdateService: the RPCS3 in use's dev_hdd0 ---

#[tokio::test]
async fn reads_the_installed_version_in_the_exes_vfs_yml_dev_hdd0_not_playouts_own() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    // The update is in PlayOut's PS3 HDD, but this RPCS3 (no vfs.yml) uses the dev_hdd0 next to it.
    put(
        ps3_dev0_dir(&env.state.emu)
            .join("game")
            .join(SERIAL)
            .join("PARAM.SFO"),
        sfo(&[("TITLE_ID", SERIAL), ("APP_VER", VERSION)]),
    );
    let exe = env.fake_rpcs3("OtherRPCS3", None);
    *env.state.rpcs3_exe.lock() = Some(exe);
    *env.state.install_dev0.lock() = env.dir().join("OtherRPCS3").join("dev_hdd0");
    let s = env.make(|_| {});
    let result = s.update_ps3_game("rom:tlou").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Installed);
    assert_eq!(result.version.as_deref(), Some(VERSION));
    let runs = env.run_calls();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].0, env.rpcs3_exe());
    // Now in the RPCS3's own dev_hdd0: up to date.
    assert_eq!(
        s.update_ps3_game("rom:tlou").await.outcome,
        Ps3UpdateResultOutcome::UpToDate
    );
    env.settled().await;
}

#[tokio::test]
async fn is_up_to_date_when_the_exes_dev_hdd0_already_holds_the_update() {
    let env = Env::new();
    env.ps3_game("rom:tlou", SERIAL, None);
    let custom = env.dir().join("Custom HDD");
    let exe = env.fake_rpcs3("CustomRPCS3", Some(&custom));
    *env.state.rpcs3_exe.lock() = Some(exe);
    put(
        custom.join("game").join(SERIAL).join("PARAM.SFO"),
        sfo(&[("TITLE_ID", SERIAL), ("APP_VER", VERSION)]),
    );
    let result = env.make(|_| {}).update_ps3_game("rom:tlou").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::UpToDate);
    assert_eq!(result.version.as_deref(), Some(VERSION));
    assert!(env.fetch_calls().is_empty());
    assert!(env.run_calls().is_empty());
    env.settled().await;
}

/// A game installed in `dev0`, as the ROM scan lists it.
fn installed_game(env: &Env, dev0: &Path) {
    let folder = dev0.join("game").join(SERIAL);
    put(
        folder.join("PARAM.SFO"),
        sfo(&[("TITLE_ID", SERIAL), ("APP_VER", "01.00")]),
    );
    let mut game = game_json("rom:hdd", "Installed", "ps3", &text(&folder));
    game["extra"] = serde_json::json!({ "directory": true, "ps3Hdd": true });
    let game = game_of(game);
    env.state.games.lock().insert(game.id.clone(), game);
}

#[tokio::test]
async fn updates_an_installed_game_only_in_the_hard_drive_rpcs3_uses() {
    let env = Env::new();
    let dev0 = env.state.install_dev0.lock().clone();
    installed_game(&env, &dev0);
    let result = env.make(|_| {}).update_ps3_game("rom:hdd").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Installed);
    env.settled().await;

    let env = Env::new();
    installed_game(&env, &env.dir().join("other").join("dev_hdd0"));
    let result = env.make(|_| {}).update_ps3_game("rom:hdd").await;
    assert_eq!(result.outcome, Ps3UpdateResultOutcome::Failed);
    assert!(result.message.contains("hard drive"), "{}", result.message);
    assert_eq!(env.get_calls(), Vec::<String>::new());
    assert!(env.run_calls().is_empty());
}
