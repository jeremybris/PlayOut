use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use playout_shared::overlay::{PowerProfileConfig, WindowsPowerMode};
use regex::Regex;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::asus::{AsusModeDevice, AsusProbe};
use super::native::{CpuInfo, NativeRead, OverlayApi, OverlaySource, OverlayValues, PerfNative};
use super::powercfg::CpuPowerValues;
use super::profiles::{
    create_profile_applier, parse_before, pending_overlay_message, unread_message, BeforeAsus,
    BeforeState, OverlayTouched, PowerSource, ProfileApplier, ProfileDeps,
};
use crate::logger::Logger;
use crate::system::power::{CommandResult, CommandRunner};

/// Windows' overlay GUIDs.
const NONE: &str = "00000000-0000-0000-0000-000000000000"; // Balanced
const MIN: &str = "961cc777-2547-4f9d-8174-7d86181b8a7a"; // Best power efficiency
const MAX: &str = "ded574b5-45a0-4f42-8737-46345c09c238"; // Best performance
const HIGH: &str = "3af9b8d9-7c97-431d-ad78-34a8bfea439f"; // Better performance (hidden in the Windows 11 UI)

const PLAN_A: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
const PLAN_B: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";

fn silent() -> PowerProfileConfig {
    PowerProfileConfig {
        power_mode: WindowsPowerMode::Efficiency,
        cpu_max_percent: 60.0,
        cpu_boost: false,
        watts: None,
        boost_watts: None,
    }
}

