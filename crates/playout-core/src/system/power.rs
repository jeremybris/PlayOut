use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::future::{ready, BoxFuture};
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::{PowerAction, PowerMode, SystemStatusBattery};
use regex::Regex;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::oneshot;

use super::perf::js_round;
use super::powershell::{
    as_array, exec_file, node_exit_code, power_shell_args, spawn_error_text, EXEC_FILE_MAX_BUFFER,
};
use super::ps_worker::{PsRunOptions, PsRunner};
use crate::host::{host, HostEvent, Unsubscribe};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::text::js_trim;

pub type BatteryStatus = SystemStatusBattery;

/// A machine without a battery (desktop): the UI hides the battery indicator.
pub const NO_BATTERY: BatteryStatus = BatteryStatus {
    present: false,
    percent: 0.0,
    charging: false,
};

// ---------------------------------------------------------------------------
// Battery (docs/research/electron-stack.md section 6.1)
// ---------------------------------------------------------------------------

/// Win32_Battery gives the percentage; root/wmi BatteryStatus.PowerOnline is the reliable "plugged in" flag.
/// Win32_Battery.BatteryStatus alone reports 2 ("on AC") even while the battery is full and idle, so it is only
/// the fallback when the root/wmi class is missing.
const BATTERY_SCRIPT: &str = r#"
$b = @(Get-CimInstance Win32_Battery -ErrorAction SilentlyContinue | Select-Object BatteryStatus, EstimatedChargeRemaining)
$s = @(Get-CimInstance -Namespace root/wmi -ClassName BatteryStatus -ErrorAction SilentlyContinue | Select-Object PowerOnline, Charging)
@{ battery = $b; status = $s }
"#;

/// Win32_Battery.BatteryStatus values that mean external power is connected.
const PLUGGED_IN_STATUSES: [f64; 6] = [2.0, 3.0, 6.0, 7.0, 8.0, 9.0];

fn objects(value: Option<&Value>) -> Vec<&Value> {
    as_array(value)
        .into_iter()
        .filter(|item| item.is_object() || item.is_array())
        .collect()
}

/// `None` means "probe failed" (unknown); `present: false` means the machine has no battery.
pub fn parse_battery(raw: &Value) -> Option<BatteryStatus> {
    if !raw.is_object() && !raw.is_array() {
        return None;
    }
    let batteries = objects(raw.get("battery"));
    if batteries.is_empty() {
        return Some(NO_BATTERY);
    }
    let percents: Vec<f64> = batteries
        .iter()
        .filter_map(|b| b.get("EstimatedChargeRemaining")?.as_f64())
        .filter(|p| p.is_finite())
        .collect();
    // Several packs (docks, dual-battery laptops) report individually; the average is what Windows shows.
    let percent = if percents.is_empty() {
        0.0
    } else {
        js_round(percents.iter().sum::<f64>() / percents.len() as f64)
    };
    let statuses = objects(raw.get("status"));
    let flag = |s: &Value, name: &str| s.get(name).and_then(Value::as_bool);
    let charging = if statuses.iter().any(|s| flag(s, "PowerOnline").is_some()) {
        statuses
            .iter()
            .any(|s| flag(s, "PowerOnline") == Some(true) || flag(s, "Charging") == Some(true))
    } else {
        batteries.iter().any(|b| {
            b.get("BatteryStatus")
                .and_then(Value::as_f64)
                .is_some_and(|status| PLUGGED_IN_STATUSES.contains(&status))
        })
    };
    Some(BatteryStatus {
        present: true,
        percent: percent.clamp(0.0, 100.0),
        charging,
    })
}

/// `timeout_ms`: default 5 s.
pub async fn read_battery(
    ps: &dyn PsRunner,
    timeout_ms: Option<u64>,
) -> anyhow::Result<Option<BatteryStatus>> {
    let options = PsRunOptions {
        timeout_ms: Some(timeout_ms.unwrap_or(5_000)),
    };
    Ok(parse_battery(&ps.run(BATTERY_SCRIPT, Some(options)).await?))
}

