use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    Game, LibraryChangedPayload, LibraryChangedReason, PlayOutEvent, PlayOutEventName,
    SteamDlcAppliedPayload, SteamDlcInfo, SteamDlcItem, SteamDlcResult,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::Notify;

use crate::events::EventBus;
use crate::home_button::io::{CommandResult, HomeButtonIo, RunCommand};
use crate::logger::Logger;

use super::acf::read_acf_dlc;
use super::service::{
    create_steam_dlc_service, dlc_list_failed_message, game_running_message,
    running_check_failed_message, steam_downloading_message, SteamDlcDeps, SteamDlcIo,
    SteamDlcLibrary, SteamDlcService, SteamPaths,
};
use super::steamcmd::SteamcmdDlc;

const ROOT: &str = "C:\\Steam";
const LIB: &str = "D:\\SteamLibrary";
const ACF_PATH: &str = "D:\\SteamLibrary\\steamapps\\appmanifest_251470.acf";
const OTHER_ACF: &str = "C:\\Steam\\steamapps\\appmanifest_10.acf";
const STEAM_EXE: &str = "C:\\Steam\\steam.exe";
const GAME: &str = "steam:251470";
const DOWNLOADING_ACF: &str = "\"AppState\"\n{\n\t\"StateFlags\"\t\t\"1030\"\n}\n";

/// The game's manifest with `UserConfig.DisabledDLC` and `MountedConfig.DisabledDLC` (None: no such key).
fn acf(user: Option<&str>, mounted: Option<&str>) -> String {
    let disabled = |value: Option<&str>| {
        value.map_or(String::new(), |v| {
            format!("\t\t\"DisabledDLC\"\t\t\"{v}\"\n")
        })
    };
    [
        "\"AppState\"\n{\n\t\"appid\"\t\t\"251470\"\n\t\"StateFlags\"\t\t\"4\"\n",
        "\t\"InstalledDepots\"\n\t{\n\t\t\"337841\"\n\t\t{\n",
        "\t\t\t\"manifest\"\t\t\"456\"\n\t\t\t\"dlcappid\"\t\t\"337840\"\n\t\t}\n\t}\n",
        "\t\"UserConfig\"\n\t{\n",
        &disabled(user),
        "\t\t\"language\"\t\t\"english\"\n\t}\n",
        "\t\"MountedConfig\"\n\t{\n",
        &disabled(mounted),
        "\t\t\"language\"\t\t\"english\"\n\t}\n}\n",
    ]
    .concat()
}

