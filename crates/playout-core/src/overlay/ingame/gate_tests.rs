use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::Game;
use serde_json::{json, Value};

use super::gate::{
    create_ingame_gate, game_of_exe, probe_block, GateReason, GateResult, IngameGate,
    IngameGateDeps, IngameRunning, IngameScan, SCAN_WAIT_MS,
};
use super::helper::{
    HelperFailure, IngameHelper, InjectOptions, InjectResult, PeerPartyInviteAnswer, ProbeChecked,
    ProbeOk, ProbeResult,
};
use crate::logger::Logger;
use crate::native_host::native_ops::Rect;
use crate::overlay::overlay_logic::{ForegroundWindow, OverlayTarget};
use crate::upgrades::anticheat::AntiCheatScan;

const GAME_ID: &str = "steam:418530";
const DIR: &str = "D:\\Steam\\steamapps\\common\\Spelunky 2";
const EXE: &str = "D:\\Steam\\steamapps\\common\\Spelunky 2\\Spel2.exe";

/// What `{} as Game['remote']` stood for: a game a paired host offers.
fn remote() -> Value {
    json!({
        "hostId": "host",
        "hostName": "Host",
        "hostGameId": "steam:418530",
        "streamable": true,
        "downloadable": false
    })
}

fn make_game(overrides: Value) -> Game {
    let mut game = json!({
        "id": GAME_ID,
        "source": "steam",
        "externalId": "418530",
        "platformId": "windows",
        "title": "Spelunky 2",
        "sortTitle": "spelunky 2",
        "installed": true,
        "installDir": DIR,
        "launch": { "kind": "uri", "uri": "steam://rungameid/418530" },
        "tracking": { "mode": "installDir", "installDir": DIR },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": { "steamTags": { "tags": ["Platformer", "Roguelike"], "vac": false } },
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(game), Value::Object(overrides)) = (game.as_object_mut(), overrides) {
        for (key, value) in overrides {
            game.insert(key, value);
        }
    }
    serde_json::from_value(game).expect("a valid game")
}

fn fg() -> ForegroundWindow {
    fg_of(EXE)
}

fn fg_of(exe: &str) -> ForegroundWindow {
    ForegroundWindow {
        hwnd: "500".to_string(),
        pid: 77,
        exe: exe.to_string(),
        title: "Spelunky 2".to_string(),
        rect: Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        monitor: None,
        fullscreen: true,
        exclusive: true,
    }
}

fn target() -> OverlayTarget {
    OverlayTarget {
        hwnd: "500".to_string(),
        pid: 77,
        exclusive: true,
        program: "Spel2.exe".to_string(),
    }
}

fn good_probe() -> ProbeOk {
    ProbeOk {
        pid: 77,
        arch: "x64".to_string(),
        elevated: false,
        protected: false,
        app_container: false,
        anti_cheat: vec![],
        graphics: vec!["d3d11".to_string(), "dxgi".to_string()],
        injected: false,
        exe: EXE.to_string(),
        checked: Some(ProbeChecked {
            drivers: 245,
            processes: 140,
            modules: 68,
        }),
    }
}

fn clean() -> AntiCheatScan {
    AntiCheatScan {
        names: vec![],
        complete: true,
    }
}

fn found(names: &[&str], complete: bool) -> AntiCheatScan {
    AntiCheatScan {
        names: names.iter().map(|n| n.to_string()).collect(),
        complete,
    }
}

struct FakeHelper {
    available: bool,
    probe: Option<ProbeResult>,
    probes: AtomicUsize,
}

#[async_trait]
impl IngameHelper for FakeHelper {
    async fn available(&self) -> bool {
        self.available
    }

    fn dll(&self) -> PathBuf {
        PathBuf::from("PlayOutOverlay64.dll")
    }

    async fn probe(&self, _pid: i64) -> Option<ProbeResult> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        self.probe.clone()
    }

    async fn inject(&self, _options: InjectOptions) -> Option<InjectResult> {
        None
    }

    async fn watch(&self, _pid: i64) -> Option<i64> {
        None
    }

    async fn peer_party_invite(&self) -> Option<PeerPartyInviteAnswer> {
        None
    }

    fn dispose(&self) {}
}