// ---------------------------------------------------------------------------
// Power mode: Windows 11 overlay schemes (docs/research/electron-stack.md section 6.7)
// ---------------------------------------------------------------------------

const fn overlay_guid(mode: PowerMode) -> &'static str {
    match mode {
        // Better Battery-life Overlay (OVERLAY_SCHEME_MIN)
        PowerMode::Efficiency => "961cc777-2547-4f9d-8174-7d86181b8a7a",
        // no overlay (OVERLAY_SCHEME_NONE)
        PowerMode::Balanced => "00000000-0000-0000-0000-000000000000",
        // Max Performance Overlay (OVERLAY_SCHEME_MAX)
        PowerMode::Performance => "ded574b5-45a0-4f42-8737-46345c09c238",
    }
}

/// "High Performance Overlay" (Better performance) is hidden in the Windows 11 UI but still a performance mode.
const HIGH_PERFORMANCE_OVERLAY: &str = "3af9b8d9-7c97-431d-ad78-34a8bfea439f";

/// The active overlay is kept separately for AC and DC; the one in force follows the current power source.
/// Reading the registry needs no admin, unlike `powercfg /getactiveoverlayscheme` (which this powercfg lacks).
const POWER_MODE_SCRIPT: &str = r#"
$p = Get-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes' -ErrorAction SilentlyContinue
$s = @(Get-CimInstance -Namespace root/wmi -ClassName BatteryStatus -ErrorAction SilentlyContinue | Select-Object PowerOnline)
$onBattery = ($s.Count -gt 0) -and -not ($s | Where-Object { $_.PowerOnline -eq $true })
@{
  ac = [string]$p.ActiveOverlayAcPowerScheme
  dc = [string]$p.ActiveOverlayDcPowerScheme
  onBattery = [bool]$onBattery
}
"#;

pub fn overlay_to_mode<'a>(guid: impl Into<Option<&'a str>>) -> Option<PowerMode> {
    let guid = js_trim(guid.into()?).to_lowercase();
    if guid == HIGH_PERFORMANCE_OVERLAY {
        return Some(PowerMode::Performance);
    }
    [
        PowerMode::Efficiency,
        PowerMode::Balanced,
        PowerMode::Performance,
    ]
    .into_iter()
    .find(|mode| overlay_guid(*mode) == guid)
}

pub fn parse_power_mode(raw: &Value) -> Option<PowerMode> {
    let text = |name: &str| raw.get(name).and_then(Value::as_str).unwrap_or_default();
    let (ac, dc) = (text("ac"), text("dc"));
    let on_battery = raw.get("onBattery") == Some(&Value::Bool(true));
    // Both values empty means this Windows has no overlay support (e.g. Windows 10 with classic plans only).
    let in_force = if (on_battery && !dc.is_empty()) || ac.is_empty() {
        dc
    } else {
        ac
    };
    overlay_to_mode(in_force)
}

