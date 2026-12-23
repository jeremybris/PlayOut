// Temporary files only: fake helper processes for the PlayOut side, and the real helper (resources\xbox) only on
// synthetic images it packs itself from made-up game folders.
//
// PORT-NOTE: the convert service's fixture is the one convert_service_tests.rs shares (`Harness`); the original's
// `convertSetup` differed from the other files' in its defaults only.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use playout_shared::convert::{
    ConvertDirectionRequest, ConvertItemState, ConvertMissing, ConvertRequest, ConvertStatus,
};
use playout_shared::types::{Game, PlayOutEvent};

use super::auto_trim::{
    create_auto_trim_service, helper_xbox_info, plan_trim, AutoTrimConvert, AutoTrimDeps,
    AutoTrimEvents, AutoTrimLibrary, AutoTrimService, TrimPlanResult, XboxImageFailed, XboxInfo,
    XboxInfoAnswer, XboxInfoOrLater,
};
use super::convert_service_tests::{game_of, read_dir_sorted, Harness, Options};
use super::xbox_helper::{
    parse_helper_line, spawn_helper, sweep_partials, xbox_image_info, HelperLine, HelperOnLine,
    HelperRun, XboxImageAnswer, XboxImageInfo, XboxImageRejected,
};
use crate::emulation::rom_scanner::is_hidden_name;
use crate::logger::{create_logger, Logger};

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-xbox-fixes-")
        .tempdir()
        .unwrap()
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// `join(dir, ...parts)` as text.
fn join(dir: impl AsRef<Path>, parts: &[&str]) -> String {
    let mut path = dir.as_ref().to_path_buf();
    for part in parts {
        path.push(part);
    }
    text(path)
}

fn basename(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").to_string()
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

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

fn rom(platform_id: &str, rom_path: &str) -> Game {
    let name = basename(rom_path);
    game_of(json!({
        "id": format!("rom:{platform_id}:{name}"),
        "source": "rom",
        "externalId": name,
        "platformId": platform_id,
        "title": name,
        "installed": true,
        "romPath": rom_path
    }))
}

fn request(platform_id: &str, pair_id: &str, path: &str) -> ConvertRequest {
    ConvertRequest {
        platform_id: platform_id.to_string(),
        pair_id: pair_id.to_string(),
        reversed: false,
        paths: vec![path.to_string()],
    }
}

struct ConvertSetup {
    h: Harness,
    exe: String,
}

impl ConvertSetup {
    fn trash_calls(&self) -> usize {
        self.h.trashed.lock().len()
    }
}

/// The convert service of these tests: `run_helper` plays the Xbox helper; `xbox_helper` is the helper's path (one in
/// the temporary folder when left out, made by the tests that need it there).
fn convert_setup(
    dir: &Path,
    run_helper: Option<HelperRun>,
    xbox_helper: Option<PathBuf>,
) -> ConvertSetup {
    let exe = dir.join("helper").join("PlayOutXbox.exe");
    let xbox_helper = xbox_helper.unwrap_or_else(|| exe.clone());
    let h = Harness::new(
        dir,
        Options {
            rekey_result: Some("moved".to_string()),
            rom_extensions: Some(Arc::new(|_: &str| {
                Some(vec![
                    ".iso".to_string(),
                    ".zar".to_string(),
                    ".xex".to_string(),
                ])
            })),
            trash_removes: true,
            run_helper,
            xbox_helper: Some(xbox_helper),
            ..Options::default()
        },
    );
    ConvertSetup { h, exe: text(exe) }
}

type Print = Arc<dyn Fn(Value) + Send + Sync>;
type UntilStopped = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

struct FakeHelper {
    run_helper: HelperRun,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    waiting: tokio::sync::watch::Receiver<bool>,
}

/// A helper process played by a function. `until_stopped()` is how it keeps running until PlayOut stops it, and
/// `waiting` turns true when it gets there: a test stops the run only then, once everything the helper wrote and
/// printed before it is done. (Watching for the helper's file instead stops too early under load: a file exists from
/// the moment it is opened, before its bytes are written and before the helper's next line.)
fn fake_helper(
    behave: impl Fn(Vec<String>, Print, CancellationToken, UntilStopped) -> BoxFuture<'static, i32>
        + Send
        + Sync
        + 'static,
) -> FakeHelper {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let (now_waiting, waiting) = tokio::sync::watch::channel(false);
    let now_waiting = Arc::new(now_waiting);
    let run_helper: HelperRun = {
        let calls = calls.clone();
        Arc::new(
            move |_exe: PathBuf,
                  args: Vec<String>,
                  on_line: HelperOnLine,
                  signal: CancellationToken| {
                calls.lock().push(args.clone());
                let until_stopped: UntilStopped = {
                    let now_waiting = now_waiting.clone();
                    let signal = signal.clone();
                    Arc::new(move || {
                        now_waiting.send_replace(true);
                        let signal = signal.clone();
                        // A stop that already came is a stop.
                        async move { signal.cancelled().await }.boxed()
                    })
                };
                let print: Print = Arc::new(move |v: Value| on_line(&v.to_string()));
                let ran = behave(args, print, signal, until_stopped);
                async move { Ok(ran.await) }.boxed()
            },
        )
    };
    FakeHelper {
        run_helper,
        calls,
        waiting,
    }
}

/// The fake helper got as far as waiting for the stop: within 5 s, or the test says what never happened.
async fn reached(helper: &FakeHelper) {
    let mut waiting = helper.waiting.clone();
    let got = tokio::time::timeout(Duration::from_secs(5), waiting.wait_for(|w| *w)).await;
    assert!(
        matches!(got, Ok(Ok(_))),
        "the helper never got to waiting for the stop"
    );
}

/// A helper stand-in that only prints lines and exits.
fn plain_run(
    behave: impl Fn(HelperOnLine) -> anyhow::Result<i32> + Send + Sync + 'static,
) -> HelperRun {
    Arc::new(
        move |_exe: PathBuf,
              _args: Vec<String>,
              on_line: HelperOnLine,
              _signal: CancellationToken| {
            let ran = behave(on_line);
            async move { ran }.boxed()
        },
    )
}

fn image_info(format: &str, optimized: bool, platform: &str, xgd: Option<i64>) -> XboxInfoAnswer {
    XboxInfoAnswer::Info(XboxImageInfo {
        format: format.to_string(),
        optimized,
        platform: Some(platform.to_string()),
        xgd,
    })
}

/// A look at Xbox images that counts its calls: `answer` gets the call's number (from 1).
fn counted_info(
    answer: impl Fn(usize) -> Option<XboxInfoAnswer> + Send + Sync + 'static,
) -> (XboxInfo, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let info: XboxInfo = {
        let calls = calls.clone();
        Arc::new(move |_path: &str| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            futures::future::ready(anyhow::Ok(answer(n))).boxed()
        })
    };
    (info, calls)
}

