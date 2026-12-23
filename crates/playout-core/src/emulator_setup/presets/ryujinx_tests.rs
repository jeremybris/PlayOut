use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use serde_json::{json, Map, Value};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::ryujinx::{
    add_autoload_dir, apply_presets, gamepad_entry, generate_ryujinx_config, guid_bytes,
    is_default_input, js_stringify_pretty, merge_controllers, refresh_ryujinx_controllers,
    ryujinx_pad_id, ryujinx_pad_ids, ryujinx_updates_dir, GenerateRyujinxConfigOptions,
    InputConfigEntry, RefreshRyujinxControllersOptions, RyujinxPad, READ_FAULT_FOR_TESTS,
};
use super::sdl_pads::{parse_sdl_pads, sdl_pads_script, SdlPad, RYUJINX_SDL_HINTS};
use super::types::{HiddenProcess, PresetContext, PresetDeferredError, StartHidden};
use crate::emulator_setup::types::{Runner, RunnerResult};
use crate::logger::Logger;
use crate::util::fs::io_error_from_code;

struct T {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    e: PathBuf,
}

fn setup() -> T {
    let tmp = tempfile::Builder::new()
        .prefix("playout-ryujinx-")
        .tempdir()
        .unwrap();
    let dir = tmp.path().to_path_buf();
    let e = dir.join("Ryujinx");
    std::fs::create_dir_all(e.join("portable")).unwrap();
    T { _tmp: tmp, dir, e }
}

/// An Xbox Series pad over USB: GUID 03 00 ... 5e 04 00 00 12 0b 00 00 ... in SDL memory order.
const XBOX_GUID: &str = "030000005e040000120b000000000000";
const XBOX_ID: &str = "0-00000003-045e-0000-120b-000000000000";
const DS4_GUID: &str = "030000004c050000cc09000000006800";
const DS4_ID: &str = "0-00000003-054c-0000-cc09-000000006800";

fn keyboard() -> InputConfigEntry {
    json!({
        "left_joycon_stick": { "stick_up": "W" },
        "version": 1,
        "backend": "WindowKeyboard",
        "id": "0",
        "name": "Keyboard",
        "controller_type": "ProController",
        "player_index": "Player1"
    })
}

/// A trimmed default Config.json (the real one has ~90 keys; order and unknown keys must survive). `extra`
/// overrides or adds keys, as `{ ...defaults, ...extra }` does.
fn default_config(extra: Value) -> Value {
    let mut config = json!({
        "version": 70,
        "enable_file_log": true,
        "res_scale_custom": 1,
        "start_fullscreen": false,
        "show_console": true,
        "hotkeys": { "toggle_vsync_mode": "F1" },
        "input_config": [keyboard()],
        "graphics_backend": "Vulkan",
        "dirty_hacks": [],
        "autoload_dirs": []
    });
    if let (Some(config), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            config.insert(key.clone(), value.clone());
        }
    }
    config
}

fn plain_config() -> Value {
    default_config(json!({}))
}

/// `JSON.stringify(value, null, 2)`.
fn pretty(value: &Value) -> String {
    js_stringify_pretty(value)
}

fn pad(guid: &str, name: &str) -> SdlPad {
    SdlPad {
        guid: guid.to_string(),
        name: name.to_string(),
    }
}

fn ryu_pad(id: &str, name: &str) -> RyujinxPad {
    RyujinxPad {
        id: id.to_string(),
        name: name.to_string(),
    }
}

impl T {
    fn config_file(&self) -> PathBuf {
        self.e.join("portable").join("Config.json")
    }

    fn state_file(&self) -> PathBuf {
        self.e.join("portable").join("playout-controllers.json")
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.join("Emulation")
    }

    fn sdl2(&self) {
        std::fs::write(self.e.join("SDL2.dll"), "MZ").unwrap();
    }

    fn write_config(&self, value: &Value) {
        std::fs::write(self.config_file(), pretty(value)).unwrap();
    }

    fn read_config_text(&self) -> String {
        std::fs::read_to_string(self.config_file()).unwrap()
    }