type ScanOf = Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<AntiCheatScan>> + Send + Sync>;

fn scan_of(
    result: impl Fn(&str) -> anyhow::Result<AntiCheatScan> + Send + Sync + 'static,
) -> ScanOf {
    Arc::new(move |dir: &str| futures::future::ready(result(dir)).boxed())
}

struct Over {
    game: Value,
    ingame_overlay: bool,
    ingame_never: Vec<String>,
    scan: Option<ScanOf>,
    images: Option<HashSet<String>>,
    probe: Option<ProbeResult>,
    available: bool,
}

impl Default for Over {
    fn default() -> Self {
        Over {
            game: json!({}),
            ingame_overlay: true,
            ingame_never: vec![],
            scan: None,
            images: Some(HashSet::from(["spel2.exe".to_string()])),
            probe: Some(ProbeResult::Ok(good_probe())),
            available: true,
        }
    }
}

struct Setup {
    gate: Arc<dyn IngameGate>,
    deps: IngameGateDeps,
    scans: Arc<Mutex<Vec<String>>>,
    helper: Arc<FakeHelper>,
}

fn counted(scans: &Arc<Mutex<Vec<String>>>, scan: Option<ScanOf>) -> IngameScan {
    let scans = scans.clone();
    Arc::new(move |dir: String| {
        scans.lock().push(dir.clone());
        match &scan {
            Some(scan) => scan(&dir),
            None => futures::future::ready(Ok(clean())).boxed(),
        }
    })
}

fn setup(over: Over) -> Setup {
    let game = make_game(over.game);
    let scans: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let helper = Arc::new(FakeHelper {
        available: over.available,
        probe: over.probe,
        probes: AtomicUsize::new(0),
    });
    let mut settings = default_settings();
    settings.input.ingame_overlay = over.ingame_overlay;
    settings.input.ingame_never = over.ingame_never;
    let images = over.images;
    let deps = IngameGateDeps {
        log: Logger::silent(),
        settings: Arc::new(move || settings.clone()),
        running: {
            let id = game.id.clone();
            Arc::new(move || {
                Some(IngameRunning {
                    game_id: id.clone(),
                    ..Default::default()
                })
            })
        },
        game: {
            let game = game.clone();
            Arc::new(move |id: &str| (id == game.id).then(|| game.clone()))
        },
        games: {
            let game = game.clone();
            Arc::new(move || vec![game.clone()])
        },
        running_images: Arc::new(move || futures::future::ready(images.clone()).boxed()),
        helper: helper.clone(),
        scan: Some(counted(&scans, over.scan)),
    };
    Setup {
        gate: create_ingame_gate(deps.clone()),
        deps,
        scans,
        helper,
    }
}

fn word(result: &GateResult) -> String {
    match result.reason() {
        None => "ok".to_string(),
        Some(reason) => reason.as_str().to_string(),
    }
}

/// Check twice: the first press only starts the folder scan.
async fn press(s: &Setup, exe: &str) -> String {
    let first = s.gate.check(&target(), &fg_of(exe)).await;
    if first.reason() == Some(GateReason::ScanPending) {
        tokio::time::sleep(Duration::from_millis(1)).await;
        return word(&s.gate.check(&target(), &fg_of(exe)).await);
    }
    word(&first)
}

async fn verdict(s: Setup) -> String {
    press(&s, EXE).await
}

fn with_game(game: Value) -> Over {
    Over {
        game,
        ..Default::default()
    }
}