fn look(info: &XboxInfo) -> Option<XboxInfoOrLater> {
    Some(XboxInfoOrLater::Info(info.clone()))
}

/// What the loggers wrote, line by line (the original's `log.info` mock).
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

// --- 1. quitting mid-conversion; unfinished outputs are never games ---

#[tokio::test]
async fn stop_resolves_only_once_the_helper_has_ended_and_its_partial_output_is_gone() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["roms", "Game.iso"]), "x");
    let partial = join(dir, &["roms", "Game.playout-partial.xiso.iso"]);
    let helper = fake_helper({
        let partial = partial.clone();
        move |_args, print, _signal, until_stopped| {
            let partial = partial.clone();
            async move {
                put(&partial, "half");
                print(json!({ "type": "progress", "phase": "trim", "percent": 5 }));
                until_stopped().await;
                // The killed process takes a moment to close.
                tokio::time::sleep(Duration::from_millis(150)).await;
                3
            }
            .boxed()
        }
    });
    let t = convert_setup(dir, Some(helper.run_helper.clone()), None);
    put(&t.exe, "x");
    t.h.service
        .start(request("xbox360", "x360-iso-xiso", &iso))
        .await
        .unwrap();
    reached(&helper).await;
    assert!(exists(&partial));
    t.h.service.stop().await;
    assert!(!exists(&partial));
    let last = t.h.last().unwrap();
    assert!(!last.running);
    assert_eq!(
        last.items.iter().map(|i| i.state).collect::<Vec<_>>(),
        vec![ConvertItemState::Stopped]
    );
    assert!(exists(&iso));
    // Nothing running: at once.
    t.h.service.stop().await;
}

#[tokio::test]
async fn the_rom_scan_and_trim_games_ignore_playout_partial_names() {
    let tmp = temp();
    let dir = tmp.path();
    assert!(is_hidden_name("Game.playout-partial.iso"));
    assert!(is_hidden_name("Game.PLAYOUT-PARTIAL"));
    assert!(is_hidden_name("Game.playout-partial-source.iso"));
    assert!(!is_hidden_name("Game (partial).iso"));
    let path = put(&join(dir, &["xbox360", "Game.playout-partial.iso"]), "x");
    let (xbox_info, calls) = counted_info(|_| None);
    assert_eq!(
        plan_trim(&rom("xbox360", &path), look(&xbox_info)).await,
        None
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_start_up_sweep_removes_only_names_with_the_marker_a_few_levels_deep() {
    let tmp = temp();
    let dir = tmp.path();
    let x = dir.join("roms").join("xbox360");
    put(&join(&x, &["A.playout-partial.iso"]), "x");
    put(&join(&x, &["B.playout-partial", "default.xex"]), "x");
    put(&join(&x, &["Sub", "C.playout-partial-source.iso"]), "x");
    put(&join(&x, &["Keep.iso"]), "x");
    put(&join(&x, &["Keep partial.iso"]), "x");
    put(&join(&x, &["playout-partial notes.txt"]), "x");
    put(&join(&x, &["Sub", "Keep.xiso.iso"]), "x");
    let removed = sweep_partials(&[x.clone(), dir.join("missing")], None).await;
    let mut names: Vec<String> = removed
        .iter()
        .map(|p| text(p)[text(&x).len() + 1..].to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "A.playout-partial.iso".to_string(),
            "B.playout-partial".to_string(),
            join("Sub", &["C.playout-partial-source.iso"]),
        ]
    );
    assert_eq!(
        read_dir_sorted(&x),
        vec![
            "Keep partial.iso",
            "Keep.iso",
            "Sub",
            "playout-partial notes.txt"
        ]
    );
    assert_eq!(read_dir_sorted(x.join("Sub")), vec!["Keep.xiso.iso"]);
}

// --- 2. an extract that renamed files for Windows keeps the original ---

#[tokio::test]
async fn done_with_renamed_above_0_result_kept_original_not_recycled_and_why() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["roms", "Game.iso"]), "x");
    let out = join(dir, &["roms", "Game"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal, _until_stopped| {
            let out = out.clone();
            async move {
                put(&join(&out, &["_ux.txt"]), "x");
                print(
                    json!({ "type": "done", "output": out, "files": 1, "bytes": 1, "renamed": 2 }),
                );
                0
            }
            .boxed()
        }
    });
    let t = convert_setup(dir, Some(helper.run_helper.clone()), None);
    put(&t.exe, "x");
    t.h.service
        .start(request("xbox360", "x360-iso-folder", &iso))
        .await
        .unwrap();
    let item = t.h.finished().await.items[0].clone();
    assert_eq!(item.state, ConvertItemState::Done);
    assert_eq!(item.output.as_deref(), Some(out.as_str()));
    assert_eq!(
        item.detail.as_deref(),
        Some("→ Game (verified) (original kept: 2 names were changed for Windows)")
    );
    assert_eq!(t.trash_calls(), 0);
}