    fn ctx(&self, run: &Run, first_time: bool, start_hidden: Option<StartHidden>) -> PresetContext {
        PresetContext {
            emu_dir: self.e.clone(),
            data_dir: self.data_dir(),
            run: run.runner.clone(),
            log: Logger::silent(),
            first_time,
            previous_version: if first_time { None } else { Some(3) },
            start_hidden: start_hidden.unwrap_or_else(|| {
                Arc::new(|_file, _args, _options| -> Box<dyn HiddenProcess> {
                    panic!("never started")
                })
            }),
        }
    }

    fn refresh(&self, run: &Run) -> RefreshRyujinxControllersOptions {
        RefreshRyujinxControllersOptions {
            emu_dir: self.e.clone(),
            run: run.runner.clone(),
            log: Logger::silent(),
            signal: None,
            data_dir: None,
        }
    }
}

fn read_json(p: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

/// A runner and the programs it was asked to run.
struct Run {
    runner: Runner,
    files: Arc<Mutex<Vec<String>>>,
}

impl Run {
    fn called(&self) -> usize {
        self.files.lock().unwrap().len()
    }

    fn detected(&self) -> bool {
        self.files
            .lock()
            .unwrap()
            .iter()
            .any(|f| f == "powershell.exe")
    }
}

type Running = Arc<dyn Fn() -> bool + Send + Sync>;
type OnDetect = Arc<dyn Fn() + Send + Sync>;

/// A runner: tasklist says whether Ryujinx runs (a function: asked on each call); PowerShell prints the pads (and
/// calls on_detect first).
fn runner_with(pads: Option<Vec<SdlPad>>, running: Running, on_detect: Option<OnDetect>) -> Run {
    let files: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = files.clone();
    let runner: Runner = Arc::new(move |file, _args, _options| {
        seen.lock().unwrap().push(file.to_string());
        let result = |code: i32, stdout: String, stderr: &str| RunnerResult {
            code: Some(code),
            stdout,
            stderr: stderr.to_string(),
        };
        let answer = if file == "tasklist" {
            if running() {
                result(
                    0,
                    "\"Ryujinx.exe\",\"4242\",\"Console\",\"1\",\"300,000 K\"\r\n".to_string(),
                    "",
                )
            } else {
                result(
                    0,
                    "INFO: No tasks are running which match the specified criteria.\r\n"
                        .to_string(),
                    "",
                )
            }
        } else if file == "powershell.exe" {
            if let Some(on_detect) = &on_detect {
                on_detect();
            }
            match &pads {
                Some(pads) => result(0, json!({ "pads": pads }).to_string() + "\r\n", ""),
                None => result(1, String::new(), "Unable to load DLL"),
            }
        } else {
            result(1, String::new(), "unexpected")
        };
        async move { Ok(answer) }.boxed()
    });
    Run { runner, files }
}

fn runner(pads: Option<Vec<SdlPad>>) -> Run {
    runner_with(pads, Arc::new(|| false), None)
}

fn runner_running(pads: Option<Vec<SdlPad>>, running: bool) -> Run {
    runner_with(pads, Arc::new(move || running), None)
}

/// A hidden process that runs until stopped.
struct FakeProcess {
    exit: watch::Sender<bool>,
    stopped: Arc<AtomicBool>,
}

#[async_trait]
impl HiddenProcess for FakeProcess {
    async fn exited(&self) -> Option<i32> {
        let mut rx = self.exit.subscribe();
        let _ = rx.wait_for(|done| *done).await;
        None
    }

    async fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.exit.send_replace(true);
    }
}

/// A hidden process that already ended with exit code 1.
struct ExitedProcess;

#[async_trait]
impl HiddenProcess for ExitedProcess {
    async fn exited(&self) -> Option<i32> {
        Some(1)
    }

    async fn stop(&self) {}
}

/// One call of start_hidden: file, args, cwd.
type StartCall = (PathBuf, Vec<String>, PathBuf);

struct FakeRyujinx {
    start_hidden: StartHidden,
    calls: Arc<Mutex<Vec<StartCall>>>,
    /// Whether the (last) started process was stopped.
    stopped: Arc<AtomicBool>,
}

