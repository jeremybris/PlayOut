use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use playout_shared::overlay::{PowerProfileConfig, WindowsPowerMode};
use regex::Regex;
use serde_json::{json, Value};

use super::powercfg::{
    cpu_power_commands, cpu_values_for_profile, normalize_guid, valid_cpu_values, write_cpu_power,
    CpuPowerValues, PERFBOOSTMODE, PROCTHROTTLEMAX, SUB_PROCESSOR,
};
use crate::system::power::{CommandResult, CommandRunner};

fn profile() -> PowerProfileConfig {
    PowerProfileConfig {
        power_mode: WindowsPowerMode::Efficiency,
        cpu_max_percent: 60.0,
        cpu_boost: false,
        watts: None,
        boost_watts: None,
    }
}

fn values(max_ac: i64, max_dc: i64, boost_ac: i64, boost_dc: i64) -> CpuPowerValues {
    CpuPowerValues {
        max_ac,
        max_dc,
        boost_ac,
        boost_dc,
    }
}

fn result(code: i32, stdout: &str) -> CommandResult {
    CommandResult {
        code: code.into(),
        stdout: stdout.to_string(),
        stderr: String::new(),
    }
}

// describe('cpuValuesForProfile')

#[test]
fn sets_the_maximum_state_on_ac_and_dc_boost_aggressive_or_disabled() {
    assert_eq!(cpu_values_for_profile(&profile()), values(60, 60, 0, 0));
    assert_eq!(
        cpu_values_for_profile(&PowerProfileConfig {
            cpu_max_percent: 100.0,
            cpu_boost: true,
            ..profile()
        }),
        values(100, 100, 2, 2)
    );
}

#[test]
fn keeps_the_state_within_5_100_percent() {
    let max_ac = |cpu_max_percent: f64| {
        cpu_values_for_profile(&PowerProfileConfig {
            cpu_max_percent,
            ..profile()
        })
        .max_ac
    };
    assert_eq!(max_ac(1.0), 5);
    assert_eq!(max_ac(150.0), 100);
    assert_eq!(max_ac(72.6), 73);
}

// describe('validCpuValues')

#[test]
fn accepts_what_windows_can_hold_nothing_else() {
    assert!(valid_cpu_values(
        &json!({ "maxAc": 100, "maxDc": 0, "boostAc": 4, "boostDc": 6 })
    ));
    assert!(!valid_cpu_values(
        &json!({ "maxAc": 101, "maxDc": 0, "boostAc": 4, "boostDc": 6 })
    ));
    assert!(!valid_cpu_values(
        &json!({ "maxAc": 100, "maxDc": 0, "boostAc": 7, "boostDc": 0 })
    ));
    assert!(!valid_cpu_values(
        &json!({ "maxAc": 1.5, "maxDc": 0, "boostAc": 0, "boostDc": 0 })
    ));
    assert!(!valid_cpu_values(&Value::Null));
}

const PLAN: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";

// describe('normalizeGuid')

#[test]
fn takes_guids_with_or_without_braces_any_case_and_nothing_else() {
    assert_eq!(
        normalize_guid("{381B4222-F694-41F0-9685-FF5BB260DF2E}").as_deref(),
        Some(PLAN)
    );
    assert_eq!(normalize_guid(&format!(" {PLAN} ")).as_deref(), Some(PLAN));
    assert_eq!(normalize_guid("scheme_current"), None);
    assert_eq!(normalize_guid(""), None);
    assert_eq!(normalize_guid(&Value::Null), None);
}

// describe('cpuPowerCommands')

#[test]
fn edits_the_captured_plan_by_guid_never_scheme_current_and_re_activates_it_only_while_it_is_active(
) {
    let cmds = cpu_power_commands(&values(80, 60, 2, 0), PLAN, true);
    let expected: Vec<Vec<String>> = [
        vec![
            "/setacvalueindex",
            PLAN,
            SUB_PROCESSOR,
            PROCTHROTTLEMAX,
            "80",
        ],
        vec![
            "/setdcvalueindex",
            PLAN,
            SUB_PROCESSOR,
            PROCTHROTTLEMAX,
            "60",
        ],
        vec!["/setacvalueindex", PLAN, SUB_PROCESSOR, PERFBOOSTMODE, "2"],
        vec!["/setdcvalueindex", PLAN, SUB_PROCESSOR, PERFBOOSTMODE, "0"],
        vec!["/setactive", PLAN],
    ]
    .into_iter()
    .map(|c| c.into_iter().map(str::to_string).collect())
    .collect();
    assert_eq!(cmds, expected);
    let inactive = cpu_power_commands(&values(80, 60, 2, 0), PLAN, false);
    assert_eq!(inactive.len(), 4);
    let flat: Vec<&String> = inactive.iter().flatten().collect();
    assert!(!flat.iter().any(|a| *a == "/setactive"));
    assert!(!flat.iter().any(|a| *a == "scheme_current"));
}

// describe('writeCpuPower')

#[tokio::test]
async fn runs_powercfg_for_each_step_and_stops_at_the_first_failure() {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let run: CommandRunner = {
        let calls = calls.clone();
        Arc::new(
            move |file: &str,
                  args: &[String],
                  _timeout_ms: u64|
                  -> BoxFuture<'static, CommandResult> {
                let mut list = calls.lock();
                let mut call = vec![file.to_string()];
                call.extend(args.iter().cloned());
                list.push(call);
                let answer = if list.len() == 3 {
                    result(1, "Access denied.\r\n")
                } else {
                    result(0, "")
                };
                Box::pin(async move { answer })
            },
        )
    };
    let err = write_cpu_power(&values(80, 80, 2, 2), PLAN, true, &run)
        .await
        .expect_err("the third step fails");
    let pattern = Regex::new(r"setacvalueindex exit 1\): Access denied\.").unwrap();
    assert!(pattern.is_match(&err.to_string()), "{err}");
    let calls = calls.lock();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0][0], "powercfg.exe");
}

#[tokio::test]
async fn refuses_invalid_values_or_a_plan_that_is_not_a_guid_without_running_anything() {
    let ran = Arc::new(AtomicBool::new(false));
    let run: CommandRunner = {
        let ran = ran.clone();
        Arc::new(
            move |_file: &str,
                  _args: &[String],
                  _timeout_ms: u64|
                  -> BoxFuture<'static, CommandResult> {
                ran.store(true, Ordering::SeqCst);
                Box::pin(async move { result(0, "") })
            },
        )
    };
    assert!(write_cpu_power(&values(300, 0, 0, 0), PLAN, true, &run)
        .await
        .is_err());
    let err = write_cpu_power(&values(50, 0, 0, 0), "scheme_current", true, &run)
        .await
        .expect_err("not a plan");
    assert!(err.to_string().contains("plan"), "{err}");
    assert!(!ran.load(Ordering::SeqCst));
}