/// `timeout_ms`: default 5 s.
pub async fn read_power_mode(
    ps: &dyn PsRunner,
    timeout_ms: Option<u64>,
) -> anyhow::Result<Option<PowerMode>> {
    let options = PsRunOptions {
        timeout_ms: Some(timeout_ms.unwrap_or(5_000)),
    };
    Ok(parse_power_mode(
        &ps.run(POWER_MODE_SCRIPT, Some(options)).await?,
    ))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs an executable with arguments (`(file, args, timeout_ms)`); injectable so tests never run shutdown.exe or
/// powercfg.exe. [`exec_command`] is the real one.
pub type CommandRunner =
    Arc<dyn Fn(&str, &[String], u64) -> BoxFuture<'static, CommandResult> + Send + Sync>;

/// Run an executable hidden. Never fails: a command that could not start, timed out or was killed is code 1.
pub async fn exec_command(file: &str, args: &[String], timeout_ms: u64) -> CommandResult {
    let result = exec_file(file, args, timeout_ms, EXEC_FILE_MAX_BUFFER).await;
    CommandResult {
        code: result.error.map_or(0, |error| error.code.unwrap_or(1)),
        stdout: result.stdout,
        stderr: result.stderr,
    }
}

/// [`exec_command`] as a [`CommandRunner`].
fn exec_command_runner() -> CommandRunner {
    Arc::new(|file: &str, args: &[String], timeout_ms: u64| {
        let (file, args) = (file.to_string(), args.to_vec());
        Box::pin(async move { exec_command(&file, &args, timeout_ms).await })
    })
}

pub fn overlay_args(mode: PowerMode) -> Vec<String> {
    vec![
        "/overlaysetactive".to_string(),
        overlay_guid(mode).to_string(),
    ]
}

/// The first line of what a command said.
fn first_line(text: &str) -> &str {
    js_trim(text).lines().next().unwrap_or_default()
}

/// What a command complained about: some tools (powercfg) print it on stdout.
fn complaint(result: &CommandResult) -> &str {
    first_line(if result.stderr.is_empty() {
        &result.stdout
    } else {
        &result.stderr
    })
}

/// `powercfg /overlaysetactive <guid>` is accepted (exit 0, silent) as a standard user. powercfg prints its
/// complaint on stdout, so both streams go into the error. `run` defaults to [`exec_command`].
pub async fn set_power_mode(mode: PowerMode, run: Option<&CommandRunner>) -> anyhow::Result<()> {
    let args = overlay_args(mode);
    let result = match run {
        Some(run) => run("powercfg.exe", &args, 10_000).await,
        None => exec_command("powercfg.exe", &args, 10_000).await,
    };
    if result.code != 0 {
        let detail = complaint(&result);
        let vars = translate_vars! {
            "mode" => mode.as_str(),
            "code" => node_exit_code(result.code),
            "detail" => detail,
        };
        let key = if detail.is_empty() {
            "mainApp.power.modeFailed"
        } else {
            "mainApp.power.modeFailedDetail"
        };
        anyhow::bail!(t_main(key, Some(&vars)));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Power actions (docs/research/electron-stack.md section 6.6)
// ---------------------------------------------------------------------------

/// The power actions that concern the machine (`Exclude<PowerAction, 'exit' | 'minimize'>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MachinePowerAction {
    Sleep,
    Hibernate,
    Restart,
    Shutdown,
}

impl MachinePowerAction {
    pub const fn as_str(&self) -> &'static str {
        match self {
            MachinePowerAction::Sleep => "sleep",
            MachinePowerAction::Hibernate => "hibernate",
            MachinePowerAction::Restart => "restart",
            MachinePowerAction::Shutdown => "shutdown",
        }
    }
}

impl TryFrom<PowerAction> for MachinePowerAction {
    type Error = anyhow::Error;

    /// 'exit' and 'minimize' are the app's own: an error here.
    fn try_from(action: PowerAction) -> anyhow::Result<Self> {
        match action {
            PowerAction::Sleep => Ok(MachinePowerAction::Sleep),
            PowerAction::Hibernate => Ok(MachinePowerAction::Hibernate),
            PowerAction::Restart => Ok(MachinePowerAction::Restart),
            PowerAction::Shutdown => Ok(MachinePowerAction::Shutdown),
            PowerAction::Exit | PowerAction::Minimize => {
                anyhow::bail!("'{}' is not a power action of the machine", action.as_str())
            }
        }
    }
}

/// shutdown.exe's arguments for each action it does (sleep is not one of them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownArgs {
    pub shutdown: &'static [&'static str],
    pub restart: &'static [&'static str],
    pub hibernate: &'static [&'static str],
}

pub const SHUTDOWN_ARGS: ShutdownArgs = ShutdownArgs {
    shutdown: &["/s", "/t", "0"],
    restart: &["/r", "/t", "0"],
    hibernate: &["/h"],
};