// --- 4. progress never goes backwards ---

#[tokio::test]
async fn maps_the_helpers_overall_percent_and_clamps_within_an_item() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["roms", "Game.iso"]), "x");
    let out = join(dir, &["roms", "Game.chd"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal, _until_stopped| {
            let out = out.clone();
            async move {
                // PORT-NOTE: the original put every line a second apart by mocking Date.now, so that none is held
                // back by the half-second emit throttle; the service reads the real clock here, so the lines wait.
                let steps: [(&str, i64, i64, i64); 7] = [
                    ("trim", 0, 1, 0),
                    ("trim", 100, 1, 25),
                    ("verify", 0, 2, 25),
                    ("verify", 100, 2, 50),
                    ("chd", 0, 3, 50),
                    // A stray lower value (an older helper, a reordered line) does not pull the bar back.
                    ("chd", 20, 3, 40),
                    ("verify", 50, 4, 87),
                ];
                for (phase, percent, stage, overall) in steps {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    print(json!({
                        "type": "progress",
                        "phase": phase,
                        "percent": percent,
                        "stage": stage,
                        "stages": 4,
                        "overall": overall
                    }));
                }
                tokio::time::sleep(Duration::from_millis(600)).await;
                put(&out, "x");
                print(json!({ "type": "done", "output": out }));
                0
            }
            .boxed()
        }
    });
    let t = convert_setup(dir, Some(helper.run_helper.clone()), None);
    put(&t.exe, "x");
    t.h.service
        .start(request("xbox", "xbox-iso-chd", &iso))
        .await
        .unwrap();
    let item = t.h.finished().await.items[0].clone();
    assert_eq!(item.state, ConvertItemState::Done);
    assert_eq!(item.output.as_deref(), Some(out.as_str()));
    let seen: Vec<f64> =
        t.h.statuses
            .lock()
            .iter()
            .filter_map(|s| s.items.first().and_then(|i| i.progress))
            .collect();
    assert_eq!(seen, vec![0.0, 0.25, 0.25, 0.5, 0.5, 0.5, 0.87]);
    for pair in seen.windows(2) {
        assert!(pair[1] >= pair[0]);
    }
    match parse_helper_line(
        r#"{"type":"progress","phase":"chd","percent":5,"stage":3,"stages":4,"overall":51}"#,
    ) {
        Some(HelperLine::Progress {
            stage,
            stages,
            overall,
            ..
        }) => {
            assert_eq!(stage, Some(3.0));
            assert_eq!(stages, Some(4.0));
            assert_eq!(overall, Some(51.0));
        }
        other => panic!("expected a progress line, got {other:?}"),
    }
}

// --- the Trim Games fixture ---

fn idle_status() -> ConvertStatus {
    ConvertStatus {
        tool: None,
        downloading: None,
        running: false,
        items: vec![],
        error: None,
    }
}

/// One fake Convert that finishes each run at once.
struct InstantConvert {
    started: Arc<Mutex<Vec<ConvertRequest>>>,
}

#[async_trait]
impl AutoTrimConvert for InstantConvert {
    async fn status(&self) -> anyhow::Result<ConvertStatus> {
        Ok(idle_status())
    }

    async fn check(
        &self,
        _request: &ConvertDirectionRequest,
    ) -> anyhow::Result<Vec<ConvertMissing>> {
        Ok(vec![])
    }

    async fn start(&self, request: &ConvertRequest) -> anyhow::Result<ConvertStatus> {
        self.started.lock().push(request.clone());
        Ok(idle_status())
    }
}

struct Games(Vec<Game>);

impl AutoTrimLibrary for Games {
    fn games(&self) -> Vec<Game> {
        self.0.clone()
    }
}

struct NoEvents;

impl AutoTrimEvents for NoEvents {
    fn emit(&self, _event: PlayOutEvent) {}
}

/// The service once it is made: what a stand-in calls back into.
type ServiceSlot = Arc<Mutex<Option<Arc<AutoTrimService>>>>;

struct TrimHarness {
    started: Arc<Mutex<Vec<ConvertRequest>>>,
    service: Arc<AutoTrimService>,
}

impl TrimHarness {
    fn started(&self) -> Vec<ConvertRequest> {
        self.started.lock().clone()
    }
}

