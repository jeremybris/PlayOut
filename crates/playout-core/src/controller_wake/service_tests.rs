use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::FutureExt;
use indexmap::IndexSet;
use parking_lot::Mutex;
use playout_shared::controller_wake::{ControllerWakeStatus, ControllerWakeStep};

use super::scripts::{apply_script, parse_device_list, parse_ledger, revert_script, xbox_devices};
use super::service::{
    create_controller_wake_service, ControllerWakeDeps, ControllerWakeEvents,
    ControllerWakeService, WakeProbe,
};
use crate::logger::Logger;

const ADAPTER: &str = "Xbox Wireless Adapter for Windows";

fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

// --- controller wake scripts ---

#[test]
fn reads_powercfg_lists_and_keeps_the_xbox_devices() {
    assert_eq!(
        parse_device_list("HID Keyboard Device\r\n\r\nNONE\r\nXbox Controller (001)\r\n"),
        strings(&["HID Keyboard Device", "Xbox Controller (001)"])
    );
    assert_eq!(
        xbox_devices(&["HID mouse", ADAPTER, ADAPTER, "XBOX Synthetic Gamepad Bus"]),
        strings(&[ADAPTER, "XBOX Synthetic Gamepad Bus"])
    );
}

#[test]
fn allows_only_xbox_devices_not_allowed_yet_and_records_them_turns_off_only_those_it_recorded() {
    let apply = apply_script("C:\\Users\\me\\ledger.json", &["Earlier 'one'"], &[ADAPTER]);
    assert!(apply.contains("powercfg -devicequery wake_programmable"));
    assert!(apply.contains(&format!("foreach ($name in @('{ADAPTER}'))")));
    assert!(apply.contains("-notmatch 'xbox'"));
    assert!(apply.contains("if ($armed -contains $name) { continue }"));
    assert!(apply.contains("powercfg -deviceenablewake $name"));
    // The prior names are quoted (a quote in a name is doubled).
    assert!(apply.contains("[void]$devices.Add('Earlier ''one''')"));
    let revert = revert_script(&[ADAPTER]);
    assert!(revert.contains(&format!("powercfg -devicedisablewake '{ADAPTER}'")));
    assert!(!revert.contains("deviceenablewake"));
}