/// SetSuspendState(Suspend) is the one sleep call that never hibernates by mistake; `rundll32 powrprof.dll,
/// SetSuspendState 0,1,0` does when hibernation is enabled. The call blocks until the machine resumes, so it runs
/// in its own one-shot PowerShell that is fired and forgotten ([`start_sleep`]): the helper is not awaited past the
/// suspend, because waiting on it with a timeout reported an error after every sleep longer than the timeout once
/// the expired timer fired on resume.
const SLEEP_SCRIPT: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
$ok = [System.Windows.Forms.Application]::SetSuspendState([System.Windows.Forms.PowerState]::Suspend, $false, $false)
if (-not $ok) { throw 'SetSuspendState returned false' }
"#;

/// How long an immediate failure (Add-Type error, SetSuspendState returning false) gets to surface.
pub const SLEEP_GRACE_MS: u64 = 10_000;

/// How long the rest of an ended helper's error text is waited for.
const SLEEP_STDERR_DRAIN_MS: u64 = 1_000;

/// The spawn options of the sleep helper (stdin and stdout ignored, stderr piped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SleepSpawnOptions {
    /// No console window.
    pub windows_hide: bool,
    /// The helper outlives PlayOut.
    pub detached: bool,
}

/// The started sleep helper. Dropping it leaves the process alone.
pub struct SleepChild {
    pub stderr: Option<Box<dyn AsyncRead + Send + Unpin>>,
    /// Resolves with its exit code when it ends (`None`: a signal ended it).
    pub exit: BoxFuture<'static, std::io::Result<Option<i32>>>,
}

pub type SleepSpawnFn =
    Arc<dyn Fn(&str, &[String], SleepSpawnOptions) -> anyhow::Result<SleepChild> + Send + Sync>;

pub type SuspendCallback = Box<dyn FnOnce() + Send + Sync>;

pub type OnSuspendFn = Arc<dyn Fn(SuspendCallback) -> Unsubscribe + Send + Sync>;

#[derive(Clone)]
pub struct SleepIo {
    pub spawn: SleepSpawnFn,
    /// Call back as soon as the system reports it is suspending ([`HostEvent::Suspend`]); returns an unsubscribe.
    /// Optional: without it the grace timer alone decides.
    pub on_suspend: Option<OnSuspendFn>,
    /// Default [`SLEEP_GRACE_MS`].
    pub grace_ms: Option<u64>,
}

/// Unsubscribes when dropped.
struct Subscription(Option<Unsubscribe>);

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(unsubscribe) = self.0.take() {
            unsubscribe();
        }
    }
}

/// Keep the first 8 KB of what the helper complains about (the rest is read and dropped, so it never blocks).
async fn collect_stderr(pipe: Option<Box<dyn AsyncRead + Send + Unpin>>, into: &mut Vec<u8>) {
    let Some(mut pipe) = pipe else {
        return;
    };
    let mut chunk = [0u8; 4096];
    while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
        if into.len() < 8192 {
            into.extend_from_slice(&chunk[..n]);
        }
    }
}

/// Wait for the helper to end.
async fn sleep_helper_result(child: SleepChild) -> CommandResult {
    let SleepChild { stderr, mut exit } = child;
    let mut said = Vec::new();
    let ended = {
        let reading = collect_stderr(stderr, &mut said);
        tokio::pin!(reading);
        let mut read = false;
        let ended = loop {
            tokio::select! {
                ended = &mut exit => break ended,
                _ = &mut reading, if !read => read = true,
            }
        };
        // PORT-NOTE: Node could report the exit before the last of the error text; it is waited for a moment here.
        if !read {
            let drain = Duration::from_millis(SLEEP_STDERR_DRAIN_MS);
            let _ = tokio::time::timeout(drain, reading).await;
        }
        ended
    };
    match ended {
        Ok(code) => CommandResult {
            code: code.unwrap_or(1),
            stdout: String::new(),
            stderr: String::from_utf8_lossy(&said).into_owned(),
        },
        Err(err) => CommandResult {
            code: 1,
            stdout: String::new(),
            stderr: err.to_string(),
        },
    }
}