/// A Trim Games service over one fake Convert that finishes each run at once.
fn trim_harness(
    games: Vec<Game>,
    over: impl FnOnce(&mut AutoTrimDeps, &ServiceSlot),
) -> TrimHarness {
    let started: Arc<Mutex<Vec<ConvertRequest>>> = Arc::default();
    let slot: ServiceSlot = Arc::default();
    let mut deps = AutoTrimDeps {
        enabled: Arc::new(|| true),
        library: Arc::new(Games(games)),
        convert: Arc::new(InstantConvert {
            started: started.clone(),
        }),
        wait_reason: Arc::new(|| None),
        events: Arc::new(NoEvents),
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
    over(&mut deps, &slot);
    let service = Arc::new(create_auto_trim_service(deps));
    *slot.lock() = Some(service.clone());
    TrimHarness { started, service }
}

// --- 5. Trim Games asks the helper once a file has settled, and remembers the answer ---

#[tokio::test]
async fn no_info_while_the_file_is_still_being_copied_one_look_once_it_has_settled() {
    let tmp = temp();
    let path = put(&join(tmp.path(), &["xbox360", "Copying.iso"]), "a");
    let game = rom("xbox360", &path);
    let clock = Arc::new(AtomicI64::new(0));
    let looks = Arc::new(AtomicUsize::new(0));
    let (xbox_info, calls) =
        counted_info(|_| Some(image_info("redump", false, "xbox360", Some(2))));
    let h = trim_harness(vec![game.clone()], |deps, _| {
        deps.xbox_info = Some(xbox_info.clone());
        deps.settle_ms = Some(100);
        deps.now = Some({
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        });
        deps.sleep = Some({
            let (clock, looks, path) = (clock.clone(), looks.clone(), path.clone());
            Arc::new(move |_ms: u64| {
                let n = looks.fetch_add(1, Ordering::SeqCst) + 1;
                clock.fetch_add(60, Ordering::SeqCst);
                if n <= 3 {
                    append(&path, "more");
                }
                futures::future::ready(()).boxed()
            })
        });
    });
    h.service.add(&[game.id.clone()]);
    h.service.idle().await;
    assert!(looks.load(Ordering::SeqCst) >= 5);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.started(),
        vec![request("xbox360", "x360-iso-xiso", &path)]
    );
}

#[tokio::test]
async fn the_same_file_size_and_time_is_not_looked_at_twice_a_changed_one_is() {
    let tmp = temp();
    let path = put(&join(tmp.path(), &["xbox", "Done.iso"]), "a");
    let game = rom("xbox", &path);
    let (xbox_info, calls) = counted_info(|_| Some(image_info("xiso", true, "xbox", None)));
    let h = trim_harness(vec![game.clone()], |deps, _| {
        deps.xbox_info = Some(xbox_info.clone());
    });
    h.service.add(&[game.id.clone()]);
    h.service.idle().await;
    h.service.add(&[game.id.clone()]);
    h.service.idle().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    append(&path, "b");
    h.service.add(&[game.id.clone()]);
    h.service.idle().await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(h.started(), vec![]);
}

// --- 6. an image the helper refused is skipped, never sent to Convert ---

#[tokio::test]
async fn exit_1_with_an_error_line_is_a_refusal_a_helper_that_cannot_start_is_no_answer() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    // The test's runtime runs on this thread alone, so the service's lines come here.
    let _capture = tracing::subscriber::set_default(LogLines(lines.clone()));
    let tmp = temp();
    let refusing = plain_run(|on_line| {
        on_line(
            r#"{"type":"error","message":"not an Xbox or Xbox 360 disc image","refused":true}"#,
        );
        Ok(1)
    });
    assert_eq!(
        xbox_image_info("x.exe", "Game.iso", Some(refusing.clone()), None, None).await,
        Some(XboxImageAnswer::Rejected(XboxImageRejected {
            rejected: "not an Xbox or Xbox 360 disc image".to_string()
        }))
    );
    let missing = plain_run(|_| Err(anyhow::anyhow!("spawn ENOENT")));
    assert_eq!(
        xbox_image_info("x.exe", "Game.iso", Some(missing), None, None).await,
        None
    );
    // Killed or crashed (no error line): no answer either.
    assert_eq!(
        xbox_image_info("x.exe", "Game.iso", Some(plain_run(|_| Ok(3))), None, None).await,
        None
    );
    assert_eq!(
        xbox_image_info("x.exe", "Game.iso", Some(plain_run(|_| Ok(1))), None, None).await,
        None
    );

    let path = put(
        &join(tmp.path(), &["xbox360", "Broken.iso"]),
        vec![0u8; 0x10000 + 64],
    );
    let game = rom("xbox360", &path);
    let xbox_info: XboxInfo = {
        let refusing = refusing.clone();
        Arc::new(move |p: &str| {
            let refusing = refusing.clone();
            let p = p.to_string();
            async move {
                let answer = xbox_image_info("x.exe", &p, Some(refusing), None, None).await;
                anyhow::Ok(answer.map(XboxInfoAnswer::from))
            }
            .boxed()
        })
    };
    assert_eq!(
        plan_trim(&game, look(&xbox_info)).await,
        Some(TrimPlanResult::Skip {
            skip: "Broken.iso: not an Xbox or Xbox 360 disc image".to_string()
        })
    );
    // Without an answer the header decides (no XDVDFS magic here: trimmed).
    let (no_answer, _) = counted_info(|_| None);
    match plan_trim(&game, look(&no_answer)).await {
        Some(TrimPlanResult::Plan(plan)) => assert_eq!(plan.pair_id, "x360-iso-xiso"),
        other => panic!("expected a plan, got {other:?}"),
    }
    let h = trim_harness(vec![game.clone()], |deps, _| {
        deps.xbox_info = Some(xbox_info.clone());
        deps.log = create_logger("trim");
    });
    h.service.add(&[game.id.clone()]);
    h.service.idle().await;
    assert_eq!(h.started(), vec![]);
    assert!(lines.lock().iter().any(|line| line
        == "Trim Games: Broken.iso skipped: Broken.iso: not an Xbox or Xbox 360 disc image"));
}

// --- the real helper (resources\xbox) on synthetic images only ---

/// The real helper, where it can run (Windows, and the helper built).
fn real_helper() -> Option<PathBuf> {
    let exe = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("xbox")
        .join("PlayOutXbox.exe");
    (cfg!(windows) && exe.exists()).then_some(exe)
}

struct HelperResult {
    code: i32,
    lines: Vec<HelperLine>,
}