fn perf() -> PowerProfileConfig {
    PowerProfileConfig {
        power_mode: WindowsPowerMode::Performance,
        cpu_max_percent: 100.0,
        cpu_boost: true,
        ..silent()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cpu {
    max_ac: i64,
    max_dc: i64,
    boost_ac: i64,
    boost_dc: i64,
}

fn cpu(max_ac: i64, max_dc: i64, boost_ac: i64, boost_dc: i64) -> Cpu {
    Cpu {
        max_ac,
        max_dc,
        boost_ac,
        boost_dc,
    }
}

/// Through JSON, so the tests do not depend on the number type `CpuPowerValues` uses.
fn to_values(c: Cpu) -> CpuPowerValues {
    serde_json::from_value(json!({
        "maxAc": c.max_ac,
        "maxDc": c.max_dc,
        "boostAc": c.boost_ac,
        "boostDc": c.boost_dc
    }))
    .expect("CpuPowerValues from JSON")
}

fn from_values(v: &CpuPowerValues) -> Cpu {
    let raw = serde_json::to_value(v).expect("CpuPowerValues to JSON");
    let n = |key: &str| raw[key].as_f64().expect("a number") as i64;
    cpu(n("maxAc"), n("maxDc"), n("boostAc"), n("boostDc"))
}

struct World {
    active: String,
    plans: HashMap<String, Cpu>,
    overlay_ac: String,
    overlay_dc: String,
    /// PowerSetUserConfiguredAC/DCPowerMode exist.
    api: bool,
    on_battery: bool,
    asus_mode: Option<i64>,
    powercfg: Vec<Vec<String>>,
    atk: Vec<(u32, i64)>,
    fail_powercfg: bool,
    /// The next N native reads time out.
    fail_reads: u32,
}

impl World {
    fn overlay(&self) -> (&str, &str) {
        (&self.overlay_ac, &self.overlay_dc)
    }

    fn set_overlay(&mut self, ac: &str, dc: &str) {
        self.overlay_ac = ac.to_string();
        self.overlay_dc = dc.to_string();
    }

    fn plan(&self, scheme: &str) -> Cpu {
        self.plans[scheme]
    }

    fn calls(&self, flag: &str) -> Vec<Vec<String>> {
        self.powercfg
            .iter()
            .filter(|a| a[0] == flag)
            .cloned()
            .collect()
    }
}

type SharedWorld = Arc<Mutex<World>>;

struct FakeNative {
    world: SharedWorld,
}

#[async_trait]
impl PerfNative for FakeNative {
    async fn read(&self) -> anyhow::Result<NativeRead> {
        let mut world = self.world.lock();
        if world.fail_reads > 0 {
            world.fail_reads -= 1;
            anyhow::bail!("PowerShell timed out");
        }
        Ok(NativeRead {
            asus: world.asus_mode.map(|mode| AsusProbe {
                vivo: 0x2203_0000 | mode,
                rog: -1,
                pl1: -1,
                pl2: -1,
            }),
            scheme: Some(world.active.clone()),
            cpu: Some(to_values(world.plans[&world.active])),
            overlay: Some(OverlayValues {
                ac: Some(world.overlay_ac.clone()),
                dc: Some(world.overlay_dc.clone()),
            }),
        })
    }

    async fn cpu(&self) -> anyhow::Result<Option<CpuInfo>> {
        Ok(None)
    }

    async fn atk_set(&self, devid: u32, value: i64) -> anyhow::Result<i64> {
        let mut world = self.world.lock();
        world.atk.push((devid, value));
        world.asus_mode = Some(value);
        Ok(1)
    }

    async fn active_scheme(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(self.world.lock().active.clone()))
    }

    async fn overlay_api(&self) -> anyhow::Result<OverlayApi> {
        let world = self.world.lock();
        Ok(OverlayApi {
            api: world.api,
            on_battery: world.on_battery,
        })
    }

    async fn set_overlay(&self, source: OverlaySource, guid: &str) -> anyhow::Result<()> {
        let mut world = self.world.lock();
        if !world.api {
            anyhow::bail!("no API");
        }
        if source == OverlaySource::Dc {
            world.overlay_dc = guid.to_string();
        } else {
            world.overlay_ac = guid.to_string();
        }
        Ok(())
    }
}

fn run_powercfg(world: &SharedWorld, args: &[String]) -> CommandResult {
    let mut world = world.lock();
    world.powercfg.push(args.to_vec());
    if world.fail_powercfg {
        return CommandResult {
            code: 1,
            stdout: "nope".to_string(),
            stderr: String::new(),
        };
    }
    if args[0] == "/setactive" {
        world.active = args[1].clone();
    } else if args[0] == "/overlaysetactive" {
        if world.on_battery {
            world.overlay_dc = args[1].clone();
        } else {
            world.overlay_ac = args[1].clone();
        }
    } else {
        let value: i64 = args[4].parse().expect("a number");
        let plan = world.plans.get_mut(&args[1]).expect("a known plan");
        if args[0] == "/setacvalueindex" && args[3].starts_with("bc50") {
            plan.max_ac = value;
        }
        if args[0] == "/setdcvalueindex" && args[3].starts_with("bc50") {
            plan.max_dc = value;
        }
        if args[0] == "/setacvalueindex" && args[3].starts_with("be33") {
            plan.boost_ac = value;
        }
        if args[0] == "/setdcvalueindex" && args[3].starts_with("be33") {
            plan.boost_dc = value;
        }
    }
    CommandResult {
        code: 0,
        stdout: String::new(),
        stderr: String::new(),
    }
}

fn state_file(dir: &Path) -> PathBuf {
    dir.join("performance").join("before.json")
}

fn setup(dir: &Path, world: &SharedWorld) -> ProfileApplier {
    let for_run = world.clone();
    let run: CommandRunner = Arc::new(
        move |_file: &str,
              args: &[String],
              _timeout_ms: u64|
              -> BoxFuture<'static, CommandResult> {
            let answer = run_powercfg(&for_run, args);
            Box::pin(async move { answer })
        },
    );
    create_profile_applier(ProfileDeps {
        native: Arc::new(FakeNative {
            world: world.clone(),
        }),
        run,
        state_file: state_file(dir),
        log: Logger::silent(),
        now: None,
    })
}

/// The `beforeEach` of the TypeScript tests: a temp folder and a fresh world.
fn start() -> (TempDir, SharedWorld) {
    let dir = tempfile::Builder::new()
        .prefix("playout-perf-")
        .tempdir()
        .expect("temp dir");
    let world = World {
        active: PLAN_A.to_string(),
        plans: HashMap::from([
            (PLAN_A.to_string(), cpu(100, 99, 3, 4)),
            (PLAN_B.to_string(), cpu(100, 100, 2, 2)),
        ]),
        overlay_ac: NONE.to_string(),
        overlay_dc: NONE.to_string(),
        api: true,
        on_battery: false,
        asus_mode: Some(0),
        powercfg: Vec::new(),
        atk: Vec::new(),
        fail_powercfg: false,
        fail_reads: 0,
    };
    (dir, Arc::new(Mutex::new(world)))
}

