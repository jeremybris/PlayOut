use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Value};

use super::intel_cs::INTEL_INIT;
use super::intel_graphics::{
    create_intel_graphics, endurance_key, endurance_options, endurance_status, parse_endurance_key,
    parse_igcl_report, result_text, CreateIntelGraphicsOptions, IgclReportEg, IntelFeature,
    IntelFeatureStatus, IntelFeatureStatusOption, IntelGraphics, IntelGraphicsService,
    ParsedEnduranceKey,
};
use crate::logger::Logger;
use crate::system::ps_worker::{PsRunOptions, PsRunner};

/// The answer of PlayOut.Igcl.Status() on the Arc B390 this was probed on.
fn arc() -> Value {
    json!({
        "ok": true,
        "device": "Intel(R) Arc(TM) B390 GPU",
        "eg": {
            "listed": true,
            "capsCode": 0,
            "controlMask": 5,
            "controlDefault": 0,
            "modeMask": 7,
            "modeDefault": 1,
            "getCode": 0,
            "control": 0,
            "mode": 1
        }
    })
}

/// `{ ...ARC, eg: { ...ARC.eg, ...patch } }`; a null in the patch removes the field (the TS `undefined`).
fn arc_eg(patch: Value) -> Value {
    let mut value = arc();
    let eg = value["eg"].as_object_mut().expect("ARC.eg is an object");
    if let Value::Object(patch) = patch {
        for (key, v) in patch {
            if v.is_null() {
                eg.shift_remove(&key);
            } else {
                eg.insert(key, v);
            }
        }
    }
    value
}

type Answer = Box<dyn Fn(&str) -> Result<Value> + Send + Sync>;

struct FakeRunner {
    scripts: Mutex<Vec<String>>,
    answer: Answer,
}

impl FakeRunner {
    fn scripts(&self) -> Vec<String> {
        self.scripts.lock().clone()
    }
}

#[async_trait]
impl PsRunner for FakeRunner {
    async fn run(&self, script: &str, _options: Option<PsRunOptions>) -> Result<Value> {
        self.scripts.lock().push(script.to_string());
        (self.answer)(script)
    }
}

fn fake_runner(answer: impl Fn(&str) -> Result<Value> + Send + Sync + 'static) -> Arc<FakeRunner> {
    Arc::new(FakeRunner {
        scripts: Mutex::new(Vec::new()),
        answer: Box::new(answer),
    })
}

/// The worker answers with a JSON string (`JSON.stringify(...)` in the TS tests).
fn stringify(value: &Value) -> Value {
    Value::String(value.to_string())
}

fn intel_with(runner: &Arc<FakeRunner>) -> IntelGraphicsService {
    create_intel_graphics(CreateIntelGraphicsOptions {
        log: Logger::silent(),
        runner: Some(runner.clone()),
    })
}

fn status_of(value: Value) -> IntelFeatureStatus {
    endurance_status(parse_igcl_report(&value).as_ref())
}

fn option(key: &str, label: &str) -> IntelFeatureStatusOption {
    IntelFeatureStatusOption {
        key: key.to_string(),
        label: label.to_string(),
    }
}

fn error_text<T>(result: Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected the call to fail"),
        Err(err) => err.to_string(),
    }
}

// --- parseIgclReport ---

#[test]
fn parses_the_json_string_the_worker_returns() {
    let report = parse_igcl_report(&stringify(&arc())).expect("a report");
    assert!(report.ok);
    assert_eq!(report.device.as_deref(), Some("Intel(R) Arc(TM) B390 GPU"));
    let eg = report.eg.expect("eg");
    assert!(eg.listed);
    assert_eq!(eg.control_mask, Some(5.0));
    assert_eq!(eg.mode_mask, Some(7.0));
    assert_eq!(eg.control, Some(0.0));
    assert_eq!(eg.mode, Some(1.0));
}

