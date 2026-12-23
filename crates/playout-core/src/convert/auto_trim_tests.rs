// Temporary files only: no real ROM folder, and a fake convert service instead of the converter.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};

use playout_shared::convert::{
    ConvertDirectionRequest, ConvertItem, ConvertItemState, ConvertMissing, ConvertNeed,
    ConvertRequest, ConvertStatus,
};
use playout_shared::types::{Game, PlayOutEvent, PlayOutEventName};

use super::auto_trim::{
    create_auto_trim_service, is_xiso, plan_trim, AutoTrimConvert, AutoTrimDeps, AutoTrimEvents,
    AutoTrimLibrary, AutoTrimService, TrimPlan, TrimPlanResult, XboxInfo, XboxInfoAnswer,
};
use super::xbox_helper::XboxImageInfo;
use crate::logger::{create_logger, Logger};

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-trim-")
        .tempdir()
        .unwrap()
}

/// `join(dir, ...parts)` as text.
fn join(dir: &Path, parts: &[&str]) -> String {
    let mut path = dir.to_path_buf();
    for part in parts {
        path.push(part);
    }
    path.to_string_lossy().into_owned()
}

fn put(path: &str, data: impl AsRef<[u8]>) -> String {
    std::fs::create_dir_all(Path::new(path).parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
    path.to_string()
}

fn append(path: &str, data: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(data.as_bytes()).unwrap();
}

fn rom_over(platform_id: &str, rom_path: &str, over: Value) -> Game {
    let name = rom_path.rsplit(['\\', '/']).next().unwrap_or("");
    let mut game = json!({
        "id": format!("rom:{platform_id}:{rom_path}"),
        "source": "rom",
        "externalId": rom_path,
        "platformId": platform_id,
        "title": format!("Game {name}"),
        "sortTitle": "",
        "installed": true,
        "romPath": rom_path,
        "launch": { "kind": "emulator", "systemId": platform_id, "romPath": rom_path },
        "tracking": { "mode": "none" },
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
    if let (Value::Object(game), Value::Object(over)) = (&mut game, over) {
        for (key, value) in over {
            game.insert(key, value);
        }
    }
    serde_json::from_value(game).expect("a valid game")
}

fn rom(platform_id: &str, rom_path: &str) -> Game {
    rom_over(platform_id, rom_path, json!({}))
}

fn rom_path(game: &Game) -> String {
    game.rom_path.clone().unwrap()
}

fn plan_of(result: Option<TrimPlanResult>) -> TrimPlan {
    match result {
        Some(TrimPlanResult::Plan(plan)) => plan,
        other => panic!("expected a plan, got {other:?}"),
    }
}

// --- planTrim ---

#[tokio::test]
async fn converts_ps2_and_psp_isos_wii_and_gamecube_iso_gcm_images_other_formats_are_left_alone() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["ps2", "Game.iso"]), "x");
    assert_eq!(
        plan_trim(&rom("ps2", &iso), None).await,
        Some(TrimPlanResult::Plan(TrimPlan {
            platform_id: "ps2".into(),
            pair_id: "ps2-iso-chd".into(),
            paths: vec![iso.clone()],
        }))
    );
    assert_eq!(
        plan_of(plan_trim(&rom("psp", &iso), None).await).pair_id,
        "psp-iso-cso"
    );
    assert_eq!(
        plan_of(plan_trim(&rom("wii", &iso), None).await).pair_id,
        "wii-iso-rvz"
    );
    let gcm = put(&join(dir, &["gc", "Game.gcm"]), "x");
    let gc = plan_of(plan_trim(&rom("gc", &gcm), None).await);
    assert_eq!(gc.pair_id, "gc-iso-rvz");
    assert_eq!(gc.paths, vec![gcm.clone()]);
    for (platform, file) in [
        ("ps2", "Game.chd"),
        ("psp", "Game.cso"),
        ("wii", "Game.rvz"),
        ("gc", "Game.rvz"),
        ("snes", "Game.iso"),
    ] {
        let path = put(&join(dir, &[platform, file]), "x");
        assert_eq!(plan_trim(&rom(platform, &path), None).await, None);
    }
    let manual = rom_over("ps2", &iso, json!({ "source": "manual" }));
    assert_eq!(plan_trim(&manual, None).await, None);
}

#[tokio::test]
async fn trims_a_full_xbox_dump_never_an_image_that_is_an_xiso_already() {
    let tmp = temp();
    let dir = tmp.path();
    let full = vec![0u8; 0x10000 + 64];
    let full_path = put(&join(dir, &["xbox", "Full.iso"]), &full);
    assert_eq!(
        plan_of(plan_trim(&rom("xbox", &full_path), None).await).pair_id,
        "xbox-iso-xiso"
    );

    let mut xiso = vec![0u8; 0x10000 + 64];
    let magic = b"MICROSOFT*XBOX*MEDIA";
    xiso[0x10000..0x10000 + magic.len()].copy_from_slice(magic);
    let xiso_path = put(&join(dir, &["xbox", "Trimmed.iso"]), &xiso);
    assert!(is_xiso(&xiso_path).await);
    assert_eq!(plan_trim(&rom("xbox", &xiso_path), None).await, None);

    let named = put(&join(dir, &["xbox", "Halo.xiso.iso"]), &full);
    assert_eq!(plan_trim(&rom("xbox", &named), None).await, None);
    // Too short to hold the descriptor: not an XISO.
    assert!(!is_xiso(&put(&join(dir, &["xbox", "Tiny.iso"]), "x")).await);
}