fn saved_state(dir: &Path) -> Option<BeforeState> {
    let text = std::fs::read_to_string(state_file(dir)).expect("before.json");
    parse_before(&serde_json::from_str::<Value>(&text).expect("JSON"))
}

/// `[{ scheme, values }]` of a state, in the shape the expectations are written in.
fn plans_of(state: &BeforeState) -> Vec<(String, Cpu)> {
    state
        .processor
        .iter()
        .map(|p| (p.scheme.clone(), from_values(&p.values)))
        .collect()
}

fn overlay_of(state: &BeforeState) -> Option<(Option<String>, Option<String>)> {
    state.overlay.as_ref().map(|o| (o.ac.clone(), o.dc.clone()))
}

fn some(s: &str) -> Option<String> {
    Some(s.to_string())
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

// ---------------------------------------------------------------------------
// profile applier
// ---------------------------------------------------------------------------

#[tokio::test]
async fn applies_the_cpu_state_and_boost_to_the_active_plan_the_power_mode_on_ac_and_dc_and_the_asus_mode(
) {
    let (dir, world) = start();
    let p = setup(dir.path(), &world);
    assert_eq!(p.apply(&silent()).await, Vec::<String>::new());
    let world = world.lock();
    assert_eq!(world.overlay(), (MIN, MIN));
    assert_eq!(world.plan(PLAN_A), cpu(60, 60, 0, 0));
    assert_eq!(world.atk, vec![(0x0011_0019, 1)]); // Whisper
    assert_eq!(
        world.powercfg.last(),
        Some(&strings(&["/setactive", PLAN_A]))
    );
    assert!(!world
        .powercfg
        .iter()
        .flatten()
        .any(|a| a == "scheme_current"));
}

#[tokio::test]
async fn keeps_what_windows_had_before_the_first_apply_only_and_puts_exactly_that_back() {
    let (dir, world) = start();
    world.lock().set_overlay(HIGH, MIN);
    let p = setup(dir.path(), &world);
    p.apply(&silent()).await;
    p.apply(&perf()).await;
    assert_eq!(world.lock().asus_mode, Some(2));
    assert_eq!(world.lock().overlay(), (MAX, MAX));
    let state = saved_state(dir.path()).expect("a saved state");
    assert_eq!(
        plans_of(&state),
        vec![(PLAN_A.to_string(), cpu(100, 99, 3, 4))]
    );
    assert_eq!(overlay_of(&state), Some((some(HIGH), some(MIN))));
    assert_eq!(
        state.asus,
        Some(BeforeAsus {
            device: AsusModeDevice::Vivo,
            value: Some(0)
        })
    );
    assert!(p.has_before().await);
    assert_eq!(p.restore().await, Vec::<String>::new());
    // 'Better performance' comes back as itself, not as Best performance.
    assert_eq!(world.lock().overlay(), (HIGH, MIN));
    assert_eq!(world.lock().plan(PLAN_A), cpu(100, 99, 3, 4));
    assert_eq!(world.lock().asus_mode, Some(0));
    assert!(!state_file(dir.path()).exists());
    assert!(!p.has_before().await);
}

#[tokio::test]
async fn restores_both_power_sources_when_the_pc_is_unplugged_during_the_game() {
    let (dir, world) = start();
    world.lock().set_overlay(NONE, MIN);
    let p = setup(dir.path(), &world);
    p.apply(&perf()).await;
    assert_eq!(world.lock().overlay(), (MAX, MAX));
    world.lock().on_battery = true;
    assert_eq!(p.restore().await, Vec::<String>::new());
    assert_eq!(world.lock().overlay(), (NONE, MIN));
}

#[tokio::test]
async fn without_power_set_user_configured_power_mode_sets_and_restores_the_current_source_with_powercfg(
) {
    let (dir, world) = start();
    world.lock().api = false;
    world.lock().set_overlay(HIGH, MIN);
    let p = setup(dir.path(), &world);
    assert_eq!(p.apply(&silent()).await, Vec::<String>::new());
    assert!(world
        .lock()
        .powercfg
        .contains(&strings(&["/overlaysetactive", MIN])));
    assert_eq!(world.lock().overlay(), (MIN, MIN));
    assert_eq!(p.restore().await, Vec::<String>::new());
    assert_eq!(
        world.lock().powercfg.last(),
        Some(&strings(&["/overlaysetactive", HIGH]))
    );
    assert_eq!(world.lock().overlay(), (HIGH, MIN));
}

#[tokio::test]
async fn without_the_api_keeps_a_source_changed_plugged_in_until_a_restore_runs_plugged_in_again() {
    let (dir, world) = start();
    world.lock().api = false;
    world.lock().set_overlay(NONE, MIN);
    let p = setup(dir.path(), &world);
    assert_eq!(p.apply(&perf()).await, Vec::<String>::new());
    assert_eq!(world.lock().overlay(), (MAX, MIN));
    assert_eq!(
        saved_state(dir.path()).map(|s| s.overlay_touched),
        Some(OverlayTouched {
            ac: true,
            dc: false
        })
    );
    // Unplugged during the game: the battery overlay was never changed, so it is not overwritten.
    world.lock().on_battery = true;
    world.lock().powercfg.clear();
    let problems = p.restore().await;
    assert_eq!(problems, vec![pending_overlay_message(PowerSource::Ac)]);
    assert_eq!(
        world.lock().calls("/overlaysetactive"),
        Vec::<Vec<String>>::new()
    );
    assert_eq!(world.lock().overlay(), (MAX, MIN));
    assert_eq!(world.lock().plan(PLAN_A), cpu(100, 99, 3, 4));
    // Only the unreached source stays saved (after a restart too).
    let state = saved_state(dir.path()).expect("a saved state");
    assert_eq!(plans_of(&state), Vec::new());
    assert_eq!(overlay_of(&state), Some((some(NONE), some(MIN))));
    assert_eq!(
        state.overlay_touched,
        OverlayTouched {
            ac: true,
            dc: false
        }
    );
    world.lock().on_battery = false;
    let again = setup(dir.path(), &world);
    assert!(again.has_before().await);
    assert_eq!(again.restore().await, Vec::<String>::new());
    assert_eq!(world.lock().overlay(), (NONE, MIN));
    assert!(!state_file(dir.path()).exists());
}

#[tokio::test]
async fn without_the_api_an_apply_on_battery_after_one_plugged_in_records_both_sources() {
    let (dir, world) = start();
    world.lock().api = false;
    world.lock().set_overlay(NONE, MIN);
    let p = setup(dir.path(), &world);
    p.apply(&perf()).await;
    world.lock().on_battery = true;
    p.apply(&silent()).await;
    assert_eq!(world.lock().overlay(), (MAX, MIN));
    p.apply(&perf()).await;
    assert_eq!(world.lock().overlay(), (MAX, MAX));
    assert_eq!(
        saved_state(dir.path()).map(|s| s.overlay_touched),
        Some(OverlayTouched { ac: true, dc: true })
    );
    assert_eq!(
        p.restore().await,
        vec![pending_overlay_message(PowerSource::Ac)]
    );
    assert_eq!(world.lock().overlay(), (MAX, MIN));
}

#[tokio::test]
async fn saves_and_changes_a_plan_the_user_switched_to_while_a_profile_was_on_and_restores_both() {
    let (dir, world) = start();
    let p = setup(dir.path(), &world);
    p.apply(&silent()).await;
    world.lock().active = PLAN_B.to_string();
    assert_eq!(p.apply(&silent()).await, Vec::<String>::new());
    assert_eq!(world.lock().plan(PLAN_B), cpu(60, 60, 0, 0));
    assert_eq!(
        saved_state(dir.path()).map(|s| plans_of(&s)),
        Some(vec![
            (PLAN_A.to_string(), cpu(100, 99, 3, 4)),
            (PLAN_B.to_string(), cpu(100, 100, 2, 2)),
        ])
    );
    world.lock().powercfg.clear();
    assert_eq!(p.restore().await, Vec::<String>::new());
    assert_eq!(world.lock().plan(PLAN_A), cpu(100, 99, 3, 4));
    assert_eq!(world.lock().plan(PLAN_B), cpu(100, 100, 2, 2));
    assert_eq!(
        world.lock().calls("/setactive"),
        vec![strings(&["/setactive", PLAN_B])]
    );
}

#[tokio::test]
async fn leaves_a_source_alone_when_windows_has_no_overlay_value_for_it() {
    let (dir, world) = start();
    world.lock().set_overlay(NONE, "");
    let p = setup(dir.path(), &world);
    assert_eq!(p.apply(&perf()).await, Vec::<String>::new());
    assert_eq!(world.lock().overlay(), (MAX, ""));
    p.restore().await;
    assert_eq!(world.lock().overlay(), (NONE, ""));
}

#[tokio::test]
async fn restores_the_processor_values_into_the_plan_they_came_from_and_only_re_activates_it_while_active(
) {
    let (dir, world) = start();
    let p = setup(dir.path(), &world);
    p.apply(&silent()).await;
    // The user (or an OEM tool) picks another plan before the profile is undone.
    world.lock().active = PLAN_B.to_string();
    world.lock().powercfg.clear();
    assert_eq!(p.restore().await, Vec::<String>::new());
    let world = world.lock();
    assert_eq!(world.plan(PLAN_A), cpu(100, 99, 3, 4));
    assert_eq!(world.plan(PLAN_B), cpu(100, 100, 2, 2));
    assert_eq!(world.active, PLAN_B);
    assert_eq!(world.calls("/setactive"), Vec::<Vec<String>>::new());
    assert!(world
        .powercfg
        .iter()
        .filter(|a| a[0] != "/setactive")
        .all(|a| a[1] == PLAN_A));
}

#[tokio::test]
async fn changes_nothing_whose_original_could_not_be_read_says_so_and_reads_it_again_next_time() {
    let (dir, world) = start();
    world.lock().fail_reads = 1;
    let p = setup(dir.path(), &world);
    assert_eq!(p.apply(&silent()).await, vec![unread_message()]);
    assert_eq!(world.lock().powercfg, Vec::<Vec<String>>::new());
    assert_eq!(world.lock().overlay(), (NONE, NONE));
    assert_eq!(world.lock().plan(PLAN_A), cpu(100, 99, 3, 4));
    assert_eq!(world.lock().atk, Vec::new());
    // A restore now has nothing to put back.
    assert_eq!(p.restore().await, Vec::<String>::new());
    assert_eq!(world.lock().powercfg, Vec::<Vec<String>>::new());
    // The next apply reads the originals (still untouched) and applies.
    assert_eq!(p.apply(&silent()).await, Vec::<String>::new());
    let state = saved_state(dir.path()).expect("a saved state");
    assert_eq!(
        plans_of(&state),
        vec![(PLAN_A.to_string(), cpu(100, 99, 3, 4))]
    );
    assert_eq!(overlay_of(&state), Some((some(NONE), some(NONE))));
    assert_eq!(world.lock().plan(PLAN_A).max_ac, 60);
    assert_eq!(p.restore().await, Vec::<String>::new());
    assert_eq!(world.lock().plan(PLAN_A), cpu(100, 99, 3, 4));
    assert_eq!(world.lock().overlay(), (NONE, NONE));
}

#[tokio::test]
async fn fills_in_a_piece_that_was_missing_from_the_saved_state_without_re_reading_the_others() {
    let (dir, world) = start();
    let p = setup(dir.path(), &world);
    p.apply(&silent()).await;
    // A crash left a state whose overlay was never read; Windows' overlay is still the user's own.
    let state = saved_state(dir.path()).expect("a saved state");
    let mut raw = serde_json::to_value(&state).expect("JSON");
    raw["overlay"] = Value::Null;
    std::fs::write(
        state_file(dir.path()),
        serde_json::to_string(&raw).expect("JSON"),
    )
    .expect("write before.json");
    world.lock().set_overlay(HIGH, HIGH);
    let again = setup(dir.path(), &world);
    assert_eq!(again.apply(&perf()).await, Vec::<String>::new());
    let state = saved_state(dir.path()).expect("a saved state");
    assert_eq!(
        plans_of(&state),
        vec![(PLAN_A.to_string(), cpu(100, 99, 3, 4))]
    );
    assert_eq!(overlay_of(&state), Some((some(HIGH), some(HIGH))));
}

#[tokio::test]
async fn survives_a_restart_a_new_applier_restores_from_the_saved_file() {
    let (dir, world) = start();
    setup(dir.path(), &world).apply(&perf()).await;
    let again = setup(dir.path(), &world);
    assert!(again.has_before().await);
    again.restore().await;
    assert_eq!(world.lock().overlay(), (NONE, NONE));
}

/// Not in the TypeScript tests: Node reads the file as lossy UTF-8, so a bad byte in it does not lose the rest.
#[tokio::test]
async fn restores_from_a_saved_file_with_a_byte_that_is_not_utf_8() {
    let (dir, world) = start();
    setup(dir.path(), &world).apply(&perf()).await;
    let file = state_file(dir.path());
    let text = std::fs::read_to_string(&file).expect("before.json");
    let key = "\"capturedAt\": \"";
    let at = text.find(key).expect("capturedAt") + key.len();
    let mut bytes = text.into_bytes();
    bytes[at] = 0xff;
    std::fs::write(&file, bytes).expect("write before.json");
    let again = setup(dir.path(), &world);
    assert!(again.has_before().await);
    assert_eq!(again.restore().await, Vec::<String>::new());
    assert_eq!(world.lock().overlay(), (NONE, NONE));
    assert_eq!(world.lock().plan(PLAN_A), cpu(100, 99, 3, 4));
}

#[tokio::test]
async fn does_nothing_on_restore_when_playout_changed_nothing() {
    let (dir, world) = start();
    let p = setup(dir.path(), &world);
    assert_eq!(p.restore().await, Vec::<String>::new());
    assert_eq!(world.lock().powercfg, Vec::<Vec<String>>::new());
}

#[tokio::test]
async fn reports_each_failed_step_and_keeps_the_saved_state_for_another_try() {
    let (dir, world) = start();
    let p = setup(dir.path(), &world);
    p.apply(&silent()).await;
    world.lock().fail_powercfg = true;
    let problems = p.restore().await;
    assert_eq!(problems.len(), 1);
    assert!(
        Regex::new("processor settings")
            .expect("regex")
            .is_match(&problems[0]),
        "{problems:?}"
    );
    assert!(p.has_before().await);
    assert_eq!(world.lock().overlay(), (NONE, NONE)); // the other steps still ran
}

#[tokio::test]
async fn leaves_the_asus_firmware_alone_on_other_pcs() {
    let (dir, world) = start();
    world.lock().asus_mode = None;
    let p = setup(dir.path(), &world);
    p.apply(&perf()).await;
    p.restore().await;
    assert_eq!(world.lock().atk, Vec::new());
}

// ---------------------------------------------------------------------------
// parseBefore
// ---------------------------------------------------------------------------

#[test]
fn drops_anything_invalid() {
    assert_eq!(
        parse_before(&json!({ "version": 1, "powerMode": "balanced" })),
        None
    );
    assert_eq!(
        parse_before(&json!({
            "version": 2,
            "processor": {
                "scheme": "scheme_current",
                "values": { "maxAc": 50, "maxDc": 50, "boostAc": 0, "boostDc": 0 }
            },
            "overlay": { "ac": "turbo", "dc": MIN.to_uppercase() },
            "asus": { "device": "x" }
        })),
        Some(BeforeState {
            version: 2,
            captured_at: String::new(),
            processor: Vec::new(),
            overlay: Some(OverlayValues {
                ac: None,
                dc: some(MIN)
            }),
            overlay_touched: OverlayTouched {
                ac: false,
                dc: true
            },
            asus_read: false,
            asus: None,
        })
    );
    // A single plan object (the first format) reads as a list; touched sources never exceed those with a value.
    let state = parse_before(&json!({
        "version": 2,
        "processor": {
            "scheme": PLAN_A,
            "values": { "maxAc": 50, "maxDc": 50, "boostAc": 0, "boostDc": 0 }
        },
        "overlay": { "ac": NONE, "dc": null },
        "overlayTouched": { "ac": true, "dc": true }
    }))
    .expect("a state");
    assert_eq!(
        plans_of(&state),
        vec![(PLAN_A.to_string(), cpu(50, 50, 0, 0))]
    );
    assert_eq!(
        state.overlay_touched,
        OverlayTouched {
            ac: true,
            dc: false
        }
    );
    assert_eq!(
        parse_before(&json!({ "version": 2, "asus": { "device": "rog", "value": 9 } }))
            .and_then(|s| s.asus),
        Some(BeforeAsus {
            device: AsusModeDevice::Rog,
            value: None
        })
    );
}