fn game_with(over: Value) -> Game {
    let install_dir = format!("{LIB}\\steamapps\\common\\TowerFall");
    let mut record = json!({
        "id": GAME,
        "source": "steam",
        "externalId": "251470",
        "platformId": "pc",
        "title": "TowerFall Ascension",
        "sortTitle": "towerfall ascension",
        "installed": true,
        "installDir": install_dir,
        "launch": { "kind": "uri", "uri": "steam://rungameid/251470" },
        "tracking": { "mode": "installDir", "installDir": install_dir },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    for (key, value) in over.as_object().unwrap() {
        record[key] = value.clone();
    }
    serde_json::from_value(record).expect("a game record")
}

fn game() -> Game {
    game_with(json!({}))
}

fn game_not_installed() -> Game {
    game_with(json!({ "installed": false, "installDir": null }))
}

/// What the fake `sleep` does.
#[derive(Clone, Copy, PartialEq)]
enum SleepMode {
    Immediate,
    /// Until `release` is notified.
    Held,
    Never,
}

struct SteamState {
    running: bool,
    closes_after_polls: u32,
    running_app_id: i64,
    polls: u32,
    closing: bool,
    /// reg.exe query fails with an error code (not 0 "found", not 1 "missing").
    reg_fails: bool,
    sleep: SleepMode,
}

struct FakeSteam {
    files: Mutex<IndexMap<String, String>>,
    spawned: Mutex<Vec<Vec<String>>>,
    state: Mutex<SteamState>,
    asleep: Notify,
    release: Notify,
}

impl FakeSteam {
    fn new() -> Arc<Self> {
        Arc::new(FakeSteam {
            files: Mutex::new(IndexMap::new()),
            spawned: Mutex::new(Vec::new()),
            state: Mutex::new(SteamState {
                running: true,
                closes_after_polls: 2,
                running_app_id: 0,
                polls: 0,
                closing: false,
                reg_fails: false,
                sleep: SleepMode::Immediate,
            }),
            asleep: Notify::new(),
            release: Notify::new(),
        })
    }

    fn command(&self, file: &str, args: &[String]) -> CommandResult {
        let mut state = self.state.lock();
        let answer = |code: i32, stdout: String, stderr: &str| CommandResult {
            code: Some(code),
            stdout,
            stderr: stderr.to_string(),
        };
        if file == "tasklist.exe" {
            if state.closing {
                state.polls += 1;
                if state.polls >= state.closes_after_polls {
                    state.closing = false;
                    state.running = false;
                }
            }
            let steam = if state.running {
                "\"steam.exe\",\"1234\"\r\n"
            } else {
                ""
            };
            return answer(0, format!("\"System\",\"4\"\r\n{steam}"), "");
        }
        if file == "reg.exe" && args.first().is_some_and(|a| a == "query") {
            if state.reg_fails {
                return answer(5, String::new(), "ERROR: Access is denied.");
            }
            return answer(
                0,
                format!(
                    "\r\nHKEY_CURRENT_USER\\Software\\Valve\\Steam\r\n    RunningAppID    REG_DWORD    0x{:x}\r\n",
                    state.running_app_id
                ),
                "",
            );
        }
        answer(1, String::new(), "unexpected")
    }

    fn file(&self, path: &str) -> Option<String> {
        self.files.lock().get(path).cloned()
    }

    fn set_file(&self, path: &str, text: impl Into<String>) {
        self.files.lock().insert(path.to_string(), text.into());
    }

    fn delete_file(&self, path: &str) {
        self.files.lock().shift_remove(path);
    }

    fn spawned(&self) -> Vec<Vec<String>> {
        self.spawned.lock().clone()
    }

    fn spawned_args(&self) -> Vec<String> {
        self.spawned.lock().iter().map(|s| s[1].clone()).collect()
    }
}

fn key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The io over the fake; a handle, as `run` hands out a closure that keeps it.
struct FakeIo(Arc<FakeSteam>);

#[async_trait]
impl HomeButtonIo for FakeIo {
    fn run(&self) -> RunCommand {
        let steam = self.0.clone();
        Arc::new(move |file, args, _options| {
            let result = steam.command(file, args);
            async move { result }.boxed()
        })
    }

    async fn read_file(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.0.file(&key(path)).map(String::into_bytes))
    }

    async fn write_file(&self, path: &Path, data: &[u8]) -> anyhow::Result<()> {
        self.0
            .set_file(&key(path), String::from_utf8_lossy(data).into_owned());
        Ok(())
    }

    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let mut files = self.0.files.lock();
        let text = files
            .shift_remove(&key(from))
            .ok_or_else(|| anyhow::anyhow!("ENOENT"))?;
        files.insert(key(to), text);
        Ok(())
    }

    async fn copy_file(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let text = self
            .0
            .file(&key(from))
            .ok_or_else(|| anyhow::anyhow!("ENOENT"))?;
        self.0.set_file(&key(to), text);
        Ok(())
    }

    async fn mkdir(&self, _path: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    async fn exists(&self, path: &Path) -> bool {
        self.0.files.lock().contains_key(&key(path))
    }

    fn spawn_detached(&self, file: &str, args: &[String]) {
        let mut line = vec![file.to_string()];
        line.extend(args.iter().cloned());
        self.0.spawned.lock().push(line);
        let mut state = self.0.state.lock();
        match args.first().map(String::as_str) {
            Some("-shutdown") => {
                state.closing = true;
                state.polls = 0;
            }
            Some("-silent") => state.running = true,
            _ => {}
        }
    }

    async fn sleep(&self, _ms: u64) {
        let mode = self.0.state.lock().sleep;
        if mode == SleepMode::Immediate {
            return;
        }
        self.0.asleep.notify_one();
        if mode == SleepMode::Never {
            std::future::pending::<()>().await;
        }
        self.0.release.notified().await;
    }

    fn env(&self, _name: &str) -> Option<String> {
        None
    }
}

#[async_trait]
impl SteamDlcIo for FakeIo {
    async fn list_dir(&self, path: &Path) -> Vec<String> {
        let prefix = format!("{}\\", key(path));
        self.0
            .files
            .lock()
            .keys()
            .filter_map(|file| file.strip_prefix(&prefix))
            .filter(|name| !name.contains('\\'))
            .map(str::to_string)
            .collect()
    }
}

#[derive(Default)]
struct FakeLibrary(Mutex<HashMap<String, Game>>);

impl SteamDlcLibrary for FakeLibrary {
    fn get_game(&self, id: &str) -> Option<Game> {
        self.0.lock().get(id).cloned()
    }
}

struct Setup {
    dir: TempDir,
    steam: Arc<FakeSteam>,
    service: SteamDlcService,
    events: Arc<EventBus>,
    applied: Arc<Mutex<Vec<SteamDlcAppliedPayload>>>,
    library: Arc<FakeLibrary>,
    opened: Arc<Mutex<Vec<String>>>,
}

fn dlc(app_id: i64, size_bytes: Option<i64>, steam_only: bool) -> SteamcmdDlc {
    SteamcmdDlc {
        app_id,
        size_bytes,
        steam_only,
    }
}

/// `setup({ games, ...over })`: `over` changes the dependencies.
fn setup_with(games: Vec<Game>, over: impl FnOnce(&mut SteamDlcDeps)) -> Setup {
    let dir = tempfile::Builder::new()
        .prefix("playout-steam-dlc-")
        .tempdir()
        .expect("temp dir");
    let steam = FakeSteam::new();
    steam.set_file(ACF_PATH, acf(None, None));
    steam.set_file(
        OTHER_ACF,
        "\"AppState\"\n{\n\t\"appid\"\t\t\"10\"\n\t\"StateFlags\"\t\t\"4\"\n}\n",
    );
    let events = Arc::new(EventBus::default());
    let applied = Arc::new(Mutex::new(Vec::new()));
    let seen = applied.clone();
    let _ = events.on(PlayOutEventName::SteamDlcApplied, move |event| {
        if let PlayOutEvent::SteamDlcApplied(payload) = event {
            seen.lock().push(payload.clone());
        }
    });
    let library = Arc::new(FakeLibrary(Mutex::new(
        games.into_iter().map(|g| (g.id.clone(), g)).collect(),
    )));
    let opened = Arc::new(Mutex::new(Vec::new()));
    let opened_uris = opened.clone();
    let mut deps = SteamDlcDeps {
        library: library.clone(),
        events: events.clone(),
        log: Logger::silent(),
        plans_file: plans_path(&dir),
        game_running: Arc::new(|| false),
        open_external: Arc::new(move |uri| {
            opened_uris.lock().push(uri.to_string());
            async { Ok(()) }.boxed()
        }),
        owned_apps: Some(Arc::new(|| {
            async { Some(HashSet::from([251470, 337850, 337870])) }.boxed()
        })),
        install_active: None,
        io: Some(Arc::new(FakeIo(steam.clone()))),
        steam_paths: Some(Arc::new(|| {
            async {
                SteamPaths {
                    root: Some(ROOT.to_string()),
                    libraries: vec![ROOT.to_string(), LIB.to_string()],
                }
            }
            .boxed()
        })),
        app_dlc: Some(Arc::new(|_| {
            async {
                Ok(vec![
                    dlc(337840, Some(200), false),
                    dlc(337850, None, false),
                    dlc(337860, Some(10), false),
                    dlc(337870, Some(5), true),
                ])
            }
            .boxed()
        })),
        names: Some(Arc::new(|_| {
            async {
                Ok(HashMap::from([
                    (337840, "Dark World".to_string()),
                    (337850, "Bonus Pack".to_string()),
                    (337870, "Workshop Tools".to_string()),
                ]))
            }
            .boxed()
        })),
        now: None,
        shutdown_timeout_ms: None,
        poll_ms: None,
        retry_ms: Some(60_000),
        change_delay_ms: Some(1),
        start_delay_ms: Some(1),
    };
    over(&mut deps);
    Setup {
        dir,
        steam,
        service: create_steam_dlc_service(deps),
        events,
        applied,
        library,
        opened,
    }
}

fn setup() -> Setup {
    setup_with(vec![game()], |_| {})
}

/// The setup of the plan tests. Ownership unknown (not signed in to Steam in PlayOut): every listed DLC can be
/// switched.
fn plan_setup(games: Vec<Game>, over: impl FnOnce(&mut SteamDlcDeps)) -> Setup {
    setup_with(games, |deps| {
        deps.owned_apps = Some(Arc::new(|| async { None }.boxed()));
        over(deps);
    })
}

/// A game not installed yet, without a manifest.
fn not_installed_setup(over: impl FnOnce(&mut SteamDlcDeps)) -> Setup {
    let t = plan_setup(vec![game_not_installed()], over);
    t.steam.delete_file(ACF_PATH);
    t
}

/// The plan setup with a plan saved before the service loads it (as one left by an earlier PlayOut run).
fn saved_plan_setup(disabled: &[i64], over: impl FnOnce(&mut SteamDlcDeps)) -> Setup {
    let t = plan_setup(vec![game()], over);
    let plan = json!({
        "version": 1,
        "plans": {
            GAME: {
                "appId": 251470,
                "createdAt": chrono::Utc::now().to_rfc3339(),
                "disabled": disabled
            }
        }
    });
    // The service reads the file on its first call.
    std::fs::write(plans_path(&t.dir), plan.to_string()).unwrap();
    t
}

fn plans_path(dir: &TempDir) -> PathBuf {
    dir.path().join("steam-dlc-plans.json")
}

impl Setup {
    fn user_disabled(&self) -> Vec<i64> {
        read_acf_dlc(&self.steam.file(ACF_PATH).unwrap_or_default())
            .unwrap()
            .user_disabled
    }

    async fn info(&self) -> SteamDlcInfo {
        self.service.steam_dlc(GAME).await.unwrap()
    }

    async fn set(&self, disabled: &[i64]) -> SteamDlcResult {
        self.service.set_steam_dlc(GAME, disabled).await.unwrap()
    }

    fn plans_file(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(plans_path(&self.dir)).unwrap()).unwrap()
    }

    fn saved_disabled(&self) -> Value {
        self.plans_file()["plans"][GAME]["disabled"].clone()
    }

    /// The install finished: the game is installed and Steam wrote its manifest.
    fn install(&self) {
        self.library.0.lock().insert(GAME.to_string(), game());
        self.steam.set_file(ACF_PATH, acf(None, None));
    }

    fn applied(&self) -> Vec<SteamDlcAppliedPayload> {
        self.applied.lock().clone()
    }
}

