//! Wake with the Xbox button (Settings > System; scripts.rs): while the setting is on, the Xbox devices whose wake
//! setting Windows lets change are allowed to wake the PC, in one administrator step; turning it off allows them no
//! longer (only those PlayOut allowed). The step runs when the setting is turned on, and at a start where an Xbox
//! device it has not tried yet (one plugged in since, or one a driver update reset) is not allowed to wake the PC; a
//! device Windows would not allow is not asked for again at every start, only when the setting is turned on again. A
//! declined prompt is not asked again until the setting is switched again.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexSet;
use parking_lot::Mutex;
use playout_shared::controller_wake::{ControllerWakeStatus, ControllerWakeStep};
use playout_shared::types::PlayOutEvent;
use serde::Serialize;
use serde_json::Value;
use tokio::runtime::Handle;

use crate::controller_wake::scripts::{apply_script, parse_ledger, revert_script, xbox_devices};
use crate::events::EventBus;
use crate::logger::Logger;

/// What the probe reads (no elevation): every device of each powercfg list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WakeProbe {
    pub capable: Vec<String>,
    pub armed: Vec<String>,
    pub programmable: Vec<String>,
    pub adapter: bool,
}

/// Where the service reports its status (TS `events: { emit('controller-wake:status', payload) }`): the event bus.
pub trait ControllerWakeEvents: Send + Sync {
    fn emit(&self, status: ControllerWakeStatus);
}

impl ControllerWakeEvents for EventBus {
    fn emit(&self, status: ControllerWakeStatus) {
        EventBus::emit(self, PlayOutEvent::ControllerWakeStatus(status));
    }
}