#[test]
fn rejects_garbage() {
    assert_eq!(parse_igcl_report(&json!("not json")), None);
    assert_eq!(parse_igcl_report(&Value::Null), None);
    assert_eq!(parse_igcl_report(&json!({ "device": "x" })), None);
    assert_eq!(parse_igcl_report(&json!(42)), None);
}

#[test]
fn drops_non_numeric_fields() {
    let report = parse_igcl_report(
        &json!({ "ok": true, "eg": { "listed": true, "control": "x", "mode": 2 } }),
    );
    assert_eq!(
        report.and_then(|r| r.eg),
        Some(IgclReportEg {
            listed: true,
            mode: Some(2.0),
            ..IgclReportEg::default()
        })
    );
}

// --- Endurance Gaming value mapping ---

#[test]
fn lists_off_then_each_listed_control_with_each_listed_mode() {
    assert_eq!(
        endurance_options(5.0, 7.0),
        vec![
            option("off", "Off"),
            option("auto:performance", "Auto, better performance"),
            option("auto:balanced", "Auto, balanced"),
            option("auto:battery", "Auto, maximum battery"),
        ]
    );
    assert_eq!(
        endurance_options(7.0, 2.0)
            .into_iter()
            .map(|o| o.key)
            .collect::<Vec<_>>(),
        vec!["off", "on:balanced", "auto:balanced"]
    );
    assert!(endurance_options(0.0, 7.0).is_empty());
}

#[test]
fn maps_control_mode_pairs_to_keys_and_back() {
    assert_eq!(endurance_key(0.0, 1.0).as_deref(), Some("off"));
    assert_eq!(endurance_key(2.0, 0.0).as_deref(), Some("auto:performance"));
    assert_eq!(endurance_key(1.0, 2.0).as_deref(), Some("on:battery"));
    assert_eq!(endurance_key(3.0, 0.0), None);
    assert_eq!(endurance_key(2.0, 9.0), None);
    assert_eq!(
        parse_endurance_key("off"),
        Some(ParsedEnduranceKey {
            control: 0,
            mode: -1
        })
    );
    assert_eq!(
        parse_endurance_key("auto:battery"),
        Some(ParsedEnduranceKey {
            control: 2,
            mode: 2
        })
    );
    assert_eq!(
        parse_endurance_key("on:performance"),
        Some(ParsedEnduranceKey {
            control: 1,
            mode: 0
        })
    );
    assert_eq!(parse_endurance_key("off:balanced"), None);
    assert_eq!(parse_endurance_key("auto"), None);
    assert_eq!(parse_endurance_key("auto:balanced:x"), None);
    assert_eq!(parse_endurance_key("toString:balanced"), None);
}

#[test]
fn names_result_codes() {
    assert_eq!(
        result_text(0x4000_000a_u32 as f64),
        "unsupported feature (0x4000000A)"
    );
    assert_eq!(result_text(0x4000_0099_u32 as f64), "0x40000099");
}

// --- enduranceStatus ---

#[test]
fn reads_the_probed_driver_as_supported_and_off() {
    let status = status_of(arc());
    assert!(status.supported);
    assert_eq!(status.value.as_deref(), Some("off"));
    assert_eq!(status.options.len(), 4);
    assert_eq!(status.reason, None);
}

#[test]
fn shows_the_current_auto_mode() {
    let status = status_of(arc_eg(json!({ "control": 2, "mode": 2 })));
    assert_eq!(status.value.as_deref(), Some("auto:battery"));
}

#[test]
fn gives_null_for_a_value_the_driver_does_not_list() {
    let status = status_of(arc_eg(json!({ "control": 1, "mode": 1 })));
    assert!(status.supported);
    assert_eq!(status.value, None);
}

#[test]
fn marks_a_pc_without_an_intel_driver_or_adapter_as_absent_the_tile_hides_not_a_failing_driver() {
    assert_eq!(
        status_of(json!({ "ok": false, "stage": "dll", "code": 0 })).absent,
        Some(true)
    );
    assert_eq!(
        status_of(json!({ "ok": false, "stage": "device", "code": 0 })).absent,
        Some(true)
    );
    assert_eq!(
        status_of(json!({ "ok": false, "stage": "init", "code": 0x4000_0009_u32 })).absent,
        None
    );
}