/// Run the real helper: exit code and its JSON lines.
async fn helper(
    exe: &Path,
    args: &[&str],
    on_line: impl Fn(&HelperLine) + Send + Sync + 'static,
) -> HelperResult {
    let lines: Arc<Mutex<Vec<HelperLine>>> = Arc::default();
    let code = spawn_helper(
        exe.to_path_buf(),
        args.iter().map(|a| a.to_string()).collect(),
        {
            let lines = lines.clone();
            Arc::new(move |line: &str| {
                let Some(parsed) = parse_helper_line(line) else {
                    return;
                };
                lines.lock().push(parsed.clone());
                on_line(&parsed);
            })
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let lines = lines.lock().clone();
    HelperResult { code, lines }
}

/// A made-up game folder packed into an image by the real helper.
async fn synthetic(exe: &Path, dir: &Path, name: &str, files: &[(&str, Vec<u8>)]) -> String {
    let tree = dir.join("src").join(name);
    for (path, data) in files {
        let parts: Vec<&str> = path.split('/').collect();
        put(&join(&tree, &parts), data);
    }
    let iso = join(dir, &[&format!("{name}.iso")]);
    let packed = helper(exe, &["pack", &text(&tree), &iso], |_| {}).await;
    assert_eq!(packed.code, 0, "{:?}", packed.lines.last());
    iso
}

fn xex() -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    b[..4].copy_from_slice(b"XEX2");
    b
}

/// `bytes.indexOf(needle)`.
fn index_of(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes.windows(needle.len()).position(|w| w == needle)
}

// --- the real Xbox helper: review fixes on synthetic images ---

#[tokio::test]
async fn real_helper_3_an_output_that_appears_during_the_run_is_never_replaced_the_partial_goes() {
    let Some(exe) = real_helper() else {
        return;
    };
    let tmp = temp();
    let dir = tmp.path();
    let iso = synthetic(
        &exe,
        dir,
        "Big",
        &[
            ("default.xex", xex()),
            ("media/big.bin", vec![3u8; 48 * 1024 * 1024]),
        ],
    )
    .await;
    let out = join(dir, &["out", "Big.zar"]);
    std::fs::create_dir(dir.join("out")).unwrap();
    let placed = Arc::new(AtomicUsize::new(0));
    let run = helper(&exe, &["zar", &iso, &out], {
        let (placed, out) = (placed.clone(), out.clone());
        move |line| {
            if matches!(line, HelperLine::Progress { .. })
                && placed.fetch_add(1, Ordering::SeqCst) == 0
            {
                std::fs::write(&out, "mine").unwrap();
            }
        }
    })
    .await;
    assert!(placed.load(Ordering::SeqCst) > 0);
    assert_eq!(run.code, 1);
    assert_eq!(
        run.lines.last(),
        Some(&HelperLine::Error {
            message: format!("{out} appeared during the conversion"),
            refused: Some(true),
        })
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "mine");
    assert_eq!(read_dir_sorted(dir.join("out")), vec!["Big.zar"]);
    // Every progress line carries the overall percent, never going back.
    let overall: Vec<f64> = run
        .lines
        .iter()
        .filter_map(|l| match l {
            HelperLine::Progress { overall, .. } => Some(overall.expect("an overall percent")),
            _ => None,
        })
        .collect();
    assert!(overall.len() > 1);
    for pair in overall.windows(2) {
        assert!(pair[1] >= pair[0]);
    }
}

#[tokio::test]
async fn real_helper_2_names_windows_cannot_hold_every_file_is_still_hashed_at_its_renamed_path_convert_keeps_the_image(
) {
    let Some(exe) = real_helper() else {
        return;
    };
    let tmp = temp();
    let dir = tmp.path();
    let data = vec![9u8; 70_000];
    let iso = synthetic(
        &exe,
        dir,
        "Odd",
        &[
            ("default.xex", xex()),
            ("aux-txt", data.clone()),
            ("trail_", b"trailing".to_vec()),
            ("media/plain.bin", vec![1u8; 5000]),
        ],
    )
    .await;
    // Rename two entries inside the image to names Windows cannot hold (same length: the tree stays valid).
    let mut bytes = std::fs::read(&iso).unwrap();
    for (from, to) in [("aux-txt", "aux.txt"), ("trail_", "trail.")] {
        let at = index_of(&bytes, from.as_bytes()).unwrap_or(0);
        assert!(at > 0);
        bytes[at..at + to.len()].copy_from_slice(to.as_bytes());
    }
    let roms = dir.join("roms");
    let odd = put(&join(&roms, &["Odd.iso"]), &bytes);

    let check = join(dir, &["check"]);
    let extracted = helper(&exe, &["extract", &odd, &check], |_| {}).await;
    assert_eq!(extracted.code, 0, "{:?}", extracted.lines.last());
    match extracted.lines.last() {
        Some(HelperLine::Done(done)) => {
            assert_eq!(done.get("files"), Some(&json!(4)));
            assert_eq!(done.get("renamed"), Some(&json!(2)));
        }
        other => panic!("expected a done line, got {other:?}"),
    }
    assert_eq!(
        read_dir_sorted(&check),
        vec!["_ux.txt", "default.xex", "media", "trail_"]
    );
    assert_eq!(std::fs::read(join(&check, &["_ux.txt"])).unwrap(), data);

    let t = convert_setup(dir, None, Some(exe.clone()));
    t.h.service
        .start(request("xbox360", "x360-iso-folder", &odd))
        .await
        .unwrap();
    let item = t.h.finished().await.items[0].clone();
    assert_eq!(item.state, ConvertItemState::Done);
    assert_eq!(item.output, Some(join(&roms, &["Odd"])));
    assert_eq!(
        item.detail.as_deref(),
        Some("→ Odd (verified) (original kept: 2 names were changed for Windows)")
    );
    assert_eq!(t.trash_calls(), 0);
    assert!(exists(&odd));
}

#[tokio::test]
async fn real_helper_6_info_a_file_that_is_not_an_xbox_image_is_refused_a_missing_helper_is_no_answer(
) {
    let Some(exe) = real_helper() else {
        return;
    };
    let tmp = temp();
    let dir = tmp.path();
    let junk = put(&join(dir, &["Junk.iso"]), vec![0x5au8; 3 * 1024 * 1024]);
    assert_eq!(
        xbox_image_info(&exe, &junk, None, None, None).await,
        Some(XboxImageAnswer::Rejected(XboxImageRejected {
            rejected: "not an Xbox or Xbox 360 disc image (no XDVDFS file system found)"
                .to_string()
        }))
    );
    assert_eq!(
        xbox_image_info(dir.join("None.exe"), &junk, None, None, None).await,
        None
    );
}

// --- 7. a stop removes only what this run made at the output ---

#[tokio::test]
async fn a_result_the_helper_reported_exit_0_done_names_it_size_matches_goes() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["roms", "Game.iso"]), "x");
    let out = join(dir, &["roms", "Game.xiso.iso"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal, until_stopped| {
            let out = out.clone();
            async move {
                put(&out, "xiso");
                print(json!({ "type": "done", "output": out, "outputBytes": 4 }));
                until_stopped().await;
                0
            }
            .boxed()
        }
    });
    let t = convert_setup(dir, Some(helper.run_helper.clone()), None);
    put(&t.exe, "x");
    t.h.service
        .start(request("xbox360", "x360-iso-xiso", &iso))
        .await
        .unwrap();
    reached(&helper).await;
    assert!(exists(&out));
    t.h.service.stop().await;
    assert!(!exists(&out));
    assert!(exists(&iso));
    let last = t.h.last().unwrap();
    assert!(!last.running);
    assert_eq!(
        last.items.iter().map(|i| i.state).collect::<Vec<_>>(),
        vec![ConvertItemState::Stopped]
    );
}