#[tokio::test]
async fn playstation_a_cue_a_bin_through_its_cue_the_discs_of_a_playlist_a_bare_bin_is_skipped() {
    let tmp = temp();
    let psx = tmp.path().join("psx");
    let cue = put(&join(&psx, &["Game.cue"]), "FILE \"Game.bin\" BINARY");
    let bin = put(&join(&psx, &["Game.bin"]), "x");
    assert_eq!(
        plan_trim(&rom("psx", &cue), None).await,
        Some(TrimPlanResult::Plan(TrimPlan {
            platform_id: "psx".into(),
            pair_id: "psx-cue-chd".into(),
            paths: vec![cue.clone()],
        }))
    );
    assert_eq!(
        plan_of(plan_trim(&rom("psx", &bin), None).await).paths,
        vec![cue.clone()]
    );
    let bare = put(&join(&psx, &["Lonely.bin"]), "x");
    assert_eq!(
        plan_trim(&rom("psx", &bare), None).await,
        Some(TrimPlanResult::Skip {
            skip: "Lonely.bin has no .cue sheet next to it".into()
        })
    );

    let d1 = put(
        &join(&psx, &["FF (Disc 1).cue"]),
        "FILE \"FF (Disc 1).bin\" BINARY",
    );
    let d2 = put(
        &join(&psx, &["FF (Disc 2).cue"]),
        "FILE \"FF (Disc 2).bin\" BINARY",
    );
    put(&join(&psx, &["FF (Disc 3).chd"]), "x");
    let m3u = put(
        &join(&psx, &["FF.m3u"]),
        "#EXTM3U\nFF (Disc 1).cue\r\nFF (Disc 2).cue\nFF (Disc 3).chd\nMissing.cue\n",
    );
    assert_eq!(
        plan_of(plan_trim(&rom("psx", &m3u), None).await).paths,
        vec![d1, d2]
    );
    let done = put(&join(&psx, &["Done.m3u"]), "FF (Disc 3).chd\n");
    assert_eq!(plan_trim(&rom("psx", &done), None).await, None);
    let chd = put(&join(&psx, &["Game.chd"]), "x");
    assert_eq!(plan_trim(&rom("psx", &chd), None).await, None);
}

#[tokio::test]
async fn ps3_a_disc_folder_ps3_game_becomes_an_iso_psn_and_hdd_games_stay_folders() {
    let tmp = temp();
    let dir = tmp.path();
    let disc = join(dir, &["ps3", "Game.ps3"]);
    put(
        &join(Path::new(&disc), &["PS3_GAME", "USRDIR", "EBOOT.BIN"]),
        "x",
    );
    assert_eq!(
        plan_trim(&rom("ps3", &disc), None).await,
        Some(TrimPlanResult::Plan(TrimPlan {
            platform_id: "ps3".into(),
            pair_id: "ps3-folder-iso".into(),
            paths: vec![disc.clone()],
        }))
    );
    let psn = join(dir, &["ps3", "PsnGame.ps3"]);
    put(&join(Path::new(&psn), &["USRDIR", "EBOOT.BIN"]), "x");
    assert_eq!(plan_trim(&rom("ps3", &psn), None).await, None);
    let hdd = join(
        dir,
        &["Updates and DLC", "PS3", "dev_hdd0", "game", "BLUS30443"],
    );
    put(&join(Path::new(&hdd), &["PS3_GAME", "PARAM.SFO"]), "x");
    assert_eq!(plan_trim(&rom("ps3", &hdd), None).await, None);
    let iso = put(&join(dir, &["ps3", "Game.iso"]), "x");
    assert_eq!(plan_trim(&rom("ps3", &iso), None).await, None);
}

// --- the fixtures of the service's tests ---

#[derive(Default)]
struct FakeState {
    busy: i64,
    running: bool,
    looks_while_running: u32,
    items: Vec<ConvertItem>,
}

/// What a test puts in front of the fake's `start` (TS `fake.convert.start = vi.fn(..)`): `Some(error)` refuses the
/// request, `None` hands it on to the fake.
type StartHook = Box<dyn Fn(&ConvertRequest) -> Option<anyhow::Error> + Send + Sync>;
/// What a test puts in front of the fake's `check`.
type CheckHook = Box<dyn Fn() + Send + Sync>;

/// A stand-in convert service: busy for `busy_looks` status calls, records each request.
#[derive(Default)]
struct FakeConvert {
    state: Mutex<FakeState>,
    missing: Vec<ConvertMissing>,
    output: Option<Box<dyn Fn(&str) -> String + Send + Sync>>,
    started: Mutex<Vec<ConvertRequest>>,
    status_calls: AtomicUsize,
    start_calls: AtomicUsize,
    start_hook: Option<StartHook>,
    check_hook: Option<CheckHook>,
}

impl FakeConvert {
    fn new() -> Self {
        Self::default()
    }

    fn busy_looks(mut self, looks: i64) -> Self {
        self.state.get_mut().busy = looks;
        self
    }

    fn missing(mut self, missing: Vec<ConvertMissing>) -> Self {
        self.missing = missing;
        self
    }

    fn output(mut self, output: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        self.output = Some(Box::new(output));
        self
    }

    fn on_start(
        mut self,
        hook: impl Fn(&ConvertRequest) -> Option<anyhow::Error> + Send + Sync + 'static,
    ) -> Self {
        self.start_hook = Some(Box::new(hook));
        self
    }

    fn on_check(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.check_hook = Some(Box::new(hook));
        self
    }

    fn started(&self) -> Vec<ConvertRequest> {
        self.started.lock().clone()
    }

    fn snapshot(state: &FakeState) -> ConvertStatus {
        ConvertStatus {
            tool: None,
            downloading: None,
            running: state.running,
            items: state.items.clone(),
            error: None,
        }
    }
}