/// A fake Ryujinx that writes `content` (in two steps, like a streamed write) and runs until stopped.
fn fake_ryujinx(t: &T, content: Option<String>) -> FakeRyujinx {
    let calls: Arc<Mutex<Vec<StartCall>>> = Arc::new(Mutex::new(Vec::new()));
    let stopped = Arc::new(AtomicBool::new(false));
    let (seen, stop_flag, config_file) = (calls.clone(), stopped.clone(), t.config_file());
    let start_hidden: StartHidden = Arc::new(move |file, args, options| {
        seen.lock()
            .unwrap()
            .push((file.to_path_buf(), args.to_vec(), options.cwd.clone()));
        if let Some(content) = content.clone() {
            let config_file = config_file.clone();
            tokio::spawn(async move {
                let head: String = content.chars().take(20).collect();
                let _ = tokio::fs::write(&config_file, head).await;
                tokio::time::sleep(Duration::from_millis(30)).await;
                let _ = tokio::fs::write(&config_file, content).await;
            });
        }
        let (exit, _) = watch::channel(false);
        Box::new(FakeProcess {
            exit,
            stopped: stop_flag.clone(),
        })
    });
    FakeRyujinx {
        start_hidden,
        calls,
        stopped,
    }
}

fn is_deferred(result: &anyhow::Result<()>) -> bool {
    result
        .as_ref()
        .err()
        .is_some_and(|err| err.downcast_ref::<PresetDeferredError>().is_some())
}

static NULL: Value = Value::Null;

fn field<'a>(entry: &'a Value, key: &str) -> &'a Value {
    entry.get(key).unwrap_or(&NULL)
}