fn no_plans() -> Value {
    json!({ "version": 1, "plans": {} })
}

fn error_result(error: impl Into<String>) -> SteamDlcResult {
    SteamDlcResult {
        ok: false,
        error: Some(error.into()),
        ..Default::default()
    }
}

fn ok_result(restarted_steam: bool) -> SteamDlcResult {
    SteamDlcResult {
        ok: true,
        restarted_steam: Some(restarted_steam),
        ..Default::default()
    }
}

fn planned_result() -> SteamDlcResult {
    SteamDlcResult {
        ok: true,
        planned: Some(true),
        ..Default::default()
    }
}

fn applied_ok() -> SteamDlcAppliedPayload {
    SteamDlcAppliedPayload {
        game_id: GAME.to_string(),
        title: "TowerFall Ascension".to_string(),
        ok: true,
        error: None,
    }
}

fn commands(args: &[&str]) -> Vec<Vec<String>> {
    args.iter()
        .map(|arg| vec![STEAM_EXE.to_string(), arg.to_string()])
        .collect()
}

fn no_commands() -> Vec<Vec<String>> {
    Vec::new()
}

fn offline(deps: &mut SteamDlcDeps) {
    deps.app_dlc = Some(Arc::new(|_| {
        async { Err(anyhow::anyhow!("offline")) }.boxed()
    }));
}