// --- createIngameGate ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn lets_a_clean_steam_game_without_vac_through_on_the_first_press_waiting_for_its_folder_scan(
) {
    let s = setup(Over::default());
    let first = s.gate.check(&target(), &fg()).await;
    assert!(first.ok());
    match &first {
        GateResult::Ok { game, .. } => assert_eq!(game.id, "steam:418530"),
        other => panic!("blocked: {other:?}"),
    }
    assert_eq!(*s.scans.lock(), vec![DIR.to_string()]);
    assert!(s.gate.check(&target(), &fg()).await.ok());
    assert_eq!(s.scans.lock().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn falls_back_when_the_first_folder_scan_takes_longer_than_scan_wait_ms_and_uses_it_on_the_next_press(
) {
    let (finish, finished) = tokio::sync::oneshot::channel::<AntiCheatScan>();
    let finished = Arc::new(Mutex::new(Some(finished)));
    let s = setup(Over {
        scan: Some(Arc::new(move |_dir: &str| {
            let finished = finished.lock().take();
            async move {
                match finished {
                    Some(finished) => Ok::<AntiCheatScan, anyhow::Error>(finished.await?),
                    None => Ok(clean()),
                }
            }
            .boxed()
        })),
        ..Default::default()
    });
    // The clock is paused: it moves on by itself once the check only waits for the scan.
    let started = tokio::time::Instant::now();
    let first = s.gate.check(&target(), &fg()).await;
    assert_eq!(first.reason(), Some(GateReason::ScanPending));
    assert_eq!(started.elapsed(), Duration::from_millis(SCAN_WAIT_MS));
    finish.send(clean()).expect("the scan still waits");
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(s.gate.check(&target(), &fg()).await.ok());
}

#[tokio::test]
async fn scans_ahead_with_prewarm() {
    let s = setup(Over::default());
    s.gate.prewarm("steam:418530");
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(s.gate.check(&target(), &fg()).await.ok());
    assert_eq!(s.scans.lock().len(), 1);
}

#[tokio::test]
async fn is_off_with_the_setting_and_never_for_a_game_on_the_never_list() {
    assert_eq!(
        verdict(setup(Over {
            ingame_overlay: false,
            ..Default::default()
        }))
        .await,
        "off"
    );
    assert_eq!(
        verdict(setup(Over {
            ingame_never: vec!["steam:418530".to_string()],
            ..Default::default()
        }))
        .await,
        "never"
    );
}

#[tokio::test]
async fn blocks_a_steam_game_unless_steam_says_no_vac() {
    assert_eq!(
        verdict(setup(with_game(
            json!({ "metadata": { "steamTags": { "tags": [] } } })
        )))
        .await,
        "vac-unknown"
    );
    assert_eq!(
        verdict(setup(with_game(json!({ "metadata": {} })))).await,
        "vac-unknown"
    );
    assert_eq!(
        verdict(setup(with_game(
            json!({ "metadata": { "steamTags": { "tags": [], "vac": true } } })
        )))
        .await,
        "vac"
    );
    // Not a Steam game: no Steam answer needed.
    assert_eq!(
        verdict(setup(with_game(json!({ "source": "gog", "metadata": {} })))).await,
        "ok"
    );
}

#[tokio::test]
async fn blocks_by_the_record_remote_rom_recompilation_not_installed_xbox_360_windowsapps_title_tags(
) {
    assert_eq!(
        verdict(setup(with_game(json!({ "remote": remote() })))).await,
        "unknown-game"
    );
    assert_eq!(
        verdict(setup(with_game(json!({ "source": "rom" })))).await,
        "rom"
    );
    assert_eq!(
        verdict(setup(with_game(
            json!({ "extra": { "recompOnly": "sm64" } })
        )))
        .await,
        "recomp"
    );
    assert_eq!(
        verdict(setup(with_game(json!({ "installed": false })))).await,
        "not-installed"
    );
    assert_eq!(
        verdict(setup(with_game(
            json!({ "source": "xbox", "externalId": "Xbox360BackwardCompatibility_x" })
        )))
        .await,
        "xbox360"
    );
    assert_eq!(
        verdict(setup(with_game(json!({
            "installDir": "C:\\Program Files\\WindowsApps\\Spelunky 2",
            "source": "gog"
        }))))
        .await,
        "unknown-game"
    );
    assert_eq!(
        verdict(setup(with_game(json!({
            "title": "Call of Duty: Black Ops 6",
            "metadata": { "steamTags": { "tags": [], "vac": false } }
        }))))
        .await,
        "kernel-anti-cheat"
    );
    assert_eq!(
        verdict(setup(with_game(json!({
            "metadata": { "steamTags": { "tags": ["Free to Play"], "vac": false } }
        }))))
        .await,
        "tags"
    );
    assert_eq!(
        verdict(setup(with_game(json!({
            "metadata": { "steamTags": { "tags": ["Massively Multiplayer"], "vac": false } }
        }))))
        .await,
        "tags"
    );
}

#[tokio::test]
async fn blocks_a_program_it_cannot_tie_to_a_library_game() {
    let s = setup(Over::default());
    let other = fg_of("D:\\Elsewhere\\game.exe");
    assert_eq!(
        s.gate.check(&target(), &other).await.reason(),
        Some(GateReason::UnknownGame)
    );
    assert_eq!(
        s.gate.check(&target(), &fg_of("Spel2.exe")).await.reason(),
        Some(GateReason::NoExe)
    );
}

#[tokio::test]
async fn blocks_on_anti_cheat_in_the_folder_an_incomplete_scan_or_a_failed_one() {
    let scanning = |scan: ScanOf| Over {
        scan: Some(scan),
        ..Default::default()
    };
    assert_eq!(
        verdict(setup(scanning(scan_of(|_| Ok(found(&["BattlEye"], true)))))).await,
        "anti-cheat"
    );
    assert_eq!(
        verdict(setup(scanning(scan_of(|_| Ok(found(&[], false)))))).await,
        "anti-cheat-unknown"
    );
    assert_eq!(
        verdict(setup(scanning(scan_of(|_| Err(anyhow::anyhow!("denied")))))).await,
        "anti-cheat-unknown"
    );
}

#[tokio::test]
async fn blocks_while_an_anti_cheat_service_runs_or_the_running_programs_are_unknown() {
    assert_eq!(
        verdict(setup(Over {
            images: Some(HashSet::from(["easyanticheat.exe".to_string()])),
            ..Default::default()
        }))
        .await,
        "anti-cheat-running"
    );
    assert_eq!(
        verdict(setup(Over {
            images: None,
            ..Default::default()
        }))
        .await,
        "running-unknown"
    );
}

fn probing(probe: Option<ProbeOk>) -> Over {
    Over {
        probe: probe.map(ProbeResult::Ok),
        ..Default::default()
    }
}

#[tokio::test]
async fn blocks_on_the_probe_and_without_the_helper() {
    assert_eq!(
        verdict(setup(Over {
            available: false,
            ..Default::default()
        }))
        .await,
        "helper-missing"
    );
    assert_eq!(verdict(setup(probing(None))).await, "probe-failed");
    assert_eq!(
        verdict(setup(probing(Some(ProbeOk {
            arch: "x86".to_string(),
            ..good_probe()
        }))))
        .await,
        "arch"
    );
    assert_eq!(
        verdict(setup(probing(Some(ProbeOk {
            anti_cheat: vec!["EasyAntiCheat.sys".to_string()],
            ..good_probe()
        }))))
        .await,
        "anti-cheat-loaded"
    );
    assert_eq!(
        verdict(setup(probing(Some(ProbeOk {
            graphics: vec!["d3d9".to_string()],
            ..good_probe()
        }))))
        .await,
        "graphics"
    );
}

#[tokio::test]
async fn counts_anti_cheat_as_unknown_blocked_when_the_helper_could_not_read_every_source() {
    let counts = |drivers, processes, modules| {
        Some(ProbeChecked {
            drivers,
            processes,
            modules,
        })
    };
    let unread = [
        None,
        counts(0, 140, 68),
        counts(245, 0, 68),
        counts(245, 140, 0),
    ];
    for checked in unread {
        assert_eq!(
            verdict(setup(probing(Some(ProbeOk {
                checked,
                ..good_probe()
            }))))
            .await,
            "anti-cheat-loaded"
        );
    }
    assert_eq!(
        verdict(setup(probing(Some(ProbeOk {
            anti_cheat: vec!["unknown".to_string()],
            ..good_probe()
        }))))
        .await,
        "anti-cheat-loaded"
    );
}

#[tokio::test]
async fn asks_for_the_running_programs_and_the_probe_on_every_press() {
    let s = setup(Over::default());
    press(&s, EXE).await;
    s.gate.check(&target(), &fg()).await;
    assert_eq!(s.helper.probes.load(Ordering::SeqCst), 2);
}

// --- probeBlock ----------------------------------------------------------------------------------------------------

#[test]
fn names_each_refusal() {
    let reason = |probe: ProbeResult| probe_block(Some(&probe)).map(|block| block.reason);
    assert_eq!(probe_block(Some(&ProbeResult::Ok(good_probe()))), None);
    assert_eq!(
        reason(ProbeResult::Failed(HelperFailure {
            pid: 1,
            error: "x".to_string(),
            step: "open".to_string(),
        })),
        Some(GateReason::ProbeFailed)
    );
    assert_eq!(
        reason(ProbeResult::Ok(ProbeOk {
            elevated: true,
            ..good_probe()
        })),
        Some(GateReason::Elevated)
    );
    assert_eq!(
        reason(ProbeResult::Ok(ProbeOk {
            protected: true,
            ..good_probe()
        })),
        Some(GateReason::Protected)
    );
    assert_eq!(
        reason(ProbeResult::Ok(ProbeOk {
            app_container: true,
            ..good_probe()
        })),
        Some(GateReason::AppContainer)
    );
    assert_eq!(
        probe_block(Some(&ProbeResult::Ok(ProbeOk {
            graphics: vec!["dxgi".to_string(), "d3d12".to_string()],
            ..good_probe()
        }))),
        None
    );
}

// --- gameOfExe -----------------------------------------------------------------------------------------------------

#[test]
fn prefers_the_exact_exe_then_the_deepest_folder_and_never_a_remote_game() {
    let a = make_game(json!({ "id": "a", "installDir": "D:\\G" }));
    let b = make_game(json!({ "id": "b", "installDir": "D:\\G\\Sub" }));
    let c =
        make_game(json!({ "id": "c", "installDir": "D:\\X", "exePath": "D:\\G\\Sub\\run.exe" }));
    let r = make_game(json!({ "id": "r", "installDir": "D:\\G\\Sub", "remote": remote() }));
    let id = |game: Option<Game>| game.map(|g| g.id);
    let all = vec![a.clone(), b.clone(), c.clone(), r.clone()];
    assert_eq!(
        id(game_of_exe(
            "D:\\G\\Sub\\run.exe",
            None,
            || all.clone(),
            None
        )),
        Some("c".to_string())
    );
    let some = vec![a.clone(), b.clone(), r.clone()];
    assert_eq!(
        id(game_of_exe(
            "d:/g/sub/other.exe",
            None,
            || some.clone(),
            None
        )),
        Some("b".to_string())
    );
    let two = vec![a.clone(), b.clone()];
    assert_eq!(
        id(game_of_exe("D:\\G\\x.exe", Some(&b), || two.clone(), None)),
        Some("a".to_string())
    );
    let one = vec![a.clone()];
    assert_eq!(
        game_of_exe("D:\\Gx\\x.exe", None, || one.clone(), None),
        None
    );
}

// --- the launch option actually started ----------------------------------------------------------------------------

const OUTSIDE: &str = "E:\\Mods\\Loader\\Spel2Loader.exe";

struct Launched {
    setup: Setup,
    scanned: Arc<Mutex<Vec<String>>>,
}

fn launched(launched_exe: &str, scan: Option<ScanOf>) -> Launched {
    let s = setup(Over::default());
    let scanned: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut deps = s.deps.clone();
    let launched_exe = launched_exe.to_string();
    deps.running = Arc::new(move || {
        Some(IngameRunning {
            game_id: "steam:418530".to_string(),
            launch_option_id: Some("user:0123abcd".to_string()),
            launched_exe: Some(launched_exe.clone()),
        })
    });
    deps.scan = Some(counted(&scanned, scan));
    let gate = create_ingame_gate(deps.clone());
    Launched {
        setup: Setup {
            gate,
            deps,
            scans: s.scans,
            helper: s.helper,
        },
        scanned,
    }
}

#[tokio::test]
async fn maps_a_program_started_outside_the_install_folder_to_the_running_game_and_scans_its_folder_too(
) {
    let s = launched(OUTSIDE, None);
    assert_eq!(press(&s.setup, OUTSIDE).await, "ok");
    assert_eq!(
        *s.scanned.lock(),
        vec![DIR.to_string(), "E:\\Mods\\Loader".to_string()]
    );
    let game = make_game(json!({}));
    let games = || vec![game.clone()];
    assert_eq!(
        game_of_exe(OUTSIDE, Some(&game), games, Some(OUTSIDE)).map(|g| g.id),
        Some(game.id.clone())
    );
    assert_eq!(
        game_of_exe(
            "E:\\Mods\\Loader\\child.exe",
            Some(&game),
            games,
            Some(OUTSIDE)
        )
        .map(|g| g.id),
        Some(game.id.clone())
    );
    // Any other program stays unknown: no injection.
    assert_eq!(
        game_of_exe("E:\\Other\\x.exe", Some(&game), games, Some(OUTSIDE)),
        None
    );
    assert_eq!(press(&s.setup, "E:\\Other\\x.exe").await, "unknown-game");
}

#[tokio::test]
async fn never_counts_a_store_client_gog_galaxy_battle_net_or_its_folder_as_the_game() {
    let game = make_game(json!({}));
    for client in [
        "C:\\Program Files (x86)\\GOG Galaxy\\GalaxyClient.exe",
        "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe",
    ] {
        assert_eq!(
            game_of_exe(client, Some(&game), || vec![game.clone()], Some(client)),
            None
        );
        let s = launched(client, None);
        assert_eq!(press(&s.setup, client).await, "unknown-game");
    }
}

#[tokio::test]
async fn refuses_a_game_started_through_an_anti_cheat_bootstrapper() {
    for exe in [
        format!("{DIR}\\start_protected_game.exe"),
        format!("{DIR}\\Spel2_BE.exe"),
        format!("{DIR}\\EAC_Launcher.exe"),
    ] {
        let s = launched(&exe, None);
        assert_eq!(press(&s.setup, EXE).await, "anti-cheat");
    }
}

#[tokio::test]
async fn keeps_blocking_a_folder_that_ships_anti_cheat_whichever_program_of_it_was_chosen() {
    let s = launched(
        &format!("{DIR}\\Spel2.exe"),
        Some(scan_of(|_| Ok(found(&["EasyAntiCheat"], true)))),
    );
    assert_eq!(press(&s.setup, EXE).await, "anti-cheat");
}

#[tokio::test]
async fn blocks_when_the_launched_programs_own_folder_cannot_be_checked_or_was_not_fully_checked() {
    let failed = launched(
        OUTSIDE,
        Some(scan_of(|dir| {
            if dir == DIR {
                Ok(clean())
            } else {
                Err(anyhow::anyhow!("denied"))
            }
        })),
    );
    assert_eq!(press(&failed.setup, OUTSIDE).await, "anti-cheat-unknown");
    let partial = launched(OUTSIDE, Some(scan_of(|dir| Ok(found(&[], dir == DIR)))));
    assert_eq!(press(&partial.setup, OUTSIDE).await, "anti-cheat-unknown");
}