pub struct ControllerWakeDeps {
    pub log: Logger,
    pub user_data: PathBuf,
    /// The setting (system.controllerWake).
    pub enabled: Box<dyn Fn() -> bool + Send + Sync>,
    /// Reads the wake lists (None when they cannot be read).
    pub probe: Box<dyn Fn() -> BoxFuture<'static, anyhow::Result<Option<WakeProbe>>> + Send + Sync>,
    /// Runs a PowerShell script elevated; its exit code (1223: declined).
    pub run_elevated_script:
        Box<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<Option<i32>>> + Send + Sync>,
    pub events: Arc<dyn ControllerWakeEvents>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct State {
    /// The last prompt was declined: not asked again until the setting is switched again.
    declined: bool,
    /// Windows did not make every change of the last step.
    failed: bool,
    /// Devices the setting tried to allow since it was turned on (not tried again at a start).
    tried: Vec<String>,
}

/// TS `NO_STATE`.
fn no_state() -> State {
    State::default()
}

/// The exit code of a step, as the log lines write it (`code ?? 'none'`).
fn exit_text(code: Option<i32>) -> String {
    code.map_or_else(|| "none".to_string(), |c| c.to_string())
}

/// `list.join(', ') || 'every device'`.
fn names_or_every(names: &[String]) -> String {
    let joined = names.join(", ");
    if joined.is_empty() {
        "every device".to_string()
    } else {
        joined
    }
}

struct Inner {
    deps: ControllerWakeDeps,
    dir: PathBuf,
    ledger_file: PathBuf,
    state_file: PathBuf,
    working: AtomicBool,
    last_enabled: Mutex<Option<bool>>,
    /// The last step queued: steps run one after the other, in the order they were asked for.
    queue: Mutex<Shared<BoxFuture<'static, ()>>>,
    /// The runtime the service was created on: a settings change may come from a thread outside it.
    runtime: Option<Handle>,
}

/// Cloning gives another handle on the same service.
#[derive(Clone)]
pub struct ControllerWakeService {
    inner: Arc<Inner>,
}

pub fn create_controller_wake_service(deps: ControllerWakeDeps) -> ControllerWakeService {
    let dir = deps.user_data.join("controller-wake");
    ControllerWakeService {
        inner: Arc::new(Inner {
            ledger_file: dir.join("ledger.json"),
            state_file: dir.join("state.json"),
            dir,
            deps,
            working: AtomicBool::new(false),
            last_enabled: Mutex::new(None),
            queue: Mutex::new(futures::future::ready(()).boxed().shared()),
            runtime: Handle::try_current().ok(),
        }),
    }
}

impl Inner {
    async fn read_ledger(&self) -> Vec<String> {
        // Node's 'utf8' replaces bytes that are not UTF-8: one bad name never loses the rest of the ledger.
        match tokio::fs::read(&self.ledger_file).await {
            Ok(bytes) => parse_ledger(&String::from_utf8_lossy(&bytes)).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    async fn write_ledger(&self, devices: &[String]) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        if !devices.is_empty() {
            let text = serde_json::json!({ "devices": devices }).to_string();
            tokio::fs::write(&self.ledger_file, text).await?;
        } else {
            // fs.rm with force: a file that is not there is no error.
            match tokio::fs::remove_file(&self.ledger_file).await {
                Ok(()) => {}
                Err(err) if crate::util::fs::is_missing(&err) => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    async fn read_state(&self) -> State {
        let Ok(bytes) = tokio::fs::read(&self.state_file).await else {
            return no_state();
        };
        let Ok(raw) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) else {
            return no_state();
        };
        State {
            declined: raw.get("declined") == Some(&Value::Bool(true)),
            failed: raw.get("failed") == Some(&Value::Bool(true)),
            tried: raw
                .get("tried")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    async fn write_state(&self, state: &State) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        tokio::fs::write(&self.state_file, serde_json::to_string(state)?).await?;
        Ok(())
    }

    async fn status(&self) -> ControllerWakeStatus {
        let (p, state) = tokio::join!(
            // A probe that fails reads as lists that could not be read.
            async { (self.deps.probe)().await.unwrap_or(None) },
            self.read_state()
        );
        let readable = p.is_some();
        let p = p.unwrap_or_default();
        ControllerWakeStatus {
            enabled: (self.deps.enabled)(),
            capable: xbox_devices(&p.capable),
            armed: xbox_devices(&p.armed),
            programmable: xbox_devices(&p.programmable),
            readable,
            adapter: p.adapter,
            step: if self.working.load(Ordering::SeqCst) {
                ControllerWakeStep::Working
            } else if state.declined {
                ControllerWakeStep::Declined
            } else if state.failed {
                ControllerWakeStep::Failed
            } else {
                ControllerWakeStep::Idle
            },
        }
    }

    async fn report(&self) {
        self.deps.events.emit(self.status().await);
    }

    async fn elevated(&self, script: String) -> anyhow::Result<Option<i32>> {
        self.working.store(true, Ordering::SeqCst);
        self.report().await;
        let result = (self.deps.run_elevated_script)(script).await;
        self.working.store(false, Ordering::SeqCst);
        result
    }

    /// `asked`: the user just turned the setting on (every device is tried, even after a declined prompt).
    async fn apply(&self, asked: bool) -> anyhow::Result<()> {
        let log = &self.deps.log;
        if !(self.deps.enabled)() {
            return Ok(());
        }
        let state = if asked {
            no_state()
        } else {
            self.read_state().await
        };
        if state.declined {
            return Ok(());
        }
        let Some(p) = (self.deps.probe)().await? else {
            log.warn("controller wake: the wake device lists could not be read");
            if asked {
                self.write_state(&state).await?;
            }
            self.report().await;
            return Ok(());
        };
        let off: Vec<String> = xbox_devices(&p.programmable)
            .into_iter()
            .filter(|name| !p.armed.contains(name))
            .collect();
        let targets: Vec<String> = off
            .iter()
            .filter(|name| !state.tried.contains(name))
            .cloned()
            .collect();
        if targets.is_empty() {
            if asked {
                self.write_state(&state).await?;
            }
            let armed = xbox_devices(&p.armed);
            log.info(if !armed.is_empty() {
                format!("controller wake: on for {}", armed.join(", "))
            } else if !off.is_empty() {
                format!(
                    "controller wake: Windows did not allow {} earlier; tried again when the setting is turned on",
                    off.join(", ")
                )
            } else {
                format!(
                    "controller wake: no Xbox device can wake this PC{}",
                    if p.adapter {
                        ""
                    } else {
                        " (no Xbox Wireless Adapter plugged in)"
                    }
                )
            });
            self.report().await;
            return Ok(());
        }
        tokio::fs::create_dir_all(&self.dir).await?;
        let prior = self.read_ledger().await;
        let code = self
            .elevated(apply_script(
                &self.ledger_file.to_string_lossy(),
                &prior,
                &targets,
            ))
            .await?;
        if code == Some(1223) {
            self.write_state(&State {
                declined: true,
                ..state
            })
            .await?;
            log.info(
                "controller wake: administrator approval declined; asked again when the setting is turned on",
            );
            self.report().await;
            return Ok(());
        }
        // What Windows did, read back (an exit code alone does not say a device is allowed).
        let after = (self.deps.probe)().await?;
        let not_allowed: Vec<String> = match &after {
            Some(after) => targets
                .iter()
                .filter(|name| !after.armed.contains(name))
                .cloned()
                .collect(),
            None => targets.clone(),
        };
        let tried: Vec<String> = state
            .tried
            .iter()
            .chain(targets.iter())
            .cloned()
            .collect::<IndexSet<String>>()
            .into_iter()
            .collect();
        let failed = code != Some(0) || !not_allowed.is_empty();
        self.write_state(&State {
            declined: false,
            failed,
            tried,
        })
        .await?;
        if failed {
            log.warn(format!(
                "controller wake: Windows did not allow {} (exit {}); tried again when the setting is turned on",
                names_or_every(&not_allowed),
                exit_text(code)
            ));
        } else {
            log.info(format!("controller wake: on for {}", targets.join(", ")));
        }
        self.report().await;
        Ok(())
    }

    /// `asked`: the user just turned the setting off (asked even after a declined prompt).
    async fn revert(&self, asked: bool) -> anyhow::Result<()> {
        let log = &self.deps.log;
        if (self.deps.enabled)() {
            return Ok(());
        }
        let devices = self.read_ledger().await;
        let state = if asked {
            no_state()
        } else {
            self.read_state().await
        };
        if devices.is_empty() {
            if asked || state.declined || state.failed || !state.tried.is_empty() {
                self.write_state(&no_state()).await?;
                self.report().await;
            }
            return Ok(());
        }
        // A declined or failed undo is not asked again at every start, only when the setting is switched again.
        if state.declined || state.failed {
            return Ok(());
        }
        let p = (self.deps.probe)().await?;
        // A device that is not plugged in stays allowed (its own setting); it stays in the ledger and is turned off
        // once it is back. With the lists unknown, the step decides from its own reading.
        let to_turn_off: Vec<String> = match &p {
            Some(p) => devices
                .iter()
                .filter(|name| p.armed.contains(name))
                .cloned()
                .collect(),
            None => devices.clone(),
        };
        let present = |name: &String| -> bool {
            p.as_ref()
                .is_some_and(|p| p.programmable.contains(name) || p.armed.contains(name))
        };
        if to_turn_off.is_empty() {
            let kept: Vec<String> = devices
                .iter()
                .filter(|name| !present(name))
                .cloned()
                .collect();
            self.write_ledger(&kept).await?;
            self.write_state(&no_state()).await?;
            self.report().await;
            return Ok(());
        }
        let code = self.elevated(revert_script(&to_turn_off)).await?;
        if code == Some(1223) {
            self.write_state(&State {
                declined: true,
                ..state
            })
            .await?;
            log.info(
                "controller wake: turning wake off was declined; asked again when the setting is turned off",
            );
            self.report().await;
            return Ok(());
        }
        let after = (self.deps.probe)().await?;
        // Kept: devices still allowed (tried again at the next start) and devices not plugged in.
        let kept: Vec<String> = match &after {
            Some(after) => devices
                .iter()
                .filter(|name| {
                    after.armed.contains(name)
                        || !(after.programmable.contains(name) || after.armed.contains(name))
                })
                .cloned()
                .collect(),
            None => devices.clone(),
        };
        let still_on: Vec<String> = match &after {
            Some(after) => kept
                .iter()
                .filter(|name| after.armed.contains(name))
                .cloned()
                .collect(),
            None => to_turn_off.clone(),
        };
        self.write_ledger(&kept).await?;
        let failed = code != Some(0) || !still_on.is_empty();
        self.write_state(&State {
            failed,
            ..no_state()
        })
        .await?;
        if failed {
            log.warn(format!(
                "controller wake: wake could not be turned off for {} (exit {}); tried again when the setting is switched on and off",
                names_or_every(&still_on),
                exit_text(code)
            ));
        } else {
            log.info(format!(
                "controller wake: off for {}",
                to_turn_off.join(", ")
            ));
        }
        self.report().await;
        Ok(())
    }
}

impl ControllerWakeService {
    /// Queues `task` behind the steps already asked for (TS `run`), and starts it.
    fn run(&self, task: BoxFuture<'static, ()>) {
        let next = {
            let mut queue = self.inner.queue.lock();
            let previous = queue.clone();
            let log = self.inner.deps.log.clone();
            let next = async move {
                previous.await;
                // The steps behind it still run.
                crate::main_process::log_panic(log, task).await;
            }
            .boxed()
            .shared();
            *queue = next.clone();
            next
        };
        let runtime = Handle::try_current()
            .ok()
            .or_else(|| self.inner.runtime.clone());
        match runtime {
            Some(handle) => {
                handle.spawn(next);
            }
            // Without any runtime nothing can run it now: it runs ahead of the next step queued from inside one.
            None => self
                .inner
                .deps
                .log
                .warn("controller wake: no async runtime to run the step on"),
        }
    }

    fn sync_with(&self, initial: bool) {
        let on = (self.inner.deps.enabled)();
        let changed = {
            let mut last = self.inner.last_enabled.lock();
            let changed = last.is_some_and(|last| last != on);
            *last = Some(on);
            changed
        };
        if !initial && !changed {
            return;
        }
        let inner = Arc::clone(&self.inner);
        self.run(
            async move {
                let result = if on {
                    inner.apply(changed).await
                } else {
                    inner.revert(changed).await
                };
                if let Err(err) = result {
                    inner.deps.log.warn(format!("controller wake: {err:#}"));
                }
            }
            .boxed(),
        );
    }

    pub fn start(&self) {
        self.sync_with(true);
    }

    /// The setting changed.
    pub fn sync(&self) {
        self.sync_with(false);
    }

    /// The wake lists read now.
    pub async fn status(&self) -> ControllerWakeStatus {
        self.inner.status().await
    }

    /// Test seam: every step asked for so far has run (the TS tests waited on timers instead).
    #[cfg(test)]
    pub(crate) async fn idle(&self) {
        let tail = self.inner.queue.lock().clone();
        tail.await;
    }
}