/// `now: () => clock`, starting at 2026-11-15T00:00:00Z.
fn clock_at_start() -> Arc<AtomicI64> {
    Arc::new(AtomicI64::new(
        chrono::DateTime::parse_from_rfc3339("2026-11-15T00:00:00Z")
            .unwrap()
            .timestamp_millis(),
    ))
}

fn now_of(clock: &Arc<AtomicI64>) -> Option<Arc<dyn Fn() -> i64 + Send + Sync>> {
    let clock = clock.clone();
    Some(Arc::new(move || clock.load(Ordering::SeqCst)))
}

// steamDlc

#[tokio::test]
async fn lists_owned_dlc_by_name_with_steam_state_and_counts_the_ones_not_owned() {
    let t = setup();
    t.steam.set_file(ACF_PATH, acf(Some("337840"), Some("")));
    assert_eq!(
        t.info().await,
        SteamDlcInfo {
            game_id: GAME.to_string(),
            app_id: 251470,
            installed: true,
            dlc: vec![
                SteamDlcItem {
                    app_id: 337850,
                    name: "Bonus Pack".to_string(),
                    size_bytes: None,
                    owned: Some(true),
                    enabled: true,
                    installed: false,
                    pending: false,
                    steam_only: false,
                },
                SteamDlcItem {
                    // Installed content counts as owned.
                    app_id: 337840,
                    name: "Dark World".to_string(),
                    size_bytes: Some(200),
                    owned: Some(true),
                    enabled: false,
                    installed: true,
                    pending: true,
                    steam_only: false,
                },
                SteamDlcItem {
                    app_id: 337870,
                    name: "Workshop Tools".to_string(),
                    size_bytes: Some(5),
                    owned: Some(true),
                    enabled: true,
                    installed: false,
                    pending: false,
                    steam_only: true,
                },
            ],
            not_owned_count: 1,
            steam_running: true,
            blocked: None,
            planned_disabled: None,
            error: None,
        }
    );
}

#[tokio::test]
async fn leaves_ownership_unknown_without_a_steam_sign_in_with_a_fallback_name() {
    let t = setup_with(vec![game()], |deps| {
        deps.owned_apps = Some(Arc::new(|| async { None }.boxed()));
        deps.names = Some(Arc::new(|_| async { Ok(HashMap::new()) }.boxed()));
    });
    let info = t.info().await;
    assert_eq!(info.not_owned_count, 0);
    let listed: Vec<(&str, Option<bool>)> = info
        .dlc
        .iter()
        .map(|d| (d.name.as_str(), d.owned))
        .collect();
    assert_eq!(
        listed,
        vec![
            ("DLC 337840", Some(true)),
            ("DLC 337850", None),
            ("DLC 337860", None),
            ("DLC 337870", None),
        ]
    );
}