#[tokio::test]
async fn something_that_appeared_at_the_output_from_elsewhere_the_helper_refused_it_stays() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["roms", "Game.iso"]), "x");
    let out = join(dir, &["roms", "Game.xiso.iso"]);
    let partial = join(dir, &["roms", "Game.playout-partial.xiso.iso"]);
    let helper = fake_helper({
        let (out, partial) = (out.clone(), partial.clone());
        move |_args, print, _signal, until_stopped| {
            let (out, partial) = (out.clone(), partial.clone());
            async move {
                put(&partial, "half");
                // Another program writes the output meanwhile; the helper will not replace it.
                put(&out, "mine");
                print(json!({
                    "type": "error",
                    "message": format!("{out} appeared during the conversion"),
                    "refused": true
                }));
                until_stopped().await;
                1
            }
            .boxed()
        }
    });
    let t = convert_setup(dir, Some(helper.run_helper.clone()), None);
    put(&t.exe, "x");
    t.h.service
        .start(request("xbox360", "x360-iso-xiso", &iso))
        .await
        .unwrap();
    reached(&helper).await;
    assert!(exists(&out));
    t.h.service.stop().await;
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "mine");
    assert!(!exists(&partial));
    assert!(exists(&iso));
}

#[tokio::test]
async fn a_done_line_naming_the_output_but_of_another_size_does_not_make_it_this_runs() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["roms", "Game.iso"]), "x");
    let out = join(dir, &["roms", "Game.xiso.iso"]);
    let helper = fake_helper({
        let out = out.clone();
        move |_args, print, _signal, until_stopped| {
            let out = out.clone();
            async move {
                put(&out, "replaced by someone else");
                print(json!({ "type": "done", "output": out, "outputBytes": 4 }));
                until_stopped().await;
                0
            }
            .boxed()
        }
    });
    let t = convert_setup(dir, Some(helper.run_helper.clone()), None);
    put(&t.exe, "x");
    t.h.service
        .start(request("xbox360", "x360-iso-xiso", &iso))
        .await
        .unwrap();
    reached(&helper).await;
    assert!(exists(&out));
    t.h.service.stop().await;
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "replaced by someone else"
    );
}

// --- 8. a stop or PlayOut closing while a run is still being checked ---

fn instant_helper() -> FakeHelper {
    fake_helper(|_args, _print, _signal, _until_stopped| async { 0 }.boxed())
}

#[tokio::test]
async fn stop_during_the_checks_the_run_never_starts_its_items_are_stopped() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["roms", "Game.iso"]), "x");
    let helper = instant_helper();
    let t = convert_setup(dir, Some(helper.run_helper.clone()), None);
    put(&t.exe, "x");
    // As far as its first wait, as calling the original went: the checks are under way.
    let mut started = Box::pin(t.h.service.start(request("xbox360", "x360-iso-xiso", &iso)));
    assert!(futures::poll!(started.as_mut()).is_pending());
    t.h.service.stop().await;
    let status = started.await.unwrap();
    assert!(!status.running);
    assert_eq!(
        status
            .items
            .iter()
            .map(|i| (i.path.clone(), i.state))
            .collect::<Vec<_>>(),
        vec![(iso.clone(), ConvertItemState::Stopped)]
    );
    assert_eq!(*helper.calls.lock(), Vec::<Vec<String>>::new());
    assert!(!t.h.service.status().await.running);
    // Not closed: the next start runs.
    put(&join(dir, &["roms", "Game.xiso.iso"]), "x");
    t.h.service
        .start(request("xbox360", "x360-iso-xiso", &iso))
        .await
        .unwrap();
    assert_eq!(
        t.h.finished().await.items[0].state,
        ConvertItemState::Skipped
    );
}