/// Start the sleep script without waiting for it to return: the helper is started by this call, the future settles
/// on the first of: the helper exiting (an immediate non-zero exit is the real error path, "SetSuspendState returned
/// false"); the system announcing its suspend; or the grace window elapsing with the helper still running, which
/// means the blocking call was accepted and the machine is going down. The helper is never killed and a late exit is
/// ignored: it returns on its own after resume.
pub fn start_sleep(io: SleepIo) -> BoxFuture<'static, CommandResult> {
    let grace = Duration::from_millis(io.grace_ms.unwrap_or(SLEEP_GRACE_MS));
    let options = SleepSpawnOptions {
        windows_hide: true,
        detached: true,
    };
    let child = match (io.spawn)("powershell.exe", &power_shell_args(SLEEP_SCRIPT), options) {
        Ok(child) => child,
        Err(err) => {
            return Box::pin(ready(CommandResult {
                code: 1,
                stdout: String::new(),
                stderr: err.to_string(),
            }))
        }
    };
    let (announce, suspended) = oneshot::channel::<()>();
    let subscription = io.on_suspend.map(|on_suspend| {
        Subscription(Some(on_suspend(Box::new(move || {
            // Settled already: nobody is waiting any more.
            let _ = announce.send(());
        }))))
    });
    Box::pin(async move {
        // Dropped when settled.
        let _subscription = subscription;
        tokio::select! {
            result = sleep_helper_result(child) => result,
            Ok(()) = suspended => CommandResult::default(),
            _ = tokio::time::sleep(grace) => CommandResult::default(),
        }
    })
}

/// The real [`SleepIo::spawn`].
///
/// PORT-NOTE: `detached: true` made Node start the helper with DETACHED_PROCESS (no console at all), and Windows
/// PowerShell without a console exits at once with code 0 and never runs its script: "Sleep" reported success and
/// the PC stayed awake (checked on Windows 11 with a script that only wrote a file). The helper gets a hidden
/// console here (CREATE_NO_WINDOW) and still outlives PlayOut: a Windows process does not end with its parent, and
/// its own process group keeps console signals from it.
fn spawn_sleep_helper(
    file: &str,
    args: &[String],
    options: SleepSpawnOptions,
) -> anyhow::Result<SleepChild> {
    let mut command = tokio::process::Command::new(file);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        let mut flags = 0;
        if options.windows_hide {
            flags |= CREATE_NO_WINDOW;
        }
        if options.detached {
            flags |= CREATE_NEW_PROCESS_GROUP;
        }
        command.creation_flags(flags);
    }
    #[cfg(not(windows))]
    let _ = options;
    // NOT-PORTED: child.unref() / stderr.unref(): no event loop waits for open handles here
    // (notes/not-ported/core_system_1.md).
    let mut child = command
        .spawn()
        .map_err(|err| anyhow::anyhow!(spawn_error_text(file, &err)))?;
    Ok(SleepChild {
        stderr: child
            .stderr
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn AsyncRead + Send + Unpin>),
        exit: Box::pin(async move { Ok(child.wait().await?.code()) }),
    })
}

/// The host's suspend event (electron's powerMonitor 'suspend'), once; a host without one gives no signal.
fn on_host_suspend(callback: SuspendCallback) -> Unsubscribe {
    let callback = Mutex::new(Some(callback));
    host().state().subscribe(Arc::new(move |event: &HostEvent| {
        if matches!(event, HostEvent::Suspend) {
            let callback = callback.lock().take();
            if let Some(callback) = callback {
                callback();
            }
        }
    }))
}

#[derive(Clone)]
pub struct PowerActionIo {
    pub run: CommandRunner,
    pub sleep: Arc<dyn Fn() -> BoxFuture<'static, CommandResult> + Send + Sync>,
}