// Not in the TS tests: `localeCompare` itself is what they relied on. The order is what Node gives.
#[tokio::test]
async fn orders_dlc_names_as_locale_compare_does() {
    let names = [
        "Pack 10",
        "pack 2",
        "eclair",
        "Éclair",
        "Pack – Gold",
        "Pack: Gold",
        "Pack’s End",
        "Pack a",
        "Pack® Z",
    ];
    let t = setup_with(vec![game_not_installed()], |deps| {
        deps.owned_apps = None;
        deps.app_dlc = Some(Arc::new(move |_| {
            let list = (1..=names.len() as i64).map(|id| dlc(id, None, false));
            let list: Vec<SteamcmdDlc> = list.collect();
            async move { Ok(list) }.boxed()
        }));
        deps.names = Some(Arc::new(move |ids: Vec<i64>| {
            let named: HashMap<i64, String> = ids
                .into_iter()
                .map(|id| (id, names[id as usize - 1].to_string()))
                .collect();
            async move { Ok(named) }.boxed()
        }));
    });
    t.steam.delete_file(ACF_PATH);
    let info = t.info().await;
    let ids: Vec<i64> = info.dlc.iter().map(|d| d.app_id).collect();
    assert_eq!(ids, vec![3, 4, 5, 2, 1, 8, 6, 7, 9]);
}

#[tokio::test]
async fn shows_a_not_installed_game_with_everything_on() {
    let t = setup_with(vec![game_not_installed()], |_| {});
    t.steam.delete_file(ACF_PATH);
    let info = t.info().await;
    assert!(!info.installed);
    assert!(info
        .dlc
        .iter()
        .all(|d| d.enabled && !d.installed && !d.pending));
}

#[tokio::test]
async fn reports_the_dlc_list_error_and_still_lists_the_dlc_the_manifest_names() {
    let t = setup_with(vec![game()], offline);
    let info = t.info().await;
    assert!(info.error.unwrap().contains("could not be read"));
    let ids: Vec<i64> = info.dlc.iter().map(|d| d.app_id).collect();
    assert_eq!(ids, vec![337840]);
}

#[tokio::test]
async fn says_why_a_change_cannot_be_made_now() {
    let t = setup();
    t.steam.state.lock().running_app_id = 620;
    assert_eq!(t.info().await.blocked, Some(game_running_message()));
    t.steam.state.lock().running_app_id = 0;
    t.steam.set_file(OTHER_ACF, DOWNLOADING_ACF);
    assert_eq!(t.info().await.blocked, Some(steam_downloading_message()));
}

#[tokio::test]
async fn refuses_a_game_that_is_not_from_steam() {
    let epic = game_with(json!({ "id": "epic:x", "source": "epic", "externalId": "x" }));
    let t = setup_with(vec![epic], |_| {});
    let err = t.service.steam_dlc("epic:x").await.unwrap_err();
    assert!(err.to_string().contains("not a Steam game"), "{err}");
    let err = t.service.steam_dlc("steam:1").await.unwrap_err();
    assert!(err.to_string().contains("not in the library"), "{err}");
}

// setSteamDlc on an installed game

#[tokio::test]
async fn closes_steam_backs_up_the_manifest_changes_only_user_config_and_starts_steam_again() {
    let t = setup();
    let before = acf(None, Some(""));
    t.steam.set_file(ACF_PATH, before.clone());
    assert_eq!(t.set(&[337840]).await, ok_result(true));
    assert_eq!(t.steam.spawned(), commands(&["-shutdown", "-silent"]));
    assert_eq!(
        t.steam.file(&format!("{ACF_PATH}.playout-bak")),
        Some(before.clone())
    );
    let after = t.steam.file(ACF_PATH).unwrap_or_default();
    assert_eq!(
        after,
        before.replacen(
            "\t\"UserConfig\"\n\t{\n",
            "\t\"UserConfig\"\n\t{\n\t\t\"DisabledDLC\"\t\t\"337840\"\n",
            1
        )
    );
    let state = read_acf_dlc(&after).unwrap();
    assert_eq!(state.user_disabled, vec![337840]);
    assert_eq!(state.mounted_disabled, Vec::<i64>::new());
    assert_eq!(t.steam.file(&format!("{ACF_PATH}.playout-tmp")), None);
}

#[tokio::test]
async fn does_not_restart_a_steam_that_was_not_running_but_starts_it_to_apply_the_change() {
    let t = setup();
    t.steam.state.lock().running = false;
    t.steam.set_file(ACF_PATH, acf(Some("337840"), None));
    assert_eq!(t.set(&[]).await, ok_result(false));
    assert_eq!(t.steam.spawned(), commands(&["-silent"]));
    assert_eq!(t.user_disabled(), Vec::<i64>::new());
}