#[async_trait]
impl AutoTrimConvert for FakeConvert {
    async fn status(&self) -> anyhow::Result<ConvertStatus> {
        self.status_calls.fetch_add(1, Ordering::SeqCst);
        let mut state = self.state.lock();
        if state.busy > 0 {
            state.busy -= 1;
            return Ok(ConvertStatus {
                running: true,
                ..Self::snapshot(&state)
            });
        }
        // A run lasts two looks, then it is done.
        if state.running {
            state.looks_while_running += 1;
            if state.looks_while_running >= 2 {
                state.running = false;
                state.looks_while_running = 0;
            }
        }
        Ok(Self::snapshot(&state))
    }

    async fn check(
        &self,
        _request: &ConvertDirectionRequest,
    ) -> anyhow::Result<Vec<ConvertMissing>> {
        if let Some(hook) = &self.check_hook {
            hook();
        }
        Ok(self.missing.clone())
    }

    async fn start(&self, request: &ConvertRequest) -> anyhow::Result<ConvertStatus> {
        self.start_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = &self.start_hook {
            if let Some(err) = hook(request) {
                return Err(err);
            }
        }
        let mut state = self.state.lock();
        if state.busy > 0 || state.running {
            anyhow::bail!("A conversion is already running.");
        }
        self.started.lock().push(request.clone());
        state.running = true;
        state.items = request
            .paths
            .iter()
            .map(|path| ConvertItem {
                path: path.clone(),
                state: ConvertItemState::Done,
                detail: None,
                output: Some(match &self.output {
                    Some(output) => output(path),
                    None => format!("{path}.chd"),
                }),
                progress: None,
            })
            .collect();
        Ok(Self::snapshot(&state))
    }
}

struct Games(Arc<Mutex<Vec<Game>>>);

impl AutoTrimLibrary for Games {
    fn games(&self) -> Vec<Game> {
        self.0.lock().clone()
    }
}

struct Events(Arc<Mutex<Vec<PlayOutEvent>>>);

impl AutoTrimEvents for Events {
    fn emit(&self, event: PlayOutEvent) {
        self.0.lock().push(event);
    }
}

/// The service once it is made: what a deps closure of the harness calls back into (TS `h!.service`).
type ServiceSlot = Arc<Mutex<Option<Arc<AutoTrimService>>>>;

struct Harness {
    service: Arc<AutoTrimService>,
    events: Arc<Mutex<Vec<PlayOutEvent>>>,
    enabled: Arc<AtomicBool>,
    games: Arc<Mutex<Vec<Game>>>,
}

impl Harness {
    fn set_enabled(&self, v: bool) {
        self.enabled.store(v, Ordering::SeqCst);
    }

    /// The payloads of the events named `name`, as JSON.
    fn payloads(&self, name: PlayOutEventName) -> Vec<Value> {
        self.events
            .lock()
            .iter()
            .filter(|e| e.name() == name)
            .map(|e| e.payload_json().unwrap())
            .collect()
    }

    /// Every event as `{ event, payload }`.
    fn all_events(&self) -> Vec<Value> {
        self.events
            .lock()
            .iter()
            .map(|e| json!({ "event": e.name().as_str(), "payload": e.payload_json().unwrap() }))
            .collect()
    }

    fn any_skipped(&self) -> bool {
        !self.payloads(PlayOutEventName::TrimSkipped).is_empty()
    }
}

/// `over` changes the deps before the service is made (TS `Partial<AutoTrimDeps>`); it gets the Trim Games switch and
/// the slot the service is put in.
fn harness_with(
    games: Vec<Game>,
    convert: Arc<FakeConvert>,
    over: impl FnOnce(&mut AutoTrimDeps, &Arc<AtomicBool>, &ServiceSlot),
) -> Harness {
    let events = Arc::new(Mutex::new(Vec::new()));
    let enabled = Arc::new(AtomicBool::new(true));
    let games = Arc::new(Mutex::new(games));
    let slot: ServiceSlot = Arc::new(Mutex::new(None));
    let mut deps = AutoTrimDeps {
        enabled: {
            let enabled = enabled.clone();
            Arc::new(move || enabled.load(Ordering::SeqCst))
        },
        library: Arc::new(Games(games.clone())),
        convert,
        wait_reason: Arc::new(|| None),
        events: Arc::new(Events(events.clone())),
        log: Logger::silent(),
        settle_ms: Some(0),
        poll_ms: Some(1),
        now: None,
        sleep: Some(Arc::new(|_ms: u64| futures::future::ready(()).boxed())),
        in_use: None,
        xbox_info: None,
        state_file: None,
        max_batch: None,
    };
    over(&mut deps, &enabled, &slot);
    let service = Arc::new(create_auto_trim_service(deps));
    *slot.lock() = Some(service.clone());
    Harness {
        service,
        events,
        enabled,
        games,
    }
}

fn harness(games: Vec<Game>, convert: Arc<FakeConvert>) -> Harness {
    harness_with(games, convert, |_, _, _| {})
}

fn request(platform_id: &str, pair_id: &str, paths: Vec<String>) -> ConvertRequest {
    ConvertRequest {
        platform_id: platform_id.into(),
        pair_id: pair_id.into(),
        reversed: false,
        paths,
    }
}

fn paths_of(started: &[ConvertRequest]) -> Vec<Vec<String>> {
    started.iter().map(|r| r.paths.clone()).collect()
}

fn no_wii_key() -> Vec<ConvertMissing> {
    vec![ConvertMissing {
        need: ConvertNeed::WiiKey,
        message: "This Wii conversion needs your Wii common key.".into(),
        place: "bios\\wii\\common-key.bin".into(),
        blocking: true,
    }]
}

// --- auto-trim service ---

