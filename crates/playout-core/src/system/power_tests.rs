// Port of src/main/system/power.test.ts.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use playout_shared::types::PowerMode;
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::sync::oneshot;

use super::power::{
    overlay_args, overlay_to_mode, parse_battery, parse_power_mode, power_action, set_power_mode,
    start_sleep, BatteryStatus, CommandResult, CommandRunner, MachinePowerAction, PowerActionIo,
    SleepChild, SleepIo, SleepSpawnFn, SleepSpawnOptions, SuspendCallback, NO_BATTERY,
    SHUTDOWN_ARGS,
};
use crate::logger::Logger;

type Calls = Arc<Mutex<Vec<Vec<String>>>>;

fn battery(percent: f64, charging: bool) -> Option<BatteryStatus> {
    Some(BatteryStatus {
        present: true,
        percent,
        charging,
    })
}

fn result(code: i32, stdout: &str, stderr: &str) -> CommandResult {
    CommandResult {
        code,
        stdout: stdout.to_string(),
        stderr: stderr.to_string(),
    }
}

/// A command runner that notes what it was asked to run and answers `answer`.
fn runner(answer: CommandResult, calls: &Calls) -> CommandRunner {
    let calls = calls.clone();
    Arc::new(
        move |file: &str, args: &[String], _timeout_ms: u64| -> BoxFuture<'static, CommandResult> {
            let mut call = vec![file.to_string()];
            call.extend_from_slice(args);
            calls.lock().push(call);
            let answer = answer.clone();
            Box::pin(async move { answer })
        },
    )
}

/// The `sleep` of a [`PowerActionIo`] that answers `answer` and counts its calls.
fn sleeper(answer: CommandResult, count: &Arc<AtomicUsize>) -> PowerActionIo {
    let count = count.clone();
    PowerActionIo {
        run: runner(result(0, "", ""), &Calls::default()),
        sleep: Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            let answer = answer.clone();
            Box::pin(async move { answer })
        }),
    }
}

fn error_text(outcome: anyhow::Result<()>) -> String {
    outcome.expect_err("it fails").to_string()
}

// describe('battery parsing')

#[test]
fn uses_power_online_from_root_wmi_when_present() {
    assert_eq!(
        parse_battery(&json!({
            "battery": { "BatteryStatus": 2, "EstimatedChargeRemaining": 79 },
            "status": { "PowerOnline": true, "Charging": false }
        })),
        battery(79.0, true)
    );
    assert_eq!(
        parse_battery(&json!({
            "battery": [{ "BatteryStatus": 1, "EstimatedChargeRemaining": 40 }],
            "status": [{ "PowerOnline": false, "Charging": false }]
        })),
        battery(40.0, false)
    );
}

#[test]
fn falls_back_to_win32_battery_battery_status_and_averages_several_packs() {
    assert_eq!(
        parse_battery(&json!({
            "battery": { "BatteryStatus": 1, "EstimatedChargeRemaining": 55 },
            "status": []
        })),
        battery(55.0, false)
    );
    assert_eq!(
        parse_battery(&json!({
            "battery": [
                { "BatteryStatus": 6, "EstimatedChargeRemaining": 50 },
                { "BatteryStatus": 6, "EstimatedChargeRemaining": 70 }
            ],
            "status": null
        })),
        battery(60.0, true)
    );
}

#[test]
fn reports_no_battery_on_desktops_and_null_when_the_probe_produced_nothing() {
    assert_eq!(
        parse_battery(&json!({ "battery": [], "status": [] })),
        Some(NO_BATTERY)
    );
    assert_eq!(parse_battery(&Value::Null), None);
}

// describe('power mode')