#[tokio::test]
async fn changes_nothing_when_steam_does_not_close_in_time() {
    let t = setup_with(vec![game()], |deps| {
        deps.shutdown_timeout_ms = Some(3000);
        deps.poll_ms = Some(1000);
    });
    t.steam.state.lock().closes_after_polls = 1000;
    let before = t.steam.file(ACF_PATH);
    let result = t.set(&[337840]).await;
    assert!(!result.ok);
    assert!(result.error.unwrap().contains("Steam did not close"));
    assert_eq!(t.steam.file(ACF_PATH), before);
    assert_eq!(t.steam.file(&format!("{ACF_PATH}.playout-bak")), None);
    assert_eq!(t.steam.spawned(), commands(&["-shutdown"]));
    t.service.dispose().await;
}

#[tokio::test]
async fn refuses_while_a_game_runs_or_steam_downloads_without_touching_steam() {
    let playing = Arc::new(AtomicBool::new(true));
    let is_playing = playing.clone();
    let t = setup_with(vec![game()], |deps| {
        deps.game_running = Arc::new(move || is_playing.load(Ordering::SeqCst));
    });
    assert_eq!(t.set(&[337840]).await, error_result(game_running_message()));
    playing.store(false, Ordering::SeqCst);
    t.steam.set_file(OTHER_ACF, DOWNLOADING_ACF);
    assert_eq!(
        t.set(&[337840]).await,
        error_result(steam_downloading_message())
    );
    assert_eq!(t.steam.spawned(), no_commands());
}

#[tokio::test]
async fn refuses_ids_that_are_not_dlc_of_the_game() {
    let t = setup();
    assert_eq!(
        t.set(&[337840, 999]).await,
        error_result("Not a DLC of TowerFall Ascension: 999")
    );
    assert_eq!(t.steam.spawned(), no_commands());
}

#[tokio::test]
async fn keeps_steam_only_dlc_as_steam_has_them() {
    let t = setup();
    t.steam.set_file(ACF_PATH, acf(Some("337870"), None));
    t.set(&[337840]).await;
    assert_eq!(t.user_disabled(), vec![337840, 337870]);
}

#[tokio::test]
async fn keeps_dlc_hidden_as_not_owned_and_steam_only_dlc_off_when_the_request_leaves_them_out() {
    let t = setup();
    // 337860 is not owned and not installed (hidden), 337870 is Steam-only: neither can be switched.
    t.steam
        .set_file(ACF_PATH, acf(Some("337860,337870"), Some("337860,337870")));
    assert!(t.set(&[337840]).await.ok);
    assert_eq!(t.user_disabled(), vec![337840, 337860, 337870]);
    // Turning everything on leaves them off too.
    assert!(t.set(&[]).await.ok);
    assert_eq!(t.user_disabled(), vec![337860, 337870]);
}

#[tokio::test]
async fn changes_nothing_when_steams_dlc_list_cannot_be_read() {
    let t = setup_with(vec![game()], offline);
    let before = t.steam.file(ACF_PATH);
    assert_eq!(
        t.set(&[337840]).await,
        error_result(dlc_list_failed_message())
    );
    assert_eq!(t.steam.spawned(), no_commands());
    assert_eq!(t.steam.file(ACF_PATH), before);
}

#[tokio::test]
async fn leaves_steam_alone_when_reg_exe_cannot_tell_whether_a_game_runs() {
    let t = setup();
    t.steam.state.lock().reg_fails = true;
    let before = t.steam.file(ACF_PATH);
    assert_eq!(
        t.set(&[337840]).await,
        error_result(running_check_failed_message())
    );
    assert_eq!(t.steam.spawned(), no_commands());
    assert_eq!(t.steam.file(ACF_PATH), before);
    assert_eq!(t.info().await.blocked, Some(running_check_failed_message()));
}

#[tokio::test]
async fn refuses_a_game_marked_installed_without_an_install_record_and_saves_no_plan() {
    let t = setup();
    t.steam.delete_file(ACF_PATH);
    let result = t.set(&[337840]).await;
    assert!(!result.ok);
    assert!(result.error.unwrap().contains("no install record"));
    assert_eq!(t.steam.spawned(), no_commands());
    assert!(!plans_path(&t.dir).exists());
}

#[tokio::test]
async fn lets_an_apply_under_way_finish_steam_started_again_when_playout_quits() {
    let t = setup();
    t.steam.state.lock().sleep = SleepMode::Held;
    let service = t.service.clone();
    let result = tokio::spawn(async move { service.set_steam_dlc(GAME, &[337840]).await });
    t.steam.asleep.notified().await;
    assert_eq!(t.steam.spawned(), commands(&["-shutdown"]));
    let service = t.service.clone();
    let disposed = tokio::spawn(async move { service.dispose().await });
    // The dispose is under way, waiting for the apply.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!disposed.is_finished());
    t.steam.state.lock().sleep = SleepMode::Immediate;
    t.steam.release.notify_one();
    disposed.await.unwrap();
    assert_eq!(result.await.unwrap().unwrap(), ok_result(true));
    assert_eq!(t.steam.spawned(), commands(&["-shutdown", "-silent"]));
}