#[tokio::test]
async fn does_nothing_while_trim_games_is_off() {
    let tmp = temp();
    let iso = put(&join(tmp.path(), &["ps2", "Game.iso"]), "x");
    let fake = Arc::new(FakeConvert::new());
    let h = harness(vec![rom("ps2", &iso)], fake.clone());
    h.set_enabled(false);
    h.service.add(&[rom("ps2", &iso).id]);
    h.service.idle().await;
    assert_eq!(fake.started(), Vec::<ConvertRequest>::new());
    assert_eq!(fake.status_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn groups_new_games_by_direction_one_run_at_a_time_waiting_for_a_run_already_going() {
    let tmp = temp();
    let dir = tmp.path();
    let a = rom("ps2", &put(&join(dir, &["ps2", "A.iso"]), "x"));
    let b = rom("ps2", &put(&join(dir, &["ps2", "B.iso"]), "x"));
    let c = rom("psp", &put(&join(dir, &["psp", "C.iso"]), "x"));
    let skipped = rom("ps2", &put(&join(dir, &["ps2", "D.chd"]), "x"));
    let fake = Arc::new(FakeConvert::new().busy_looks(3));
    let h = harness(
        vec![a.clone(), b.clone(), c.clone(), skipped.clone()],
        fake.clone(),
    );
    h.service
        .add(&[a.id.clone(), c.id.clone(), b.id.clone(), skipped.id.clone()]);
    h.service.idle().await;
    assert_eq!(
        fake.started(),
        vec![
            request("ps2", "ps2-iso-chd", vec![rom_path(&a), rom_path(&b)]),
            request("psp", "psp-iso-cso", vec![rom_path(&c)]),
        ]
    );
    assert_eq!(
        h.payloads(PlayOutEventName::TrimStarted),
        vec![
            json!({ "count": 2, "titles": [a.title, b.title], "fromLibrary": false }),
            json!({ "count": 1, "titles": [c.title], "fromLibrary": false }),
        ]
    );
}

#[tokio::test]
async fn retries_when_a_manual_convert_run_starts_between_its_look_and_its_start() {
    let tmp = temp();
    let a = rom("ps2", &put(&join(tmp.path(), &["ps2", "A.iso"]), "x"));
    let refused = AtomicBool::new(false);
    let fake = Arc::new(FakeConvert::new().on_start(move |_| {
        if !refused.swap(true, Ordering::SeqCst) {
            return Some(anyhow::anyhow!("A conversion is already running."));
        }
        None
    }));
    let h = harness(vec![a.clone()], fake.clone());
    h.service.add(&[a.id.clone()]);
    h.service.idle().await;
    assert_eq!(fake.started().len(), 1);
    assert!(!h.any_skipped());
}

#[tokio::test]
async fn skips_games_whose_direction_is_blocked_no_wii_key_telling_the_renderer() {
    let tmp = temp();
    let wii = rom("wii", &put(&join(tmp.path(), &["wii", "W.iso"]), "x"));
    let fake = Arc::new(FakeConvert::new().missing(no_wii_key()));
    let h = harness(vec![wii.clone()], fake.clone());
    h.service.add(&[wii.id.clone()]);
    h.service.idle().await;
    assert_eq!(fake.started(), Vec::<ConvertRequest>::new());
    assert_eq!(
        h.all_events(),
        vec![json!({
            "event": "trim:skipped",
            "payload": {
                "title": wii.title,
                "reason": "This Wii conversion needs your Wii common key."
            }
        })]
    );
}

#[tokio::test]
async fn waits_while_a_game_runs_or_a_rom_downloads_and_keeps_games_added_meanwhile() {
    let tmp = temp();
    let dir = tmp.path();
    let a = rom("ps2", &put(&join(dir, &["ps2", "A.iso"]), "x"));
    let b = rom("ps2", &put(&join(dir, &["ps2", "B.iso"]), "x"));
    let fake = Arc::new(FakeConvert::new());
    let b_id = b.id.clone();
    let h = harness_with(vec![a.clone(), b.clone()], fake.clone(), |deps, _, slot| {
        let waits = AtomicI64::new(3);
        let slot = slot.clone();
        deps.wait_reason = Arc::new(move || {
            if waits.load(Ordering::SeqCst) <= 0 {
                return None;
            }
            let left = waits.fetch_sub(1, Ordering::SeqCst) - 1;
            // A game added while the queue waits is not lost.
            if left == 1 {
                let service = slot.lock().clone().unwrap();
                service.add(&[b_id.clone()]);
            }
            Some("a game is running".to_string())
        });
    });
    h.service.add(&[a.id.clone()]);
    h.service.idle().await;
    assert_eq!(
        paths_of(&fake.started()),
        vec![vec![rom_path(&a), rom_path(&b)]]
    );
}

#[tokio::test]
async fn never_takes_its_own_results_games_downloaded_from_another_pc_or_games_gone_meanwhile() {
    let tmp = temp();
    let dir = tmp.path();
    let a = rom("xbox", &put(&join(dir, &["xbox", "A.iso"]), [0u8; 16]));
    let out_path = join(dir, &["xbox", "A (trimmed).iso"]);
    let fake = Arc::new(FakeConvert::new().output({
        let out_path = out_path.clone();
        move |_| out_path.clone()
    }));
    let h = harness(vec![a.clone()], fake.clone());
    h.service.add(&[a.id.clone()]);
    h.service.idle().await;
    assert_eq!(fake.started().len(), 1);
    // The rescan found the result as a new game (the record did not move): never a source, whatever it looks like.
    let out = rom("xbox", &put(&out_path, [0u8; 16]));
    let from_host = rom("ps2", &put(&join(dir, &["ps2", "Host.iso"]), "x"));
    h.games.lock().extend([out.clone(), from_host.clone()]);
    h.service.mark_host_download(&from_host.id);
    h.service
        .add(&[out.id.clone(), from_host.id.clone(), "rom:ps2:gone".into()]);
    h.service.idle().await;
    assert_eq!(fake.started().len(), 1);
}

#[tokio::test]
async fn waits_for_files_that_are_still_changing() {
    let tmp = temp();
    let path = put(&join(tmp.path(), &["ps2", "Copying.iso"]), "a");
    let a = rom("ps2", &path);
    let fake = Arc::new(FakeConvert::new());
    let clock = Arc::new(AtomicI64::new(0));
    let looks = Arc::new(AtomicI64::new(0));
    let h = harness_with(vec![a.clone()], fake.clone(), |deps, _, _| {
        deps.settle_ms = Some(100);
        deps.now = Some({
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        });
        deps.sleep = Some({
            let clock = clock.clone();
            let looks = looks.clone();
            let path = path.clone();
            Arc::new(move |_ms: u64| {
                let look = looks.fetch_add(1, Ordering::SeqCst) + 1;
                clock.fetch_add(60, Ordering::SeqCst);
                // The copy goes on for the first two looks.
                if look <= 2 {
                    append(&path, "more");
                }
                futures::future::ready(()).boxed()
            })
        });
    });
    h.service.add(&[a.id.clone()]);
    h.service.idle().await;
    assert_eq!(fake.started().len(), 1);
    // Not before the file had stayed the same for settleMs.
    assert!(looks.load(Ordering::SeqCst) >= 4);
}

#[tokio::test]
async fn drops_its_queue_when_trim_games_is_turned_off() {
    let tmp = temp();
    let a = rom("ps2", &put(&join(tmp.path(), &["ps2", "A.iso"]), "x"));
    let fake = Arc::new(FakeConvert::new());
    let h = harness_with(vec![a.clone()], fake.clone(), |deps, enabled, _| {
        let enabled = enabled.clone();
        deps.wait_reason = Arc::new(move || {
            enabled.store(false, Ordering::SeqCst);
            Some("a game is running".to_string())
        });
    });
    h.service.add(&[a.id.clone()]);
    h.service.idle().await;
    assert_eq!(fake.started(), Vec::<ConvertRequest>::new());
}

// --- auto-trim: switching it on, other runs, open files and last looks ---

#[tokio::test]
async fn checks_the_rom_games_already_in_the_library_once_only_when_asked_the_switch_on() {
    let tmp = temp();
    let dir = tmp.path();
    let a = rom("ps2", &put(&join(dir, &["ps2", "A.iso"]), "x"));
    let small = rom("ps2", &put(&join(dir, &["ps2", "B.chd"]), "x"));
    let snes = rom("snes", &put(&join(dir, &["snes", "C.sfc"]), "x"));
    let not_installed = rom_over(
        "psp",
        &join(dir, &["psp", "Gone.iso"]),
        json!({ "installed": false }),
    );
    let steam = rom_over(
        "ps2",
        &rom_path(&a),
        json!({ "id": "steam:1", "source": "steam" }),
    );
    let fake = Arc::new(FakeConvert::new());
    let h = harness(
        vec![a.clone(), small, snes, not_installed, steam],
        fake.clone(),
    );
    // Created (app start): nothing is looked at.
    h.service.idle().await;
    assert_eq!(fake.status_calls.load(Ordering::SeqCst), 0);
    h.service.check_library();
    h.service.idle().await;
    assert_eq!(paths_of(&fake.started()), vec![vec![rom_path(&a)]]);
    // Off: the switch does nothing.
    h.set_enabled(false);
    h.service.check_library();
    h.service.idle().await;
    assert_eq!(fake.started().len(), 1);
}

#[tokio::test]
async fn never_trims_back_what_a_convert_run_of_the_user_made() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["wii", "Back.iso"]), "x");
    let back = rom("wii", &iso);
    let fake = Arc::new(FakeConvert::new());
    let h = harness(vec![back.clone()], fake.clone());
    h.service.note_convert_status(&ConvertStatus {
        tool: None,
        downloading: None,
        running: false,
        items: vec![ConvertItem {
            path: join(dir, &["wii", "Back.rvz"]),
            state: ConvertItemState::Done,
            detail: None,
            output: Some(iso.to_uppercase()),
            progress: None,
        }],
        error: None,
    });
    h.service.add(&[back.id.clone()]);
    h.service.idle().await;
    assert_eq!(fake.started(), Vec::<ConvertRequest>::new());
}