#[test]
fn maps_overlay_guids_to_modes() {
    assert_eq!(
        overlay_to_mode("961cc777-2547-4f9d-8174-7d86181b8a7a"),
        Some(PowerMode::Efficiency)
    );
    assert_eq!(
        overlay_to_mode("00000000-0000-0000-0000-000000000000"),
        Some(PowerMode::Balanced)
    );
    assert_eq!(
        overlay_to_mode("DED574B5-45A0-4F42-8737-46345C09C238"),
        Some(PowerMode::Performance)
    );
    assert_eq!(
        overlay_to_mode("3af9b8d9-7c97-431d-ad78-34a8bfea439f"),
        Some(PowerMode::Performance)
    );
    assert_eq!(
        overlay_to_mode("381b4222-f694-41f0-9685-ff5bb260df2e"),
        None
    );
    assert_eq!(overlay_to_mode(""), None);
}

#[test]
fn follows_the_ac_overlay_on_mains_and_the_dc_overlay_on_battery() {
    let ac = "00000000-0000-0000-0000-000000000000";
    let dc = "961cc777-2547-4f9d-8174-7d86181b8a7a";
    assert_eq!(
        parse_power_mode(&json!({ "ac": ac, "dc": dc, "onBattery": false })),
        Some(PowerMode::Balanced)
    );
    assert_eq!(
        parse_power_mode(&json!({ "ac": ac, "dc": dc, "onBattery": true })),
        Some(PowerMode::Efficiency)
    );
    assert_eq!(
        parse_power_mode(&json!({ "ac": "", "dc": "", "onBattery": false })),
        None
    );
    assert_eq!(parse_power_mode(&Value::Null), None);
}

#[tokio::test]
async fn builds_the_powercfg_command_and_surfaces_failures() {
    assert_eq!(
        overlay_args(PowerMode::Efficiency),
        ["/overlaysetactive", "961cc777-2547-4f9d-8174-7d86181b8a7a"]
    );
    assert_eq!(
        overlay_args(PowerMode::Balanced),
        ["/overlaysetactive", "00000000-0000-0000-0000-000000000000"]
    );
    assert_eq!(
        overlay_args(PowerMode::Performance),
        ["/overlaysetactive", "ded574b5-45a0-4f42-8737-46345c09c238"]
    );

    let calls = Calls::default();
    let ok = runner(result(0, "", ""), &calls);
    set_power_mode(PowerMode::Performance, Some(&ok))
        .await
        .expect("the mode is set");
    assert_eq!(
        *calls.lock(),
        [[
            "powercfg.exe",
            "/overlaysetactive",
            "ded574b5-45a0-4f42-8737-46345c09c238"
        ]]
    );

    let denied = runner(result(1, "Invalid Parameters\r\n", ""), &Calls::default());
    let message = error_text(set_power_mode(PowerMode::Balanced, Some(&denied)).await);
    let code = message.find("powercfg exit 1").expect("the exit code");
    assert!(message[code..].contains("Invalid Parameters"), "{message}");
}

/// Not in the TypeScript tests: Node's exit codes are unsigned, Rust's are not.
#[tokio::test]
async fn shows_a_crash_code_as_node_does() {
    let crashed = runner(result(0xC000_0005_u32 as i32, "", ""), &Calls::default());
    let message = error_text(set_power_mode(PowerMode::Balanced, Some(&crashed)).await);
    assert!(message.contains("3221225477"), "{message}");
}

// describe('power actions')

#[tokio::test]
async fn runs_shutdown_exe_with_the_documented_switches_and_sleeps_through_set_suspend_state() {
    let calls = Calls::default();
    let sleeps = Arc::new(AtomicUsize::new(0));
    let io = PowerActionIo {
        run: runner(result(0, "", ""), &calls),
        ..sleeper(result(0, "", ""), &sleeps)
    };
    for action in [
        MachinePowerAction::Shutdown,
        MachinePowerAction::Restart,
        MachinePowerAction::Hibernate,
        MachinePowerAction::Sleep,
    ] {
        power_action(action, &Logger::silent(), Some(&io))
            .await
            .expect("the action is done");
    }
    let expected: [&[&str]; 3] = [
        &["shutdown.exe", "/s", "/t", "0"],
        &["shutdown.exe", "/r", "/t", "0"],
        &["shutdown.exe", "/h"],
    ];
    assert_eq!(*calls.lock(), expected);
    assert_eq!(sleeps.load(Ordering::SeqCst), 1);
    assert_eq!(SHUTDOWN_ARGS.hibernate, ["/h"]);
}