#[test]
fn reads_a_ledger_dropping_anything_odd() {
    assert_eq!(
        parse_ledger(&format!(r#"{{"devices":["{ADAPTER}","",5,"{ADAPTER}"]}}"#)),
        Some(strings(&[ADAPTER]))
    );
    assert_eq!(
        parse_ledger(&format!(r#"{{"devices":"{ADAPTER}"}}"#)),
        Some(strings(&[ADAPTER]))
    );
    assert_eq!(parse_ledger("not json"), None);
}

// --- controller wake service ---

struct HarnessState {
    on: bool,
    probe: WakeProbe,
    code: Option<i32>,
    refuse: Vec<String>,
}

struct Emitted(Arc<Mutex<Vec<ControllerWakeStatus>>>);

impl ControllerWakeEvents for Emitted {
    fn emit(&self, status: ControllerWakeStatus) {
        self.0.lock().push(status);
    }
}

struct Harness {
    state: Arc<Mutex<HarnessState>>,
    scripts: Arc<Mutex<Vec<String>>>,
    emitted: Arc<Mutex<Vec<ControllerWakeStatus>>>,
    service: ControllerWakeService,
}

impl Harness {
    async fn settle(&self) {
        self.service.idle().await;
    }

    fn scripts(&self) -> Vec<String> {
        self.scripts.lock().clone()
    }

    fn last_emitted(&self) -> ControllerWakeStatus {
        self.emitted
            .lock()
            .last()
            .cloned()
            .expect("a status was emitted")
    }
}

/// A fake elevated step: allows (or turns off) what its script names, as Windows would, unless refused.
fn setup(dir: &Path, probe: WakeProbe, code: Option<i32>) -> Harness {
    let state = Arc::new(Mutex::new(HarnessState {
        on: false,
        probe,
        code,
        refuse: Vec::new(),
    }));
    let scripts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let emitted: Arc<Mutex<Vec<ControllerWakeStatus>>> = Arc::new(Mutex::new(Vec::new()));
    let dir: PathBuf = dir.to_path_buf();
    let service = create_controller_wake_service(ControllerWakeDeps {
        log: Logger::silent(),
        user_data: dir.clone(),
        enabled: Box::new({
            let state = Arc::clone(&state);
            move || state.lock().on
        }),
        probe: Box::new({
            let state = Arc::clone(&state);
            move || {
                let probe = state.lock().probe.clone();
                async move { Ok(Some(probe)) }.boxed()
            }
        }),
        run_elevated_script: Box::new({
            let state = Arc::clone(&state);
            let scripts = Arc::clone(&scripts);
            move |script: String| {
                let state = Arc::clone(&state);
                let scripts = Arc::clone(&scripts);
                let dir = dir.clone();
                async move {
                    scripts.lock().push(script.clone());
                    let mut state = state.lock();
                    if state.code != Some(0) {
                        return Ok(state.code);
                    }
                    let names: Vec<String> = xbox_devices(&state.probe.programmable)
                        .into_iter()
                        .filter(|n| script.contains(&format!("'{n}'")))
                        .collect();
                    if script.contains("deviceenablewake") {
                        let allowed: Vec<String> = names
                            .into_iter()
                            .filter(|n| !state.refuse.contains(n))
                            .collect();
                        state.probe.armed = state
                            .probe
                            .armed
                            .iter()
                            .chain(allowed.iter())
                            .cloned()
                            .collect::<IndexSet<String>>()
                            .into_iter()
                            .collect();
                        std::fs::create_dir_all(dir.join("controller-wake")).unwrap();
                        std::fs::write(
                            dir.join("controller-wake").join("ledger.json"),
                            serde_json::json!({ "devices": allowed }).to_string(),
                        )
                        .unwrap();
                    } else {
                        state.probe.armed.retain(|n| !names.contains(n));
                    }
                    Ok(Some(0))
                }
                .boxed()
            }
        }),
        events: Arc::new(Emitted(Arc::clone(&emitted))),
    });
    Harness {
        state,
        scripts,
        emitted,
        service,
    }
}

fn probe() -> WakeProbe {
    WakeProbe {
        capable: strings(&[ADAPTER]),
        armed: Vec::new(),
        programmable: strings(&[ADAPTER]),
        adapter: true,
    }
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("controller-wake-")
        .tempdir()
        .unwrap()
}

#[tokio::test]
async fn is_off_by_default_nothing_is_asked_at_start() {
    let dir = temp_dir();
    let h = setup(dir.path(), probe(), Some(0));
    h.service.start();
    h.settle().await;
    assert!(h.scripts().is_empty());
}

#[tokio::test]
async fn turned_on_allows_the_xbox_devices_once_turned_off_turns_off_only_what_it_allowed() {
    let dir = temp_dir();
    let h = setup(
        dir.path(),
        WakeProbe {
            capable: strings(&[ADAPTER, "HID Keyboard Device"]),
            armed: strings(&["HID Keyboard Device"]),
            programmable: strings(&[ADAPTER, "HID Keyboard Device"]),
            ..probe()
        },
        Some(0),
    );
    h.service.start();
    h.settle().await;
    h.state.lock().on = true;
    h.service.sync();
    h.settle().await;
    assert_eq!(h.scripts().len(), 1);
    assert!(h.scripts()[0].contains("deviceenablewake"));
    let last = h.last_emitted();
    assert_eq!(last.step, ControllerWakeStep::Idle);
    assert_eq!(last.armed, strings(&[ADAPTER]));
    // Allowed now: a start asks nothing.
    h.service.start();
    h.settle().await;
    assert_eq!(h.scripts().len(), 1);
    h.state.lock().on = false;
    h.service.sync();
    h.settle().await;
    assert_eq!(h.scripts().len(), 2);
    assert!(h.scripts()[1].contains(&format!("devicedisablewake '{ADAPTER}'")));
    assert!(!h.scripts()[1].contains("HID Keyboard Device"));
    assert_eq!(
        h.state.lock().probe.armed,
        strings(&["HID Keyboard Device"])
    );
}

#[tokio::test]
async fn a_device_windows_does_not_allow_is_not_asked_for_again_at_every_start_only_when_turned_on_again(
) {
    let dir = temp_dir();
    let h = setup(dir.path(), probe(), Some(0));
    h.state.lock().refuse = strings(&[ADAPTER]);
    h.state.lock().on = true;
    h.service.start();
    h.settle().await;
    assert_eq!(h.scripts().len(), 1);
    assert_eq!(h.last_emitted().step, ControllerWakeStep::Failed);
    h.service.start();
    h.settle().await;
    assert_eq!(h.scripts().len(), 1);
    h.state.lock().on = false;
    h.service.sync();
    h.settle().await;
    h.state.lock().on = true;
    h.service.sync();
    h.settle().await;
    assert_eq!(h.scripts().len(), 2);
}

#[tokio::test]
async fn asks_nothing_when_no_xbox_device_can_wake_the_pc() {
    let dir = temp_dir();
    let h = setup(
        dir.path(),
        WakeProbe {
            capable: strings(&["HID Keyboard Device"]),
            programmable: strings(&["HID Keyboard Device"]),
            adapter: false,
            ..probe()
        },
        Some(0),
    );
    h.service.start();
    h.state.lock().on = true;
    h.service.sync();
    h.settle().await;
    assert!(h.scripts().is_empty());
    let last = h.last_emitted();
    assert!(last.enabled);
    assert!(last.capable.is_empty());
    assert!(!last.adapter);
}

#[tokio::test]
async fn a_declined_prompt_is_kept_across_starts_and_not_asked_again_until_turned_on_again() {
    let dir = temp_dir();
    let h = setup(dir.path(), probe(), Some(1223));
    h.service.start();
    h.state.lock().on = true;
    h.service.sync();
    h.settle().await;
    assert_eq!(h.last_emitted().step, ControllerWakeStep::Declined);
    let again = setup(dir.path(), probe(), Some(1223));
    again.state.lock().on = true;
    again.service.start();
    again.settle().await;
    assert!(again.scripts().is_empty());
    assert_eq!(
        again.service.status().await.step,
        ControllerWakeStep::Declined
    );
}

#[tokio::test]
async fn turned_off_while_a_device_is_unplugged_asks_nothing_and_keeps_it_to_turn_it_off_once_it_is_back(
) {
    let dir = temp_dir();
    let h = setup(dir.path(), probe(), Some(0));
    h.state.lock().on = true;
    h.service.start();
    h.settle().await;
    h.state.lock().probe = WakeProbe {
        capable: Vec::new(),
        armed: Vec::new(),
        programmable: Vec::new(),
        ..probe()
    };
    h.state.lock().on = false;
    h.service.sync();
    h.settle().await;
    assert_eq!(h.scripts().len(), 1);
    assert_eq!(
        parse_ledger(
            &std::fs::read_to_string(dir.path().join("controller-wake").join("ledger.json"))
                .unwrap()
        ),
        Some(strings(&[ADAPTER]))
    );
    h.state.lock().probe = WakeProbe {
        armed: strings(&[ADAPTER]),
        ..probe()
    };
    h.service.start();
    h.settle().await;
    assert!(h
        .scripts()
        .last()
        .expect("a script ran")
        .contains(&format!("devicedisablewake '{ADAPTER}'")));
}

// Not in the TS tests (JavaScript has one thread): a settings change that comes from a thread outside the runtime
// still runs its step.
#[tokio::test]
async fn a_change_from_a_thread_outside_the_runtime_still_runs() {
    let dir = temp_dir();
    let h = setup(dir.path(), probe(), Some(0));
    h.service.start();
    h.settle().await;
    h.state.lock().on = true;
    let service = h.service.clone();
    std::thread::spawn(move || service.sync()).join().unwrap();
    // Waits on the fake step alone: idle() would run the queue itself.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while h.scripts().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the step ran");
    h.settle().await;
    assert_eq!(h.last_emitted().step, ControllerWakeStep::Idle);
}