#[tokio::test]
async fn waits_while_any_file_of_a_ps3_disc_folder_is_open_elsewhere() {
    let tmp = temp();
    let disc = join(tmp.path(), &["ps3", "Game.ps3"]);
    let eboot = put(
        &join(Path::new(&disc), &["PS3_GAME", "USRDIR", "EBOOT.BIN"]),
        "x",
    );
    let game = rom("ps3", &disc);
    let fake = Arc::new(FakeConvert::new());
    let open = Arc::new(AtomicI64::new(3));
    let looked: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let h = harness_with(vec![game.clone()], fake.clone(), |deps, _, _| {
        let open = open.clone();
        let looked = looked.clone();
        let eboot = PathBuf::from(&eboot);
        deps.in_use = Some(Arc::new(move |file: &Path| {
            looked.lock().push(file.to_path_buf());
            let in_use = file == eboot && open.fetch_sub(1, Ordering::SeqCst) > 0;
            futures::future::ready(in_use).boxed()
        }));
    });
    h.service.add(&[game.id.clone()]);
    h.service.idle().await;
    assert!(looked.lock().contains(&PathBuf::from(&eboot)));
    assert!(open.load(Ordering::SeqCst) < 0);
    let started = fake.started();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].pair_id, "ps3-folder-iso");
}