#[tokio::test(start_paused = true)]
async fn starts_steam_again_when_playout_quits_while_an_apply_is_stuck_after_closing_steam() {
    let t = setup();
    // Steam was asked to close and the wait for it never ends.
    t.steam.state.lock().sleep = SleepMode::Never;
    let service = t.service.clone();
    let _stuck = tokio::spawn(async move { service.set_steam_dlc(GAME, &[337840]).await });
    t.steam.asleep.notified().await;
    let started = tokio::time::Instant::now();
    t.service.dispose().await;
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert_eq!(t.steam.spawned(), commands(&["-shutdown", "-silent"]));
}

#[tokio::test]
async fn does_nothing_when_the_choice_is_already_steams() {
    let t = setup();
    t.steam
        .set_file(ACF_PATH, acf(Some("337840"), Some("337840")));
    assert_eq!(t.set(&[337840]).await, ok_result(false));
    assert_eq!(t.steam.spawned(), no_commands());
}

#[tokio::test]
async fn applies_one_change_at_a_time() {
    let t = setup();
    let (a, b) = tokio::join!(t.set(&[337840]), t.set(&[337850]));
    assert!(a.ok && b.ok);
    assert_eq!(
        t.steam.spawned_args(),
        vec!["-shutdown", "-silent", "-shutdown", "-silent"]
    );
    assert_eq!(t.user_disabled(), vec![337850]);
}

// plans

#[tokio::test]
async fn saves_the_choice_for_a_game_not_installed_and_applies_it_once_installed() {
    let t = not_installed_setup(|_| {});
    assert_eq!(t.set(&[337840, 337870]).await, planned_result());
    // Steam-only DLC are left out of the plan.
    assert_eq!(t.plans_file()["plans"][GAME]["appId"], json!(251470));
    assert_eq!(t.saved_disabled(), json!([337840]));
    assert_eq!(t.info().await.planned_disabled, Some(vec![337840]));
    assert_eq!(t.steam.spawned(), no_commands());

    // Still installing: nothing happens.
    t.service.process_plans().await;
    assert_eq!(t.applied(), vec![]);

    // The install finished: Steam installed every DLC; the plan turns the unwanted one off.
    t.install();
    t.service.process_plans().await;
    assert_eq!(t.user_disabled(), vec![337840]);
    assert_eq!(t.steam.spawned_args(), vec!["-shutdown", "-silent"]);
    assert_eq!(t.applied(), vec![applied_ok()]);
    assert_eq!(t.plans_file(), no_plans());
    t.service.dispose().await;
}