fn ids_and_players(input: &[Value]) -> Vec<(String, String)> {
    input
        .iter()
        .map(|e| {
            (
                field(e, "id").as_str().unwrap_or_default().to_string(),
                field(e, "player_index")
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

// ryujinx controller ids

#[test]
fn formats_sdl_guid_bytes_like_system_guid_with_the_first_four_hex_digits_zeroed() {
    assert_eq!(ryujinx_pad_id(&guid_bytes(XBOX_GUID), 0), XBOX_ID);
    let bytes: Vec<u8> = (0..16u8).map(|i| i * 16 + i).collect();
    // b1 b0 - b5 b4 - b7 b6 - b8 b9 - b10..b15
    assert_eq!(
        ryujinx_pad_id(&bytes, 2),
        "2-00001100-5544-7766-8899-aabbccddeeff"
    );
}

#[test]
fn numbers_identical_pads_in_sdl_order_and_skips_empty_guids() {
    assert_eq!(
        ryujinx_pad_ids(&[
            pad(XBOX_GUID, "Xbox Series X Controller"),
            pad(&"0".repeat(32), "Broken"),
            pad(DS4_GUID, "PS4 Controller"),
            pad(XBOX_GUID, "Xbox Series X Controller"),
        ]),
        vec![
            ryu_pad(XBOX_ID, "Xbox Series X Controller"),
            ryu_pad(DS4_ID, "PS4 Controller"),
            ryu_pad(
                "1-00000003-045e-0000-120b-000000000000",
                "Xbox Series X Controller"
            ),
        ]
    );
}

// ryujinx SDL detection script

#[test]
fn loads_the_dll_by_absolute_path_sets_the_ryujinx_hints_and_prints_json() {
    let script = sdl_pads_script("C:\\Emu's\\Ryujinx\\SDL2.dll", &RYUJINX_SDL_HINTS);
    assert!(script.contains(
        "[DllImport(@\"C:\\Emu's\\Ryujinx\\SDL2.dll\", CallingConvention = CallingConvention.Cdecl)]"
    ));
    assert!(script.contains("Add-Type -TypeDefinition @'"));
    for (k, v) in RYUJINX_SDL_HINTS {
        assert!(script.contains(&format!("SDL_SetHint('{k}', '{v}')")));
    }
    assert!(script.contains("SDL_Init(0x6200)"));
    assert!(script.contains("SDL_IsGameController($i)"));
    assert!(script.contains("SDL_JoystickGetDeviceGUID($i)"));
    assert!(script.contains("SDL_Quit()"));
    assert!(script.contains("ConvertTo-Json"));
    // The here-string terminator must start its own line.
    assert!(script.split('\n').any(|line| line == "'@"));
}

#[test]
fn parses_the_output_and_drops_malformed_pads() {
    assert_eq!(
        parse_sdl_pads(&format!(
            "\u{feff}{{\"pads\":[{{\"guid\":\"{}\",\"name\":\"X\"}},{{\"guid\":\"zz\"}}]}}",
            XBOX_GUID.to_uppercase()
        )),
        Some(vec![pad(XBOX_GUID, "X")])
    );
    assert_eq!(parse_sdl_pads("{\"pads\":[]}"), Some(vec![]));
    assert_eq!(parse_sdl_pads("garbage"), None);
}

// ryujinx controller merge

fn pad1() -> RyujinxPad {
    ryu_pad(XBOX_ID, "Xbox Series X Controller")
}

fn pad2() -> RyujinxPad {
    ryu_pad(DS4_ID, "PS4 Controller")
}

#[test]
fn replaces_only_the_untouched_default_keyboard_one_entry_per_pad() {
    assert!(is_default_input(&json!([keyboard()])));
    let r = merge_controllers(&[keyboard()], &[pad1(), pad2()], &[]).unwrap();
    assert_eq!(
        r.input,
        vec![
            gamepad_entry(XBOX_ID, "Xbox Series X Controller (0)", "Player1"),
            gamepad_entry(DS4_ID, "PS4 Controller (0)", "Player2"),
        ]
    );
    assert_eq!(r.owned, vec![XBOX_ID.to_string(), DS4_ID.to_string()]);
    let right = field(&r.input[0], "right_joycon");
    assert_eq!(field(right, "button_a"), "B");
    assert_eq!(field(right, "button_b"), "A");
    assert_eq!(field(right, "button_x"), "Y");
    assert_eq!(field(right, "button_y"), "X");
    assert_eq!(field(&r.input[0], "backend"), "GamepadSDL2");
}

#[test]
fn caps_at_four_players_and_uses_the_nintendo_face_layout_for_nintendo_pads() {
    let pads: Vec<RyujinxPad> = (0..6)
        .map(|i| ryu_pad(&format!("{i}-0000x"), "Nintendo Switch Pro Controller"))
        .collect();
    let r = merge_controllers(&[keyboard()], &pads, &[]).unwrap();
    let players: Vec<&str> = r
        .input
        .iter()
        .map(|e| field(e, "player_index").as_str().unwrap())
        .collect();
    assert_eq!(players, ["Player1", "Player2", "Player3", "Player4"]);
    let names: Vec<&str> = r
        .input
        .iter()
        .map(|e| field(e, "name").as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "Nintendo Switch Pro Controller (0)",
            "Nintendo Switch Pro Controller (1)",
            "Nintendo Switch Pro Controller (2)",
            "Nintendo Switch Pro Controller (3)"
        ]
    );
    let right = field(&r.input[0], "right_joycon");
    assert_eq!(field(right, "button_a"), "A");
    assert_eq!(field(right, "button_b"), "B");
    assert_eq!(field(right, "button_x"), "X");
    assert_eq!(field(right, "button_y"), "Y");
}

#[test]
fn never_touches_a_configuration_the_user_changed() {
    let mut user = keyboard();
    user["name"] = json!("Keyboard");
    user["player_index"] = json!("Player2");
    assert_eq!(merge_controllers(&[user], &[pad1()], &[]), None);
    assert_eq!(
        merge_controllers(
            &[keyboard(), gamepad_entry("x", "Mine (0)", "Player2")],
            &[pad1()],
            &[]
        ),
        None
    );
}

#[test]
fn leaves_everything_when_no_pad_is_detected() {
    assert_eq!(merge_controllers(&[keyboard()], &[], &[]), None);
}

#[test]
fn updates_only_owned_entries_keeps_the_user_entries_and_their_slots() {
    let user_entry = gamepad_entry("user-pad", "Mine (0)", "Player1");
    let mut owned = gamepad_entry(XBOX_ID, "Xbox (0)", "Player2");
    owned["deadzone_left"] = json!(0.2);
    let input = [user_entry.clone(), owned.clone()];
    let owned_ids = [XBOX_ID.to_string()];
    // Same pad still connected: nothing to do.
    assert_eq!(merge_controllers(&input, &[pad1()], &owned_ids), None);
    // A new pad arrived first in SDL order: it takes the first free slot, the known one keeps its tweaks.
    let r = merge_controllers(&input, &[pad2(), pad1()], &owned_ids).unwrap();
    assert_eq!(r.input[0], user_entry);
    assert_eq!(field(&r.input[1], "id"), DS4_ID);
    assert_eq!(field(&r.input[1], "player_index"), "Player2");
    assert_eq!(field(&r.input[2], "id"), XBOX_ID);
    assert_eq!(field(&r.input[2], "player_index"), "Player3");
    assert_eq!(field(&r.input[2], "deadzone_left"), &json!(0.2));
    assert_eq!(r.owned, vec![DS4_ID.to_string(), XBOX_ID.to_string()]);
    // The owned pad was replaced by another one: the new pad takes player 2, the old entry stays for hot-plug.
    let swapped = merge_controllers(&input, &[pad2()], &owned_ids).unwrap();
    assert_eq!(
        ids_and_players(&swapped.input),
        pairs(&[
            ("user-pad", "Player1"),
            (DS4_ID, "Player2"),
            (XBOX_ID, "Player3")
        ])
    );
}

// ryujinx presets

#[tokio::test]
async fn generates_config_json_with_ryujinx_itself_then_sets_fullscreen_and_the_detected_pads() {
    let t = setup();
    std::fs::remove_dir_all(t.e.join("portable")).unwrap();
    t.sdl2();
    let fake = fake_ryujinx(&t, Some(pretty(&plain_config())));
    let run = runner(Some(vec![pad(XBOX_GUID, "Xbox Series X Controller")]));
    apply_presets(&t.ctx(&run, true, Some(fake.start_hidden.clone())))
        .await
        .unwrap();

    assert_eq!(
        *fake.calls.lock().unwrap(),
        vec![(t.e.join("Ryujinx.exe"), Vec::<String>::new(), t.e.clone())]
    );
    assert!(fake.stopped.load(Ordering::SeqCst));
    let cfg = read_json(&t.config_file());
    let keys = |v: &Value| -> Vec<String> { v.as_object().unwrap().keys().cloned().collect() };
    assert_eq!(keys(&cfg), keys(&plain_config()));
    assert_eq!(cfg["start_fullscreen"], json!(true));
    assert_eq!(
        cfg["input_config"],
        json!([gamepad_entry(
            XBOX_ID,
            "Xbox Series X Controller (0)",
            "Player1"
        )])
    );
    assert_eq!(read_json(&t.state_file()), json!({ "ids": [XBOX_ID] }));
    assert!(!t.e.join("Config.json").exists());
}

#[tokio::test]
async fn merges_into_an_existing_file_keeps_its_line_endings_and_is_idempotent() {
    let t = setup();
    t.sdl2();
    let original = pretty(&plain_config()).replace('\n', "\r\n");
    std::fs::write(t.config_file(), format!("\u{feff}{original}")).unwrap();
    let run = runner(Some(vec![pad(XBOX_GUID, "Xbox Series X Controller")]));
    apply_presets(&t.ctx(&run, true, None)).await.unwrap();
    let once = t.read_config_text();
    assert!(!once.starts_with('\u{feff}'));
    assert!(once.contains("\r\n  \"start_fullscreen\": true,\r\n"));
    apply_presets(&t.ctx(&run, false, None)).await.unwrap();
    assert_eq!(t.read_config_text(), once);
}

#[tokio::test]
async fn does_not_turn_fullscreen_back_on_after_the_first_time() {
    let t = setup();
    t.write_config(&plain_config());
    apply_presets(&t.ctx(&runner(Some(vec![])), false, None))
        .await
        .unwrap();
    assert_eq!(
        read_json(&t.config_file())["start_fullscreen"],
        json!(false)
    );
}

#[tokio::test]
async fn keeps_the_keyboard_and_the_file_when_sdl2_dll_is_missing_detection_fails_or_no_pad_is_found(
) {
    let t = setup();
    let original = pretty(&default_config(json!({
        "start_fullscreen": true,
        "autoload_dirs": [ryujinx_updates_dir(t.data_dir()).to_string_lossy()]
    })));
    std::fs::write(t.config_file(), &original).unwrap();
    let run = runner(Some(vec![pad(XBOX_GUID, "X")]));
    apply_presets(&t.ctx(&run, false, None)).await.unwrap();
    assert_eq!(t.read_config_text(), original);
    assert!(!run.detected());

    t.sdl2();
    apply_presets(&t.ctx(&runner(None), false, None))
        .await
        .unwrap();
    apply_presets(&t.ctx(&runner(Some(vec![])), false, None))
        .await
        .unwrap();
    assert_eq!(t.read_config_text(), original);
    assert_eq!(read_json(&t.state_file()), json!({ "ids": [] }));
}

#[tokio::test]
async fn defers_no_write_while_ryujinx_is_running_or_when_it_was_started_during_the_presets() {
    let t = setup();
    t.write_config(&plain_config());
    let before = t.read_config_text();
    let running = runner_running(Some(vec![]), true);
    assert!(is_deferred(
        &apply_presets(&t.ctx(&running, true, None)).await
    ));
    assert_eq!(t.read_config_text(), before);

    t.sdl2();
    let started = Arc::new(AtomicBool::new(false));
    let (asked, set) = (started.clone(), started.clone());
    let run = runner_with(
        Some(vec![pad(XBOX_GUID, "X")]),
        Arc::new(move || asked.load(Ordering::SeqCst)),
        Some(Arc::new(move || set.store(true, Ordering::SeqCst))),
    );
    assert!(is_deferred(&apply_presets(&t.ctx(&run, true, None)).await));
    assert_eq!(t.read_config_text(), before);
    assert!(!t.state_file().exists());
}

#[tokio::test]
async fn throws_so_it_is_retried_when_config_json_cannot_be_generated_or_read() {
    let t = setup();
    std::fs::remove_dir_all(t.e.join("portable")).unwrap();
    let exits: StartHidden =
        Arc::new(|_file, _args, _options| -> Box<dyn HiddenProcess> { Box::new(ExitedProcess) });
    let failed = apply_presets(&t.ctx(&runner(Some(vec![])), true, Some(exits))).await;
    let err = failed.unwrap_err();
    assert!(err
        .to_string()
        .contains("Ryujinx did not write its default Config.json"));
    assert!(err.downcast_ref::<PresetDeferredError>().is_none());

    std::fs::write(t.config_file(), "{ broken").unwrap();
    let err = apply_presets(&t.ctx(&runner(Some(vec![])), true, None))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("cannot be read"));
    assert_eq!(t.read_config_text(), "{ broken");
}

#[tokio::test]
async fn accepts_a_newer_config_json_version_but_leaves_its_controllers_alone() {
    let t = setup();
    std::fs::remove_dir_all(t.e.join("portable")).unwrap();
    t.sdl2();
    let newer = default_config(json!({ "version": 71 }));
    let fake = fake_ryujinx(&t, Some(pretty(&newer)));
    let run = runner(Some(vec![pad(XBOX_GUID, "Xbox")]));
    apply_presets(&t.ctx(&run, true, Some(fake.start_hidden.clone())))
        .await
        .unwrap();
    let cfg = read_json(&t.config_file());
    assert_eq!(cfg["version"], json!(71));
    assert_eq!(cfg["start_fullscreen"], json!(true));
    assert_eq!(cfg["input_config"], json!([keyboard()]));
    assert!(!run.detected());

    // A newer format without start_fullscreen does not get the key added.
    let mut no_key = newer.clone();
    no_key
        .as_object_mut()
        .unwrap()
        .shift_remove("start_fullscreen");
    t.write_config(&no_key);
    apply_presets(&t.ctx(&run, true, None)).await.unwrap();
    assert!(read_json(&t.config_file())
        .get("start_fullscreen")
        .is_none());
}

/// Takes the read fault away when the test ends.
struct FaultGuard;

impl Drop for FaultGuard {
    fn drop(&mut self) {
        *READ_FAULT_FOR_TESTS.lock() = None;
    }
}

#[tokio::test]
async fn keeps_polling_while_ryujinx_holds_config_json_locked_ebusy() {
    let t = setup();
    // The fault only answers for this test's own Config.json, so tests running at the same time read normally.
    let busy = Arc::new(AtomicI32::new(3));
    let (left, config_file) = (busy.clone(), t.config_file());
    *READ_FAULT_FOR_TESTS.lock() = Some(Arc::new(move |path: &Path| {
        (path == config_file && left.fetch_sub(1, Ordering::SeqCst) > 0)
            .then(|| io_error_from_code("EBUSY"))
    }));
    let _guard = FaultGuard;
    let fake = fake_ryujinx(&t, Some(pretty(&plain_config())));
    let ok = generate_ryujinx_config(
        &t.ctx(&runner(Some(vec![])), true, Some(fake.start_hidden.clone())),
        t.config_file(),
        GenerateRyujinxConfigOptions {
            timeout_ms: Some(5000),
            interval_ms: Some(10),
        },
    )
    .await
    .unwrap();
    assert!(ok);
    assert!(busy.load(Ordering::SeqCst) < 0);
}

#[tokio::test]
async fn stops_a_ryujinx_that_never_writes_the_file_and_leaves_nothing_behind() {
    let t = setup();
    let fake = fake_ryujinx(&t, None);
    let ok = generate_ryujinx_config(
        &t.ctx(&runner(Some(vec![])), true, Some(fake.start_hidden.clone())),
        t.config_file(),
        GenerateRyujinxConfigOptions {
            timeout_ms: Some(100),
            interval_ms: Some(10),
        },
    )
    .await
    .unwrap();
    assert!(!ok);
    assert!(fake.stopped.load(Ordering::SeqCst));
    assert!(!t.config_file().exists());
}

// Ryujinx's updates and DLC folder

#[tokio::test]
async fn adds_updates_and_dlc_switch_to_autoload_dirs_keeping_the_user_folders_once() {
    let t = setup();
    let updates = ryujinx_updates_dir(t.data_dir());
    assert_eq!(
        updates,
        t.dir
            .join("Emulation")
            .join("Updates and DLC")
            .join("Switch")
    );
    t.write_config(&default_config(json!({ "autoload_dirs": ["D:/Mine"] })));
    apply_presets(&t.ctx(&runner(Some(vec![])), false, None))
        .await
        .unwrap();
    assert_eq!(
        read_json(&t.config_file())["autoload_dirs"],
        json!(["D:/Mine", updates.to_string_lossy()])
    );
    assert!(updates.is_dir());
    let once = t.read_config_text();
    apply_presets(&t.ctx(&runner(Some(vec![])), false, None))
        .await
        .unwrap();
    assert_eq!(t.read_config_text(), once);
}

#[tokio::test]
async fn adds_it_before_a_launch_of_an_older_setup_without_touching_the_controllers() {
    let t = setup();
    t.write_config(&plain_config());
    std::fs::write(t.state_file(), json!({ "ids": [] }).to_string()).unwrap();
    refresh_ryujinx_controllers(RefreshRyujinxControllersOptions {
        data_dir: Some(t.data_dir()),
        ..t.refresh(&runner(Some(vec![])))
    })
    .await
    .unwrap();
    let cfg = read_json(&t.config_file());
    assert_eq!(
        cfg["autoload_dirs"],
        json!([ryujinx_updates_dir(t.data_dir()).to_string_lossy()])
    );
    assert_eq!(cfg["input_config"], json!([keyboard()]));
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

#[test]
fn adds_the_key_only_to_the_config_json_format_it_knows() {
    let mut older = object(json!({ "version": 60 }));
    assert!(!add_autoload_dir(&mut older, "C:/U"));
    assert_eq!(older, object(json!({ "version": 60 })));
    let mut known = object(json!({ "version": 70 }));
    assert!(add_autoload_dir(&mut known, "C:/U"));
    assert_eq!(known["autoload_dirs"], json!(["C:/U"]));
    assert!(!add_autoload_dir(
        &mut object(json!({ "version": 71, "autoload_dirs": ["c:/u"] })),
        "C:/U"
    ));
}

// refreshRyujinxControllers

#[tokio::test]
async fn does_nothing_when_the_presets_never_ran() {
    let t = setup();
    t.sdl2();
    t.write_config(&plain_config());
    let run = runner(Some(vec![pad(XBOX_GUID, "X")]));
    refresh_ryujinx_controllers(t.refresh(&run)).await.unwrap();
    assert_eq!(run.called(), 0);
}

#[tokio::test]
async fn sets_up_a_pad_connected_after_setup_then_follows_a_changed_pad_in_its_own_entries_only() {
    let t = setup();
    t.sdl2();
    t.write_config(&plain_config());
    apply_presets(&t.ctx(&runner(Some(vec![])), true, None))
        .await
        .unwrap();
    assert_eq!(
        read_json(&t.config_file())["input_config"],
        json!([keyboard()])
    );

    refresh_ryujinx_controllers(t.refresh(&runner(Some(vec![pad(XBOX_GUID, "Xbox")]))))
        .await
        .unwrap();
    assert_eq!(
        read_json(&t.config_file())["input_config"],
        json!([gamepad_entry(XBOX_ID, "Xbox (0)", "Player1")])
    );

    refresh_ryujinx_controllers(t.refresh(&runner(Some(vec![pad(DS4_GUID, "PS4 Controller")]))))
        .await
        .unwrap();
    let cfg = read_json(&t.config_file());
    assert_eq!(
        ids_and_players(cfg["input_config"].as_array().unwrap()),
        pairs(&[(DS4_ID, "Player1"), (XBOX_ID, "Player2")])
    );
    assert_eq!(
        read_json(&t.state_file()),
        json!({ "ids": [DS4_ID, XBOX_ID] })
    );
}

#[tokio::test]
async fn leaves_the_users_own_entries_and_does_nothing_while_ryujinx_runs() {
    let t = setup();
    t.sdl2();
    let user_input = json!([gamepad_entry("user", "Mine (0)", "Player1")]);
    t.write_config(&default_config(json!({ "input_config": user_input })));
    std::fs::write(t.state_file(), json!({ "ids": [] }).to_string()).unwrap();
    let before = t.read_config_text();
    refresh_ryujinx_controllers(t.refresh(&runner(Some(vec![pad(XBOX_GUID, "X")]))))
        .await
        .unwrap();
    assert_eq!(t.read_config_text(), before);

    t.write_config(&plain_config());
    let run = runner_running(Some(vec![pad(XBOX_GUID, "X")]), true);
    refresh_ryujinx_controllers(t.refresh(&run)).await.unwrap();
    assert_eq!(
        read_json(&t.config_file())["input_config"],
        json!([keyboard()])
    );
    assert!(!run.detected());
}

#[tokio::test]
async fn writes_nothing_once_the_launch_stopped_waiting_aborted_or_ryujinx_was_started_meanwhile() {
    let t = setup();
    t.sdl2();
    t.write_config(&plain_config());
    std::fs::write(t.state_file(), json!({ "ids": [] }).to_string()).unwrap();
    let before = t.read_config_text();

    let abort = CancellationToken::new();
    let cancel = abort.clone();
    let detections = Arc::new(AtomicUsize::new(0));
    let counted = detections.clone();
    let run = runner_with(
        Some(vec![pad(XBOX_GUID, "X")]),
        Arc::new(|| false),
        Some(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            cancel.cancel();
        })),
    );
    refresh_ryujinx_controllers(RefreshRyujinxControllersOptions {
        signal: Some(abort.clone()),
        ..t.refresh(&run)
    })
    .await
    .unwrap();
    // The pads were detected (so there was something to write), and nothing was written.
    assert_eq!(detections.load(Ordering::SeqCst), 1);
    assert_eq!(t.read_config_text(), before);

    let started = Arc::new(AtomicBool::new(false));
    let (asked, set) = (started.clone(), started.clone());
    let run = runner_with(
        Some(vec![pad(XBOX_GUID, "X")]),
        Arc::new(move || asked.load(Ordering::SeqCst)),
        Some(Arc::new(move || set.store(true, Ordering::SeqCst))),
    );
    refresh_ryujinx_controllers(t.refresh(&run)).await.unwrap();
    assert_eq!(t.read_config_text(), before);
    assert_eq!(read_json(&t.state_file()), json!({ "ids": [] }));
}