#[cfg(windows)]
#[tokio::test]
async fn sees_a_file_another_handle_holds_open_exclusive_open_on_windows() {
    use super::auto_trim::file_in_use;

    let tmp = temp();
    let path = put(&join(tmp.path(), &["ps2", "Open.iso"]), "x");
    let handle = std::fs::File::open(&path).unwrap();
    assert!(file_in_use(&path).await);
    drop(handle);
    assert!(!file_in_use(&path).await);
    assert!(!file_in_use(join(tmp.path(), &["nothing.iso"])).await);
}

#[tokio::test]
async fn looks_at_every_gate_again_right_before_starting_a_game_started_a_file_changed() {
    let tmp = temp();
    let path = put(&join(tmp.path(), &["ps2", "A.iso"]), "a");
    let a = rom("ps2", &path);
    let checks = Arc::new(AtomicUsize::new(0));
    let game_running = Arc::new(AtomicBool::new(false));
    let fake = Arc::new(FakeConvert::new().on_check({
        let checks = checks.clone();
        let game_running = game_running.clone();
        let path = path.clone();
        move || {
            let n = checks.fetch_add(1, Ordering::SeqCst) + 1;
            // First batch: a game starts between the look and the start. Second: the file changes.
            if n == 1 {
                game_running.store(true, Ordering::SeqCst);
            }
            if n == 2 {
                append(&path, "more");
            }
        }
    }));
    let h = harness_with(vec![a.clone()], fake.clone(), |deps, _, _| {
        let game_running = game_running.clone();
        let waits = AtomicUsize::new(0);
        deps.wait_reason = Arc::new(move || {
            if !game_running.load(Ordering::SeqCst) {
                return None;
            }
            if waits.fetch_add(1, Ordering::SeqCst) + 1 >= 2 {
                game_running.store(false, Ordering::SeqCst);
            }
            Some("a game is running".to_string())
        });
    });
    h.service.add(&[a.id.clone()]);
    h.service.idle().await;
    assert_eq!(checks.load(Ordering::SeqCst), 3);
    assert_eq!(fake.started().len(), 1);
}

#[tokio::test]
async fn starts_nothing_when_trim_games_is_turned_off_between_the_look_and_the_start() {
    let tmp = temp();
    let a = rom("ps2", &put(&join(tmp.path(), &["ps2", "A.iso"]), "x"));
    // The switch the check turns off: the harness is made with it.
    let switch: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
    let fake = Arc::new(FakeConvert::new().on_check({
        let switch = switch.clone();
        move || {
            if let Some(enabled) = switch.lock().as_ref() {
                enabled.store(false, Ordering::SeqCst);
            }
        }
    }));
    let h = harness(vec![a.clone()], fake.clone());
    *switch.lock() = Some(h.enabled.clone());
    h.service.add(&[a.id.clone()]);
    h.service.idle().await;
    assert_eq!(fake.started(), Vec::<ConvertRequest>::new());
}

#[tokio::test]
async fn drops_games_whose_file_is_gone_right_before_the_start_the_others_still_go() {
    let tmp = temp();
    let dir = tmp.path();
    let a = rom("ps2", &put(&join(dir, &["ps2", "A.iso"]), "x"));
    let b = rom("ps2", &put(&join(dir, &["ps2", "B.iso"]), "x"));
    let fake = Arc::new(FakeConvert::new().on_check({
        let gone = rom_path(&a);
        move || {
            let _ = std::fs::remove_file(&gone);
        }
    }));
    let h = harness(vec![a.clone(), b.clone()], fake.clone());
    h.service.add(&[a.id.clone(), b.id.clone()]);
    h.service.idle().await;
    assert_eq!(paths_of(&fake.started()), vec![vec![rom_path(&b)]]);
}

#[tokio::test]
async fn a_bad_path_refused_by_start_costs_only_its_own_game_the_others_go_one_by_one() {
    let tmp = temp();
    let dir = tmp.path();
    let a = rom("ps2", &put(&join(dir, &["ps2", "A.iso"]), "x"));
    let b = rom("ps2", &put(&join(dir, &["ps2", "B.iso"]), "x"));
    let fake = Arc::new(FakeConvert::new().on_start({
        let bad = rom_path(&a);
        move |request| {
            request
                .paths
                .contains(&bad)
                .then(|| anyhow::anyhow!("A.iso is not a PS2 ISO file."))
        }
    }));
    let h = harness(vec![a.clone(), b.clone()], fake.clone());
    h.service.add(&[a.id.clone(), b.id.clone()]);
    h.service.idle().await;
    assert_eq!(paths_of(&fake.started()), vec![vec![rom_path(&b)]]);
    assert_eq!(
        h.payloads(PlayOutEventName::TrimSkipped),
        vec![json!({ "title": a.title, "reason": "A.iso is not a PS2 ISO file." })]
    );
}

#[tokio::test]
async fn a_start_failure_not_about_a_game_puts_the_games_back_one_that_keeps_failing_skips_them() {
    let tmp = temp();
    let dir = tmp.path();
    let a = rom("ps2", &put(&join(dir, &["ps2", "A.iso"]), "x"));
    let fails = AtomicI64::new(1);
    let fake = Arc::new(FakeConvert::new().on_start(move |_| {
        (fails.fetch_sub(1, Ordering::SeqCst) > 0)
            .then(|| anyhow::anyhow!("The work folder could not be made."))
    }));
    let h = harness(vec![a.clone()], fake.clone());
    h.service.add(&[a.id.clone()]);
    h.service.idle().await;
    assert_eq!(fake.started().len(), 1);
    assert!(!h.any_skipped());

    let b = rom("ps2", &put(&join(dir, &["ps2", "B.iso"]), "x"));
    let always = Arc::new(
        FakeConvert::new()
            .on_start(|_| Some(anyhow::anyhow!("The work folder could not be made."))),
    );
    let h2 = harness(vec![b.clone()], always.clone());
    h2.service.add(&[b.id.clone()]);
    h2.service.idle().await;
    assert_eq!(always.start_calls.load(Ordering::SeqCst), 3);
    assert_eq!(h2.payloads(PlayOutEventName::TrimSkipped).len(), 1);
}