/// The real commands (TS `defaultPowerActionIo`).
pub fn default_power_action_io() -> PowerActionIo {
    PowerActionIo {
        run: exec_command_runner(),
        sleep: Arc::new(|| {
            start_sleep(SleepIo {
                spawn: Arc::new(spawn_sleep_helper),
                on_suspend: Some(Arc::new(on_host_suspend)),
                grace_ms: None,
            })
        }),
    }
}

impl Default for PowerActionIo {
    fn default() -> Self {
        default_power_action_io()
    }
}

static CLIXML_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<S S="Error">(.*?)</S>"#).expect("static regex"));

/// The first line of what a PowerShell script failed with.
///
/// PORT-NOTE: with -EncodedCommand, PowerShell writes its errors to a pipe as CLIXML (`#< CLIXML`, then one line of
/// XML), and the original would have shown that first line. The message is taken out of the XML here.
fn power_shell_complaint(stderr: &str) -> String {
    let text = js_trim(stderr);
    if !text.starts_with("#< CLIXML") {
        return first_line(text).to_string();
    }
    match CLIXML_ERROR.captures(text) {
        Some(error) => {
            let message = error[1]
                .replace("_x000D_", "\r")
                .replace("_x000A_", "\n")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&");
            first_line(&message).to_string()
        }
        // No error record: a line written to stderr directly, if any.
        None => text
            .lines()
            .find(|line| !line.starts_with("#< CLIXML") && !line.starts_with("<Objs"))
            .unwrap_or_default()
            .to_string(),
    }
}

/// shutdown.exe enables SeShutdownPrivilege itself, so no elevation is needed. Hibernate fails with a message
/// from shutdown.exe when hibernation is disabled (`powercfg /a`: "Hibernation has not been enabled"); the message
/// is surfaced to the UI as the error. `io` defaults to [`default_power_action_io`].
pub async fn power_action(
    action: MachinePowerAction,
    log: &Logger,
    io: Option<&PowerActionIo>,
) -> anyhow::Result<()> {
    log.info(format!("power action requested: {}", action.as_str()));
    let default_io;
    let io = match io {
        Some(io) => io,
        None => {
            default_io = default_power_action_io();
            &default_io
        }
    };
    // One sentence per action (shutdown, restart, hibernate), with or without Windows' own words.
    let (args, failed, failed_detail) = match action {
        MachinePowerAction::Sleep => {
            let result = (io.sleep)().await;
            if result.code != 0 {
                let detail = power_shell_complaint(&result.stderr);
                anyhow::bail!(if detail.is_empty() {
                    t_main("mainApp.power.sleepFailed", None)
                } else {
                    t_main(
                        "mainApp.power.sleepFailedDetail",
                        Some(&translate_vars! { "detail" => detail }),
                    )
                });
            }
            return Ok(());
        }
        MachinePowerAction::Shutdown => (
            SHUTDOWN_ARGS.shutdown,
            "mainApp.power.shutdownFailed",
            "mainApp.power.shutdownFailedDetail",
        ),
        MachinePowerAction::Restart => (
            SHUTDOWN_ARGS.restart,
            "mainApp.power.restartFailed",
            "mainApp.power.restartFailedDetail",
        ),
        MachinePowerAction::Hibernate => (
            SHUTDOWN_ARGS.hibernate,
            "mainApp.power.hibernateFailed",
            "mainApp.power.hibernateFailedDetail",
        ),
    };
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    let result = (io.run)("shutdown.exe", &args, 15_000).await;
    if result.code != 0 {
        let detail = complaint(&result);
        let key = if detail.is_empty() {
            failed
        } else {
            failed_detail
        };
        let vars = translate_vars! { "code" => node_exit_code(result.code), "detail" => detail };
        anyhow::bail!(t_main(key, Some(&vars)));
    }
    Ok(())
}