#[tokio::test]
async fn close_during_the_checks_stops_that_run_every_later_start_rejects_at_once() {
    let tmp = temp();
    let dir = tmp.path();
    let iso = put(&join(dir, &["roms", "Game.iso"]), "x");
    let helper = instant_helper();
    let t = convert_setup(dir, Some(helper.run_helper.clone()), None);
    put(&t.exe, "x");
    let mut started = Box::pin(t.h.service.start(request("xbox360", "x360-iso-xiso", &iso)));
    assert!(futures::poll!(started.as_mut()).is_pending());
    t.h.service.close().await;
    let status = started.await.unwrap();
    assert!(!status.running);
    assert_eq!(
        status.items.iter().map(|i| i.state).collect::<Vec<_>>(),
        vec![ConvertItemState::Stopped]
    );
    let err =
        t.h.service
            .start(request("xbox360", "x360-iso-xiso", &iso))
            .await
            .unwrap_err();
    assert!(err.to_string().contains("closing"), "{err}");
    assert_eq!(*helper.calls.lock(), Vec::<Vec<String>>::new());
}

#[tokio::test]
async fn trim_games_disposed_while_the_last_gate_is_looked_at_starts_nothing() {
    let tmp = temp();
    let path = put(&join(tmp.path(), &["ps2", "Game.iso"]), "x");
    let game = rom("ps2", &path);
    let looks = Arc::new(AtomicUsize::new(0));
    let h = trim_harness(vec![game.clone()], |deps, slot| {
        let (looks, slot) = (looks.clone(), slot.clone());
        // The first look is the queue's; the second is the gate's, right before start().
        deps.in_use = Some(Arc::new(move |_file: &Path| {
            if looks.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                if let Some(service) = slot.lock().as_ref() {
                    service.dispose();
                }
            }
            futures::future::ready(false).boxed()
        }));
    });
    h.service.add(&[game.id.clone()]);
    h.service.idle().await;
    assert_eq!(looks.load(Ordering::SeqCst), 2);
    assert_eq!(h.started(), vec![]);
}

// --- 9. only a refusal of the image is a rejection; other helper errors are looked at again ---

fn failing(line: String, code: i32) -> HelperRun {
    plain_run(move |on_line| {
        on_line(&line);
        Ok(code)
    })
}

fn io_line() -> String {
    json!({
        "type": "error",
        "message":
            "IOException: The process cannot access the file because it is being used by another process."
    })
    .to_string()
}

/// What `on_failed` was told.
#[derive(Default)]
struct Told(Mutex<Vec<String>>);

impl Told {
    fn told(&self) -> Vec<String> {
        self.0.lock().clone()
    }
}

/// What a helper leaves when it is killed for not answering: an error line on its way out and exit 1; its words say
/// nothing about the image.
fn stuck(killed: Arc<AtomicUsize>) -> HelperRun {
    Arc::new(
        move |_exe: PathBuf,
              _args: Vec<String>,
              on_line: HelperOnLine,
              signal: CancellationToken| {
            let killed = killed.clone();
            async move {
                signal.cancelled().await;
                killed.fetch_add(1, Ordering::SeqCst);
                on_line(
                    &json!({ "type": "error", "message": "cancelled", "refused": true })
                        .to_string(),
                );
                Ok(1)
            }
            .boxed()
        },
    )
}