// --- Trim Games: Xbox and Xbox 360 through the Xbox helper ---

fn image_info(value: Value) -> XboxImageInfo {
    serde_json::from_value(value).expect("an Xbox image's info")
}

/// The helper's answers by file name; no answer for any other file.
fn info(by: Vec<(&str, Value)>) -> XboxInfo {
    let by: HashMap<String, XboxImageInfo> = by
        .into_iter()
        .map(|(name, value)| (name.to_string(), image_info(value)))
        .collect();
    Arc::new(move |path: &str| {
        let name = path.rsplit(['\\', '/']).next().unwrap_or("");
        let answer = by.get(name).cloned().map(XboxInfoAnswer::Info);
        futures::future::ready(anyhow::Ok(answer)).boxed()
    })
}

#[tokio::test]
async fn trims_a_full_xbox_360_dump_to_xiso_an_optimized_image_another_platform_or_a_non_iso_stays()
{
    let tmp = temp();
    let x = tmp.path().join("xbox360");
    let full = put(&join(&x, &["Full.iso"]), "x");
    let done = put(&join(&x, &["Done.iso"]), "x");
    let og = put(&join(&x, &["Og.iso"]), "x");
    let zar = put(&join(&x, &["Game.zar"]), "x");
    let lookup = info(vec![
        (
            "Full.iso",
            json!({ "format": "redump", "optimized": false, "platform": "xbox360", "xgd": 3 }),
        ),
        (
            "Done.iso",
            json!({ "format": "xiso", "optimized": true, "platform": "xbox360", "xgd": null }),
        ),
        (
            "Og.iso",
            json!({ "format": "redump", "optimized": false, "platform": "xbox", "xgd": 1 }),
        ),
    ]);
    assert_eq!(
        plan_trim(&rom("xbox360", &full), Some(lookup.clone().into())).await,
        Some(TrimPlanResult::Plan(TrimPlan {
            platform_id: "xbox360".into(),
            pair_id: "x360-iso-xiso".into(),
            paths: vec![full.clone()],
        }))
    );
    assert_eq!(
        plan_trim(&rom("xbox360", &done), Some(lookup.clone().into())).await,
        None
    );
    assert_eq!(
        plan_trim(&rom("xbox360", &og), Some(lookup.clone().into())).await,
        Some(TrimPlanResult::Skip {
            skip: "Og.iso is an Xbox game".into()
        })
    );
    assert_eq!(
        plan_trim(&rom("xbox360", &zar), Some(lookup.clone().into())).await,
        None
    );
}

#[tokio::test]
async fn xbox_a_bare_but_unoptimized_xiso_is_trimmed_when_the_helper_says_so_without_it_the_header_decides(
) {
    let tmp = temp();
    let mut bare = vec![0u8; 0x10000 + 64];
    let magic = b"MICROSOFT*XBOX*MEDIA";
    bare[0x10000..0x10000 + magic.len()].copy_from_slice(magic);
    let path = put(&join(tmp.path(), &["xbox", "Bare.iso"]), &bare);
    let lookup = info(vec![(
        "Bare.iso",
        json!({ "format": "xiso", "optimized": false, "platform": "xbox", "xgd": null }),
    )]);
    assert_eq!(
        plan_of(plan_trim(&rom("xbox", &path), Some(lookup.into())).await).pair_id,
        "xbox-iso-xiso"
    );
    // The helper cannot read it (missing, or not an image it knows): the magic sniff stands in.
    assert_eq!(
        plan_trim(&rom("xbox", &path), Some(info(vec![]).into())).await,
        None
    );
    assert_eq!(plan_trim(&rom("xbox", &path), None).await, None);
}

#[tokio::test]
async fn the_service_sends_xbox_360_dumps_the_helper_did_not_see_as_optimized_through_x360_iso_xiso(
) {
    let tmp = temp();
    let dir = tmp.path();
    let a = rom("xbox360", &put(&join(dir, &["xbox360", "A.iso"]), "x"));
    let b = rom("xbox360", &put(&join(dir, &["xbox360", "B.iso"]), "x"));
    let fake = Arc::new(FakeConvert::new().output(|p| match p.strip_suffix(".iso") {
        Some(stem) => format!("{stem}.xiso.iso"),
        None => p.to_string(),
    }));
    let h = harness_with(vec![a.clone(), b.clone()], fake.clone(), |deps, _, _| {
        deps.xbox_info = Some(info(vec![
            (
                "A.iso",
                json!({ "format": "redump", "optimized": false, "platform": "xbox360", "xgd": 2 }),
            ),
            (
                "B.iso",
                json!({ "format": "xiso", "optimized": true, "platform": "xbox360", "xgd": null }),
            ),
        ]));
    });
    h.service.add(&[a.id.clone(), b.id.clone()]);
    h.service.idle().await;
    assert_eq!(
        fake.started(),
        vec![request("xbox360", "x360-iso-xiso", vec![rom_path(&a)])]
    );
}

// --- Trim Games: review fixes ---