#[tokio::test]
async fn reports_a_failed_command_with_its_first_output_line() {
    let io = PowerActionIo {
        run: runner(
            result(1, "", "Hibernation is not enabled.\r\nmore"),
            &Calls::default(),
        ),
        ..sleeper(
            result(1, "", "SetSuspendState returned false"),
            &Arc::default(),
        )
    };
    let log = Logger::silent();
    let message = error_text(power_action(MachinePowerAction::Hibernate, &log, Some(&io)).await);
    let start = message.find("Could not hibernate").expect("the sentence");
    assert!(
        message[start..].contains("Hibernation is not enabled"),
        "{message}"
    );
    assert!(!message.contains("more"), "{message}");
    let message = error_text(power_action(MachinePowerAction::Sleep, &log, Some(&io)).await);
    assert!(
        message.contains("Could not put the computer to sleep: SetSuspendState"),
        "{message}"
    );
}

/// Not in the TypeScript tests: the shape PowerShell really writes a thrown error to a pipe in.
#[tokio::test]
async fn takes_the_message_out_of_powershells_clixml_errors() {
    let clixml = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" \
        xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">\
        <S S=\"Error\">SetSuspendState &lt;returned&gt; false_x000D__x000A_</S>\
        <S S=\"Error\">At line:7 char:17_x000D__x000A_</S></Objs>";
    let io = sleeper(result(1, "", clixml), &Arc::default());
    let outcome = power_action(MachinePowerAction::Sleep, &Logger::silent(), Some(&io)).await;
    assert_eq!(
        error_text(outcome),
        "Could not put the computer to sleep: SetSuspendState <returned> false"
    );
}

// describe('startSleep')

type Spawned = Arc<Mutex<Vec<(String, Vec<String>, SleepSpawnOptions)>>>;

/// A helper process the test ends itself.
struct FakeHelper {
    spawn: SleepSpawnFn,
    stderr: DuplexStream,
    exit: oneshot::Sender<Option<i32>>,
    spawned: Spawned,
}

fn fake_spawn() -> FakeHelper {
    let (stderr, pipe) = tokio::io::duplex(1024);
    let (exit, exited) = oneshot::channel::<Option<i32>>();
    let child = Mutex::new(Some(SleepChild {
        stderr: Some(Box::new(pipe)),
        exit: Box::pin(async move { exited.await.map_err(std::io::Error::other) }),
    }));
    let spawned = Spawned::default();
    FakeHelper {
        stderr,
        exit,
        spawned: spawned.clone(),
        spawn: Arc::new(move |file: &str, args: &[String], options| {
            spawned
                .lock()
                .push((file.to_string(), args.to_vec(), options));
            Ok(child.lock().take().expect("started once"))
        }),
    }
}

#[tokio::test]
async fn reports_an_immediate_non_zero_exit_with_its_stderr_so_power_action_still_fails() {
    let mut f = fake_spawn();
    let pending = start_sleep(SleepIo {
        spawn: f.spawn,
        on_suspend: None,
        grace_ms: Some(5_000),
    });
    f.stderr
        .write_all(b"SetSuspendState returned false\r\nAt line:3")
        .await
        .expect("the error text");
    f.exit.send(Some(1)).expect("the exit");
    drop(f.stderr);
    let ended = pending.await;
    assert_eq!(ended.code, 1);
    assert!(ended.stderr.starts_with("SetSuspendState returned false"));
    {
        let spawned = f.spawned.lock();
        assert_eq!(spawned.len(), 1);
        let (file, args, options) = &spawned[0];
        assert_eq!(file, "powershell.exe");
        assert!(args.iter().any(|arg| arg == "-EncodedCommand"));
        assert!(options.windows_hide);
        assert!(options.detached);
        // NOT-PORTED: the original also counted unref() calls (notes/not-ported/core_system_1.md).
    }
    let io = sleeper(ended, &Arc::default());
    let message =
        error_text(power_action(MachinePowerAction::Sleep, &Logger::silent(), Some(&io)).await);
    assert!(
        message.contains("Could not put the computer to sleep: SetSuspendState returned false"),
        "{message}"
    );
}