#[test]
fn explains_each_failing_step() {
    assert_eq!(
        status_of(json!({ "ok": false, "stage": "dll", "code": 0 }))
            .reason
            .as_deref(),
        Some("No Intel graphics driver")
    );
    assert_eq!(
        status_of(json!({ "ok": false, "stage": "device", "code": 0 }))
            .reason
            .as_deref(),
        Some("No Intel graphics adapter")
    );
    assert!(
        status_of(json!({ "ok": false, "stage": "init", "code": 0x4000_0009_u32 }))
            .reason
            .unwrap_or_default()
            .contains("unsupported version")
    );
    assert_eq!(
        status_of(json!({ "ok": true, "eg": { "listed": false, "capsCode": 0 } }))
            .reason
            .as_deref(),
        Some("This driver has no Endurance Gaming")
    );
    assert!(
        status_of(json!({ "ok": true, "eg": { "listed": true, "layout": false } }))
            .reason
            .unwrap_or_default()
            .contains("unknown format")
    );
    assert!(
        !status_of(arc_eg(
            json!({ "getCode": 0x4000_0017_u32, "control": null })
        ))
        .supported
    );
    assert_eq!(
        status_of(arc_eg(json!({ "controlMask": 1 })))
            .reason
            .as_deref(),
        Some("The driver lists no Endurance Gaming choices")
    );
    assert!(!endurance_status(None).supported);
}

// --- createIntelGraphics ---

#[tokio::test]
async fn reads_the_status_through_the_runner_and_never_offers_frame_generation() {
    let runner = fake_runner(|_| Ok(stringify(&arc())));
    let intel = intel_with(&runner);
    let status = intel.status().await.expect("status");
    assert_eq!(
        status.endurance_gaming.and_then(|eg| eg.value).as_deref(),
        Some("off")
    );
    assert_eq!(status.frame_gen_override, None);
    assert_eq!(runner.scripts(), vec!["[PlayOut.Igcl]::Status()"]);
    let message = error_text(intel.set(IntelFeature::FrameGenOverride, "x").await);
    assert!(message.contains("not available"), "{message}");
}

#[tokio::test]
async fn sets_a_listed_choice_and_returns_the_value_read_back() {
    // (control, mode)
    let state = Arc::new(Mutex::new((0_i64, 1_i64)));
    let set_call = Regex::new(r"SetEndurance\((-?\d+), (-?\d+)\)").expect("a valid pattern");
    let runner = fake_runner({
        let state = state.clone();
        move |script| {
            let mut state = state.lock();
            if let Some(m) = set_call.captures(script) {
                let control: i64 = m[1].parse()?;
                let mode: i64 = m[2].parse()?;
                *state = (control, if mode < 0 { state.1 } else { mode });
                return Ok(stringify(&arc_eg(
                    json!({ "setCode": 0, "control": state.0, "mode": state.1 }),
                )));
            }
            Ok(stringify(&arc_eg(
                json!({ "control": state.0, "mode": state.1 }),
            )))
        }
    });
    let intel = intel_with(&runner);
    let on = intel
        .set(IntelFeature::EnduranceGaming, "auto:battery")
        .await
        .expect("set auto:battery");
    assert_eq!(
        on.endurance_gaming.and_then(|eg| eg.value).as_deref(),
        Some("auto:battery")
    );
    assert!(runner
        .scripts()
        .contains(&"[PlayOut.Igcl]::SetEndurance(2, 2)".to_string()));
    let off = intel
        .set(IntelFeature::EnduranceGaming, "off")
        .await
        .expect("set off");
    assert_eq!(
        off.endurance_gaming.and_then(|eg| eg.value).as_deref(),
        Some("off")
    );
    assert!(runner
        .scripts()
        .contains(&"[PlayOut.Igcl]::SetEndurance(0, -1)".to_string()));
    assert_eq!(*state.lock(), (0, 2));
}