fn failed_of(answer: anyhow::Result<Option<XboxInfoAnswer>>) -> String {
    match answer.unwrap() {
        Some(XboxInfoAnswer::Failed(XboxImageFailed { failed })) => failed,
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[tokio::test]
async fn xbox_image_info_exit_1_without_refused_is_no_answer_told_to_on_failed_with_it_a_rejection()
{
    let failed = Told::default();
    let on_failed = |message: &str| failed.0.lock().push(message.to_string());
    assert_eq!(
        xbox_image_info(
            "x.exe",
            "Game.iso",
            Some(failing(io_line(), 1)),
            Some(&on_failed),
            None
        )
        .await,
        None
    );
    assert_eq!(failed.told().len(), 1);
    assert!(failed.told()[0].starts_with("IOException: "));
    // An older helper (no "refused" at all) is never taken as a refusal either.
    let old = failing(
        json!({ "type": "error", "message": "not an Xbox image" }).to_string(),
        1,
    );
    assert_eq!(
        xbox_image_info("x.exe", "Game.iso", Some(old), None, None).await,
        None
    );
    let refused = Told::default();
    let on_refused = |message: &str| refused.0.lock().push(message.to_string());
    let refusing = failing(
        json!({ "type": "error", "message": "not an Xbox image", "refused": true }).to_string(),
        1,
    );
    assert_eq!(
        xbox_image_info("x.exe", "Game.iso", Some(refusing), Some(&on_refused), None).await,
        Some(XboxImageAnswer::Rejected(XboxImageRejected {
            rejected: "not an Xbox image".to_string()
        }))
    );
    assert!(refused.told().is_empty());
    // Cancelled (exit 3) is not a failure of the image.
    let cancelled = Told::default();
    let on_cancelled = |message: &str| cancelled.0.lock().push(message.to_string());
    let cancelling = failing(
        json!({ "type": "error", "message": "cancelled" }).to_string(),
        3,
    );
    assert_eq!(
        xbox_image_info(
            "x.exe",
            "Game.iso",
            Some(cancelling),
            Some(&on_cancelled),
            None
        )
        .await,
        None
    );
    assert!(cancelled.told().is_empty());
    let info = helper_xbox_info("x.exe", Some(failing(io_line(), 1)), None);
    assert!(failed_of(info("Game.iso").await).starts_with("IOException: "));
    let info = helper_xbox_info("x.exe", Some(plain_run(|_| Ok(3))), None);
    assert_eq!(info("Game.iso").await.unwrap(), None);
}

#[tokio::test]
async fn xbox_image_info_a_helper_that_does_not_finish_in_time_is_killed_and_is_a_failure_a_retry_not_a_refusal(
) {
    let tmp = temp();
    let killed = Arc::new(AtomicUsize::new(0));
    let failed = Told::default();
    let on_failed = |message: &str| failed.0.lock().push(message.to_string());
    assert_eq!(
        xbox_image_info(
            "x.exe",
            "Game.iso",
            Some(stuck(killed.clone())),
            Some(&on_failed),
            Some(50)
        )
        .await,
        None
    );
    assert_eq!(killed.load(Ordering::SeqCst), 1);
    assert_eq!(
        failed.told(),
        vec!["the Xbox helper did not answer in time"]
    );
    let info = helper_xbox_info("x.exe", Some(stuck(killed.clone())), Some(50));
    assert_eq!(
        failed_of(info("Game.iso").await),
        "the Xbox helper did not answer in time"
    );
    // Not trimmed blind (the trim would run the same helper on the same image): looked at again later.
    let path = put(&join(tmp.path(), &["xbox", "Stuck.iso"]), "x");
    let info = helper_xbox_info("x.exe", Some(stuck(killed.clone())), Some(50));
    assert_eq!(
        plan_trim(&rom("xbox", &path), look(&info)).await,
        Some(TrimPlanResult::Retry {
            retry: "Stuck.iso: the Xbox helper did not answer in time".to_string()
        })
    );
    assert_eq!(killed.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn plan_trim_a_failure_is_a_retry_not_a_skip() {
    let tmp = temp();
    let path = put(&join(tmp.path(), &["xbox", "Locked.iso"]), "x");
    let info = helper_xbox_info("x.exe", Some(failing(io_line(), 1)), None);
    match plan_trim(&rom("xbox", &path), look(&info)).await {
        Some(TrimPlanResult::Retry { retry }) => {
            assert!(retry.starts_with("Locked.iso: IOException: "), "{retry}")
        }
        other => panic!("expected a retry, got {other:?}"),
    }
}

#[tokio::test]
async fn trim_games_requeues_the_game_after_a_failure_never_remembers_it_and_converts_once_the_helper_answers(
) {
    let tmp = temp();
    let path = put(&join(tmp.path(), &["xbox360", "Busy.iso"]), "x");
    let game = rom("xbox360", &path);
    let (xbox_info, calls) = counted_info(|n| {
        Some(if n == 1 {
            XboxInfoAnswer::Failed(XboxImageFailed {
                failed: "IOException: the file is in use".to_string(),
            })
        } else {
            image_info("redump", false, "xbox360", Some(2))
        })
    });
    let h = trim_harness(vec![game.clone()], |deps, _| {
        deps.xbox_info = Some(xbox_info.clone());
    });
    h.service.add(&[game.id.clone()]);
    h.service.idle().await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        h.started(),
        vec![request("xbox360", "x360-iso-xiso", &path)]
    );
}

#[tokio::test]
async fn a_failure_that_does_not_pass_skipped_after_a_few_looks_never_sent_to_convert() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    // The test's runtime runs on this thread alone, so the service's lines come here.
    let _capture = tracing::subscriber::set_default(LogLines(lines.clone()));
    let tmp = temp();
    let path = put(&join(tmp.path(), &["xbox", "Stuck.iso"]), "x");
    let game = rom("xbox", &path);
    let (xbox_info, calls) = counted_info(|_| {
        Some(XboxInfoAnswer::Failed(XboxImageFailed {
            failed: "IOException: disk error".to_string(),
        }))
    });
    let h = trim_harness(vec![game.clone()], |deps, _| {
        deps.xbox_info = Some(xbox_info.clone());
        deps.log = create_logger("trim");
    });
    h.service.add(&[game.id.clone()]);
    h.service.idle().await;
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(h.started(), vec![]);
    assert!(lines
        .lock()
        .iter()
        .any(|line| line
            == "Trim Games: Stuck.iso left as it is: Stuck.iso: IOException: disk error"));
}

// --- the real Xbox helper: refusals are marked, I/O errors are not ---

#[tokio::test]
async fn real_helper_a_junk_file_is_refused_refused_true_a_file_locked_by_another_process_is_not() {
    let Some(exe) = real_helper() else {
        return;
    };
    let tmp = temp();
    let dir = tmp.path();
    let junk = put(&join(dir, &["Junk.iso"]), vec![0x5au8; 3 * 1024 * 1024]);
    let refused = helper(&exe, &["info", &junk], |_| {}).await;
    assert_eq!(refused.code, 1);
    assert!(matches!(
        refused.lines.last(),
        Some(HelperLine::Error {
            refused: Some(true),
            ..
        })
    ));

    let locked = put(&join(dir, &["Locked.iso"]), vec![0x5au8; 3 * 1024 * 1024]);
    // An exclusive open (share mode 0): the helper cannot open the file at all.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();
        let failed = helper(&exe, &["info", &locked], |_| {}).await;
        assert_eq!(failed.code, 1);
        assert!(matches!(
            failed.lines.last(),
            Some(HelperLine::Error { refused: None, .. })
        ));
        let told = Told::default();
        let on_failed = |message: &str| told.0.lock().push(message.to_string());
        assert_eq!(
            xbox_image_info(&exe, &locked, None, Some(&on_failed), None).await,
            None
        );
        assert_eq!(told.told().len(), 1);
        let info = helper_xbox_info(&exe, None, None);
        assert!(!failed_of(info(&locked).await).is_empty());
        drop(handle);
    }
    #[cfg(not(windows))]
    let _ = locked;
}