#[tokio::test]
async fn resolves_as_success_when_the_helper_is_still_blocked_in_set_suspend_state_after_the_grace_window(
) {
    let f = fake_spawn();
    let started = std::time::Instant::now();
    let ended = start_sleep(SleepIo {
        spawn: f.spawn,
        on_suspend: None,
        grace_ms: Some(40),
    })
    .await;
    assert_eq!(ended, result(0, "", ""));
    assert!(started.elapsed() >= Duration::from_millis(30));
    // A late exit after resume (even a non-zero one from a killed shell) changes nothing.
    let _ = f.exit.send(None);
    let io = sleeper(ended, &Arc::default());
    power_action(MachinePowerAction::Sleep, &Logger::silent(), Some(&io))
        .await
        .expect("the sleep worked");
}

#[tokio::test]
async fn resolves_at_once_on_the_suspend_signal_and_unsubscribes_from_it_when_settled() {
    let f = fake_spawn();
    let suspend: Arc<Mutex<Option<SuspendCallback>>> = Arc::default();
    let unsubscribed = Arc::new(AtomicUsize::new(0));
    let pending = start_sleep(SleepIo {
        spawn: f.spawn,
        grace_ms: Some(5_000),
        on_suspend: Some({
            let (suspend, unsubscribed) = (suspend.clone(), unsubscribed.clone());
            Arc::new(move |callback| {
                *suspend.lock() = Some(callback);
                let unsubscribed = unsubscribed.clone();
                Box::new(move || {
                    unsubscribed.fetch_add(1, Ordering::SeqCst);
                })
            })
        }),
    });
    let callback = suspend.lock().take().expect("subscribed by the call");
    callback();
    assert_eq!(pending.await, result(0, "", ""));
    assert_eq!(unsubscribed.load(Ordering::SeqCst), 1);

    let g = fake_spawn();
    let off = Arc::new(AtomicUsize::new(0));
    let early = start_sleep(SleepIo {
        spawn: g.spawn,
        grace_ms: Some(5_000),
        on_suspend: Some({
            let off = off.clone();
            Arc::new(move |_callback| {
                let off = off.clone();
                Box::new(move || {
                    off.fetch_add(1, Ordering::SeqCst);
                })
            })
        }),
    });
    g.exit.send(Some(1)).expect("the exit");
    drop(g.stderr);
    assert_eq!(early.await.code, 1);
    assert_eq!(off.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn turns_a_spawn_failure_into_a_failed_result_instead_of_throwing() {
    let ended = start_sleep(SleepIo {
        spawn: Arc::new(|_file: &str, _args: &[String], _options| anyhow::bail!("spawn ENOENT")),
        on_suspend: None,
        grace_ms: None,
    })
    .await;
    assert_eq!(ended.code, 1);
    assert_eq!(ended.stderr, "spawn ENOENT");
}

// describe.skipIf(!onWindows)('battery and power mode on this machine')

#[cfg(windows)]
#[tokio::test]
async fn reads_a_well_formed_battery_status_and_power_mode() {
    use super::power::{read_battery, read_power_mode};
    use super::ps_worker::{create_ps_worker, PsWorkerOptions};

    let worker = create_ps_worker(PsWorkerOptions {
        log: Logger::silent(),
        init: None,
        exe: None,
        idle_ms: None,
        keep_warm: None,
    });
    let started = std::time::Instant::now();
    let battery = read_battery(&worker, None)
        .await
        .expect("a battery read")
        .expect("a battery status");
    let battery_ms = started.elapsed().as_millis();
    assert!((0.0..=100.0).contains(&battery.percent));

    let started = std::time::Instant::now();
    let mode = read_power_mode(&worker, None)
        .await
        .expect("a power mode read");
    let mode_ms = started.elapsed().as_millis();
    println!("[power] battery {battery:?} in {battery_ms} ms; mode {mode:?} in {mode_ms} ms");
    worker.dispose();
}