#[tokio::test]
async fn does_not_write_when_the_choice_is_already_in_effect() {
    let runner = fake_runner(|_| Ok(stringify(&arc())));
    let intel = intel_with(&runner);
    intel
        .set(IntelFeature::EnduranceGaming, "off")
        .await
        .expect("set off");
    assert!(!runner.scripts().iter().any(|s| s.contains("SetEndurance")));
}

#[tokio::test]
async fn refuses_choices_the_driver_does_not_list_and_unknown_keys() {
    let runner = fake_runner(|_| Ok(stringify(&arc())));
    let intel = intel_with(&runner);
    let message = error_text(
        intel
            .set(IntelFeature::EnduranceGaming, "on:balanced")
            .await,
    );
    assert!(message.contains("does not offer"), "{message}");
    let message = error_text(intel.set(IntelFeature::EnduranceGaming, "max").await);
    assert!(message.contains("Unknown"), "{message}");
    assert!(!runner.scripts().iter().any(|s| s.contains("SetEndurance")));
}

#[tokio::test]
async fn reports_a_refused_change() {
    let runner = fake_runner(|script| {
        Ok(if script.contains("SetEndurance") {
            stringify(&arc_eg(json!({ "setCode": 0x4000_0006_u32 })))
        } else {
            stringify(&arc())
        })
    });
    let intel = intel_with(&runner);
    let status = intel
        .set(IntelFeature::EnduranceGaming, "auto:balanced")
        .await
        .expect("a status");
    let eg = status.endurance_gaming.expect("enduranceGaming");
    assert_eq!(eg.value.as_deref(), Some("off"));
    assert!(eg
        .reason
        .unwrap_or_default()
        .contains("insufficient permissions"));
}

#[tokio::test]
async fn remembers_a_missing_driver_and_stops_asking() {
    let runner = fake_runner(|_| {
        Ok(stringify(
            &json!({ "ok": false, "stage": "dll", "code": 0 }),
        ))
    });
    let intel = intel_with(&runner);
    assert_eq!(
        intel
            .status()
            .await
            .expect("status")
            .endurance_gaming
            .and_then(|eg| eg.reason)
            .as_deref(),
        Some("No Intel graphics driver")
    );
    intel.status().await.expect("status");
    assert_eq!(runner.scripts().len(), 1);
    let message = error_text(intel.set(IntelFeature::EnduranceGaming, "off").await);
    assert!(message.contains("No Intel graphics driver"), "{message}");
}

#[tokio::test]
async fn turns_a_worker_failure_into_an_unsupported_status() {
    let runner = fake_runner(|_| Err(anyhow!("PowerShell script timed out")));
    let intel = intel_with(&runner);
    let status = intel.status().await.expect("status");
    let eg = status.endurance_gaming.expect("enduranceGaming");
    assert!(!eg.supported);
    assert!(eg.reason.unwrap_or_default().contains("timed out"));
}

#[tokio::test]
async fn rejects_calls_after_dispose() {
    let runner = fake_runner(|_| Ok(stringify(&arc())));
    let intel = intel_with(&runner);
    intel.dispose();
    let message = error_text(intel.status().await);
    assert!(message.contains("disposed"), "{message}");
}

// --- INTEL_INIT ---

#[test]
fn compiles_one_guarded_class_with_only_global_header_documented_igcl_calls() {
    assert!(INTEL_INIT.contains("if (-not ('PlayOut.Igcl' -as [type]))"));
    for name in [
        "ctlInit",
        "ctlClose",
        "ctlEnumerateDevices",
        "ctlGetDeviceProperties",
        "ctlGetSupported3DCapabilities",
        "ctlGetSet3DFeature",
    ] {
        assert!(
            INTEL_INIT.contains(&format!("static extern uint {name}(")),
            "{name}"
        );
    }
    // ApplicationName stays null: never a per-application value.
    assert!(INTEL_INIT.contains("Marshal.WriteIntPtr(gs, 16, IntPtr.Zero)"));
    assert!(!INTEL_INIT.contains("${"));
}