#[tokio::test]
async fn applies_a_plan_after_a_library_change_once_start_listens() {
    let t = not_installed_setup(|_| {});
    t.set(&[337840]).await;
    t.service.start();
    t.install();
    t.events
        .emit(PlayOutEvent::LibraryChanged(LibraryChangedPayload {
            reason: LibraryChangedReason::Scan,
            game_ids: None,
            moved_to: None,
        }));
    tokio::time::timeout(Duration::from_secs(10), async {
        while t.applied.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the plan is applied");
    assert_eq!(t.applied().len(), 1);
    t.service.dispose().await;
}

#[tokio::test]
async fn waits_while_blocked_and_gives_up_after_a_week() {
    let clock = clock_at_start();
    let t = not_installed_setup(|deps| {
        deps.game_running = Arc::new(|| true);
        deps.now = now_of(&clock);
    });
    t.set(&[337840]).await;
    t.install();
    t.service.process_plans().await;
    assert_eq!(t.applied(), vec![]);
    assert!(t.plans_file()["plans"][GAME]["installedAt"].is_string());
    clock.fetch_add(8 * 24 * 60 * 60_000, Ordering::SeqCst);
    t.service.process_plans().await;
    assert_eq!(
        t.applied(),
        vec![SteamDlcAppliedPayload {
            ok: false,
            error: Some(game_running_message()),
            ..applied_ok()
        }]
    );
    assert_eq!(t.plans_file(), no_plans());
    assert_eq!(t.steam.spawned(), no_commands());
    t.service.dispose().await;
}

#[tokio::test]
async fn drops_the_plan_of_a_game_that_left_the_library() {
    let t = not_installed_setup(|_| {});
    t.set(&[337840]).await;
    t.library.0.lock().remove(GAME);
    t.service.process_plans().await;
    assert_eq!(t.plans_file(), no_plans());
    assert_eq!(t.applied(), vec![]);
}

#[tokio::test]
async fn turning_every_dlc_on_before_the_install_deletes_the_plan() {
    let t = not_installed_setup(|_| {});
    t.set(&[337840]).await;
    assert_eq!(t.saved_disabled(), json!([337840]));
    assert_eq!(t.set(&[]).await, planned_result());
    assert_eq!(t.plans_file(), no_plans());
    assert_eq!(t.info().await.planned_disabled, None);
}

#[tokio::test]
async fn waits_while_steams_dlc_list_cannot_be_read() {
    let offline = Arc::new(AtomicBool::new(true));
    let is_offline = offline.clone();
    let t = saved_plan_setup(&[337840], |deps| {
        deps.app_dlc = Some(Arc::new(move |_| {
            let offline = is_offline.load(Ordering::SeqCst);
            async move {
                if offline {
                    anyhow::bail!("offline");
                }
                Ok(vec![dlc(337840, Some(200), false)])
            }
            .boxed()
        }));
    });
    t.service.process_plans().await;
    assert_eq!(t.steam.spawned(), no_commands());
    assert_eq!(t.applied(), vec![]);
    assert_eq!(t.saved_disabled(), json!([337840]));
    assert_eq!(t.user_disabled(), Vec::<i64>::new());

    offline.store(false, Ordering::SeqCst);
    t.service.process_plans().await;
    assert_eq!(t.user_disabled(), vec![337840]);
    assert_eq!(t.applied(), vec![applied_ok()]);
    t.service.dispose().await;
}

#[tokio::test]
async fn waits_while_reg_exe_cannot_tell_whether_a_game_runs() {
    let t = saved_plan_setup(&[337840], |_| {});
    t.steam.state.lock().reg_fails = true;
    t.service.process_plans().await;
    assert_eq!(t.steam.spawned(), no_commands());
    assert_eq!(t.applied(), vec![]);
    assert_eq!(t.saved_disabled(), json!([337840]));
    t.service.dispose().await;
}

#[tokio::test]
async fn drops_the_plan_of_an_install_that_stopped_after_a_grace_period() {
    let clock = clock_at_start();
    let active = Arc::new(Mutex::new(vec![GAME.to_string()]));
    let installing = active.clone();
    let t = not_installed_setup(|deps| {
        deps.now = now_of(&clock);
        deps.install_active = Some(Arc::new(move || installing.lock().clone()));
    });
    t.set(&[337840]).await;

    // Still installing long after the choice: kept.
    clock.fetch_add(60 * 60_000, Ordering::SeqCst);
    t.service.process_plans().await;
    assert_eq!(t.saved_disabled(), json!([337840]));

    // A fresh choice whose install then left the queue: kept for 2 minutes.
    t.set(&[337850]).await;
    active.lock().clear();
    clock.fetch_add(60_000, Ordering::SeqCst);
    t.service.process_plans().await;
    assert_eq!(t.saved_disabled(), json!([337850]));

    clock.fetch_add(2 * 60_000, Ordering::SeqCst);
    t.service.process_plans().await;
    assert_eq!(t.plans_file(), no_plans());
    assert_eq!(t.applied(), vec![]);
    assert_eq!(t.steam.spawned(), no_commands());
    t.service.dispose().await;
}

#[tokio::test]
async fn gives_up_after_steam_fails_to_close_in_time_twice() {
    let t = saved_plan_setup(&[337840], |deps| {
        deps.shutdown_timeout_ms = Some(3);
        deps.poll_ms = Some(1);
    });
    t.steam.state.lock().closes_after_polls = 1_000_000;
    t.service.process_plans().await;
    assert_eq!(t.applied(), vec![]);
    assert_eq!(t.saved_disabled(), json!([337840]));
    // The slow-exit watch (immediate sleeps in the fake) ends with Steam still running.
    tokio::time::sleep(Duration::from_millis(20)).await;

    t.service.process_plans().await;
    let applied = t.applied();
    assert_eq!(applied.len(), 1);
    let error = applied[0].error.clone().unwrap();
    assert!(
        error.contains("did not close in time (twice)"),
        "unexpected error: {error}"
    );
    assert_eq!(
        applied[0],
        SteamDlcAppliedPayload {
            ok: false,
            error: Some(error),
            ..applied_ok()
        }
    );
    assert_eq!(t.plans_file(), no_plans());
    assert_eq!(t.steam.spawned(), commands(&["-shutdown", "-shutdown"]));
    assert_eq!(t.user_disabled(), Vec::<i64>::new());
    t.service.dispose().await;
}

#[tokio::test]
async fn a_later_choice_on_the_installed_game_replaces_the_plan() {
    let t = not_installed_setup(|_| {});
    t.set(&[337840]).await;
    t.install();
    assert!(t.set(&[337850]).await.ok);
    assert_eq!(t.plans_file(), no_plans());
    assert_eq!(t.user_disabled(), vec![337850]);
}

// openSteamDlcPage

#[tokio::test]
async fn opens_the_games_page_in_steam() {
    let t = setup();
    t.service.open_steam_dlc_page(GAME).await.unwrap();
    assert_eq!(
        *t.opened.lock(),
        vec!["steam://nav/games/details/251470".to_string()]
    );
}