/// What the logger wrote while a test ran (TS `log.info` as a `vi.fn()`): the lines of this thread.
struct LogLines(Arc<Mutex<Vec<String>>>);

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for LogLines {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = MessageOf(String::new());
        event.record(&mut message);
        self.0.lock().push(message.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[tokio::test]
async fn a_file_opened_between_the_look_and_the_start_sends_the_game_back_until_it_is_closed() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    // The test's runtime runs on this thread alone, so the service's lines come here.
    let _capture = tracing::subscriber::set_default(LogLines(lines.clone()));
    let tmp = temp();
    let a = rom("ps2", &put(&join(tmp.path(), &["ps2", "A.iso"]), "x"));
    let fake = Arc::new(FakeConvert::new());
    let looks = Arc::new(AtomicUsize::new(0));
    let h = harness_with(vec![a.clone()], fake.clone(), |deps, _, _| {
        deps.log = create_logger("trim");
        let looks = looks.clone();
        // Closed at the look (next_batch), open at the gate right before start(), closed after that.
        deps.in_use = Some(Arc::new(move |_file: &Path| {
            let in_use = looks.fetch_add(1, Ordering::SeqCst) + 1 == 2;
            futures::future::ready(in_use).boxed()
        }));
    });
    h.service.add(&[a.id.clone()]);
    h.service.idle().await;
    assert!(looks.load(Ordering::SeqCst) >= 4);
    assert_eq!(fake.started().len(), 1);
    assert!(lines
        .lock()
        .iter()
        .any(|line| line.contains("is open in another program")));
}

#[tokio::test]
async fn runs_at_most_three_games_per_start_so_the_gates_are_looked_at_between_runs() {
    let tmp = temp();
    let games: Vec<Game> = ["A", "B", "C", "D", "E"]
        .iter()
        .map(|n| {
            rom(
                "ps2",
                &put(&join(tmp.path(), &["ps2", &format!("{n}.iso")]), "x"),
            )
        })
        .collect();
    let fake = Arc::new(FakeConvert::new());
    let gate_looks = Arc::new(AtomicUsize::new(0));
    let h = harness_with(games.clone(), fake.clone(), |deps, _, _| {
        let gate_looks = gate_looks.clone();
        deps.wait_reason = Arc::new(move || {
            gate_looks.fetch_add(1, Ordering::SeqCst);
            None
        });
    });
    h.service.check_library();
    h.service.idle().await;
    assert_eq!(
        fake.started()
            .iter()
            .map(|r| r.paths.len())
            .collect::<Vec<_>>(),
        vec![3, 2]
    );
    assert!(gate_looks.load(Ordering::SeqCst) >= 4);
    let titles = |games: &[Game]| games.iter().map(|g| g.title.clone()).collect::<Vec<_>>();
    assert_eq!(
        h.payloads(PlayOutEventName::TrimStarted),
        vec![
            json!({ "count": 3, "titles": titles(&games[..3]), "fromLibrary": true }),
            json!({ "count": 2, "titles": titles(&games[3..]), "fromLibrary": true }),
        ]
    );
}

#[tokio::test]
async fn remembers_convert_results_and_host_downloads_across_a_restart_the_switch_on_leaves_them() {
    let tmp = temp();
    let dir = tmp.path();
    let state_file = dir.join("userData").join("trim-games.json");
    let mine = rom("wii", &put(&join(dir, &["wii", "Mine.iso"]), "x"));
    let hosted = rom("ps2", &put(&join(dir, &["ps2", "Hosted.iso"]), "x"));
    let other = rom("ps2", &put(&join(dir, &["ps2", "Other.iso"]), "x"));
    let first = harness_with(
        vec![mine.clone(), hosted.clone(), other.clone()],
        Arc::new(FakeConvert::new()),
        |deps, _, _| deps.state_file = Some(state_file.clone()),
    );
    first.set_enabled(false);
    first.service.note_convert_status(&ConvertStatus {
        tool: None,
        downloading: None,
        running: false,
        items: vec![ConvertItem {
            path: join(dir, &["wii", "Mine.rvz"]),
            state: ConvertItemState::Done,
            detail: None,
            output: Some(rom_path(&mine)),
            progress: None,
        }],
        error: None,
    });
    first.service.mark_host_download(&hosted.id);
    first.service.idle().await;
    first.service.dispose();
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(saved["outputs"], json!([rom_path(&mine).to_lowercase()]));
    assert_eq!(saved["hostGames"], json!([hosted.id]));
    assert_eq!(
        saved["hostPaths"],
        json!([rom_path(&hosted).to_lowercase()])
    );

    // Restart: the host game came back with another id (rescanned); only Other is trimmed.
    let mut rescanned = hosted.clone();
    rescanned.id = "rom:ps2:rescanned".into();
    let fake = Arc::new(FakeConvert::new());
    let second = harness_with(
        vec![mine.clone(), rescanned, other.clone()],
        fake.clone(),
        |deps, _, _| deps.state_file = Some(state_file.clone()),
    );
    second.service.check_library();
    second.service.idle().await;
    assert_eq!(paths_of(&fake.started()), vec![vec![rom_path(&other)]]);
}

#[tokio::test]
async fn a_blocked_direction_no_wii_key_skips_a_whole_batch_with_one_toast() {
    let tmp = temp();
    let games: Vec<Game> = ["A", "B", "C"]
        .iter()
        .map(|n| {
            rom(
                "wii",
                &put(&join(tmp.path(), &["wii", &format!("{n}.iso")]), "x"),
            )
        })
        .collect();
    let fake = Arc::new(FakeConvert::new().missing(no_wii_key()));
    let h = harness(games.clone(), fake.clone());
    h.service
        .add(&games.iter().map(|g| g.id.clone()).collect::<Vec<_>>());
    h.service.idle().await;
    assert_eq!(fake.started(), Vec::<ConvertRequest>::new());
    assert_eq!(
        h.all_events(),
        vec![json!({
            "event": "trim:skipped",
            "payload": {
                "title": games.iter().map(|g| g.title.clone()).collect::<Vec<_>>().join(", "),
                "reason": "This Wii conversion needs your Wii common key.",
                "count": 3
            }
        })]
    );
}
