// Windows Firewall for hosting (docs/streaming.md, "Firewall"). Other PCs reach the host on TCP <port> (pairing, the
// game list, ROM downloads) and find it on UDP <port + 1> (discovery). Windows only opens a program's ports through
// the "allow access" prompt it shows the first time the program listens, and that prompt covers Private networks
// unless Public is ticked: on a home network Windows calls Public (the default for a new Wi-Fi), or after a dismissed
// prompt (a Block rule for the exe), every connection is dropped. Clients then show the host offline and keep its
// last saved game list, so games the host found since never reach them. Sunshine's installer adds its own rules.
//
// PlayOut adds two inbound Allow rules of its own (group "PlayOut", every network profile, by port so they survive
// updates and the portable build's changing exe path) and switches off the Block rules Windows made for this exe. The
// host server only answers paired PCs over pinned TLS, as Sunshine's ports do.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::bail;
use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use playout_shared::translate_vars;
use serde::Serialize;
use serde_json::Value;

use crate::emulator_setup::types::RunnerResult;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::system::powershell::ps_quote as quote;
use crate::util::text::js_trim;

pub const FIREWALL_GROUP: &str = "PlayOut";

/// What making sure other PCs can reach this one gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FirewallResult {
    Ok,
    Added,
    Declined,
    Failed,
    Unknown,
}

impl FirewallResult {
    pub fn as_str(&self) -> &'static str {
        match self {
            FirewallResult::Ok => "ok",
            FirewallResult::Added => "added",
            FirewallResult::Declined => "declined",
            FirewallResult::Failed => "failed",
            FirewallResult::Unknown => "unknown",
        }
    }
}

impl std::str::FromStr for FirewallResult {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value {
            "ok" => FirewallResult::Ok,
            "added" => FirewallResult::Added,
            "declined" => FirewallResult::Declined,
            "failed" => FirewallResult::Failed,
            "unknown" => FirewallResult::Unknown,
            other => bail!("unknown FirewallResult: {other}"),
        })
    }
}

/// `FirewallState.outcome`: what an attempt that did not open the ports gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FirewallStateOutcome {
    Declined,
    Failed,
}

impl From<FirewallStateOutcome> for FirewallResult {
    fn from(outcome: FirewallStateOutcome) -> Self {
        match outcome {
            FirewallStateOutcome::Declined => FirewallResult::Declined,
            FirewallStateOutcome::Failed => FirewallResult::Failed,
        }
    }
}

/// userData/streaming/firewall.json.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FirewallState {
    /// `tcp/udp` ports whose admin prompt was declined, timed out or failed: not asked again (at every start and
    /// wake) until hosting is switched on again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declined: Option<String>,
    /// What that attempt gave.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<FirewallStateOutcome>,
}

impl FirewallState {
    /// The saved state; a field that is not what it should be counts as absent.
    fn from_value(value: &Value) -> Self {
        FirewallState {
            declined: value
                .get("declined")
                .and_then(Value::as_str)
                .map(str::to_string),
            outcome: match value.get("outcome").and_then(Value::as_str) {
                Some("declined") => Some(FirewallStateOutcome::Declined),
                Some("failed") => Some(FirewallStateOutcome::Failed),
                _ => None,
            },
        }
    }
}

fn check_ports(tcp: i64, udp: i64) -> anyhow::Result<()> {
    for p in [tcp, udp] {
        if !(1..=65535).contains(&p) {
            bail!("invalid port {p}");
        }
    }
    Ok(())
}

/// Read-only (no admin needed): prints `{"tcp":bool,"udp":bool,"blocks":n}`, whether PlayOut's Allow rules for these
/// ports exist for every profile, and how many enabled inbound Block rules Windows made for this exe from its "allow
/// access" prompt (named "TCP/UDP Query User{...}"; a Block rule the user made on purpose is left alone).
pub fn firewall_check_script(tcp: i64, udp: i64, exe: &str) -> anyhow::Result<String> {
    check_ports(tcp, udp)?;
    let exe = quote(exe);
    let group = quote(FIREWALL_GROUP);
    Ok([
        "$ErrorActionPreference = 'Stop'".to_string(),
        format!("$exe = {exe}"),
        "function Has($proto, $port) {".to_string(),
        format!("  foreach ($r in @(Get-NetFirewallRule -Group {group} -ErrorAction SilentlyContinue)) {{"),
        r#"    if ($r.Direction -ne 'Inbound' -or $r.Action -ne 'Allow' -or "$($r.Enabled)" -ne 'True' -or "$($r.Profile)" -ne 'Any') { continue }"#.to_string(),
        "    $f = $r | Get-NetFirewallPortFilter".to_string(),
        r#"    if ("$($f.Protocol)" -eq $proto -and "$($f.LocalPort)" -eq "$port") { return $true }"#.to_string(),
        "  }".to_string(),
        "  return $false".to_string(),
        "}".to_string(),
        "function Blocks() {".to_string(),
        "  @(Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue | Where-Object { $_.Program -and [Environment]::ExpandEnvironmentVariables($_.Program) -eq $exe } |".to_string(),
        r#"    Get-NetFirewallRule | Where-Object { $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' -and $_.Name -match '^(TCP|UDP) Query User\{' -and "$($_.Enabled)" -eq 'True' })"#.to_string(),
        "}".to_string(),
        format!("[pscustomobject]@{{ tcp = (Has 'TCP' {tcp}); udp = (Has 'UDP' {udp}); blocks = @(Blocks).Count }} | ConvertTo-Json -Compress"),
        // compressed_power_shell_args reports a script without an exit code as failed.
        "exit 0".to_string(),
    ]
    .join("\n"))
}

/// Run elevated: PlayOut's two rules (replacing older ones, another port included), and the Block rules Windows made
/// for this exe from a dismissed prompt switched off (not deleted; a Block rule the user made is not touched).
pub fn firewall_apply_script(tcp: i64, udp: i64, exe: &str) -> anyhow::Result<String> {
    check_ports(tcp, udp)?;
    let exe = quote(exe);
    let group = quote(FIREWALL_GROUP);
    Ok([
        "$ErrorActionPreference = 'Stop'".to_string(),
        "try {".to_string(),
        format!("  $exe = {exe}"),
        format!("  Get-NetFirewallRule -Group {group} -ErrorAction SilentlyContinue | Remove-NetFirewallRule"),
        format!("  New-NetFirewallRule -DisplayName 'PlayOut hosting (TCP {tcp})' -Group {group} -Direction Inbound -Action Allow -Protocol TCP -LocalPort {tcp} -Profile Any | Out-Null"),
        format!("  New-NetFirewallRule -DisplayName 'PlayOut discovery (UDP {udp})' -Group {group} -Direction Inbound -Action Allow -Protocol UDP -LocalPort {udp} -Profile Any | Out-Null"),
        "  Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue | Where-Object { $_.Program -and [Environment]::ExpandEnvironmentVariables($_.Program) -eq $exe } |".to_string(),
        r"    Get-NetFirewallRule | Where-Object { $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' -and $_.Name -match '^(TCP|UDP) Query User\{' } | Disable-NetFirewallRule".to_string(),
        "} catch { exit 1 }".to_string(),
        "exit 0".to_string(),
    ]
    .join("\n"))
}

/// What [`firewall_check_script`] printed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FirewallCheck {
    pub tcp: bool,
    pub udp: bool,
    pub blocks: f64,
}

pub fn parse_firewall_check(stdout: &str) -> Option<FirewallCheck> {
    // As JS trims: a byte order mark PowerShell may write first goes too.
    let v: Value = serde_json::from_str(js_trim(stdout)).ok()?;
    Some(FirewallCheck {
        tcp: v.get("tcp")?.as_bool()?,
        udp: v.get("udp")?.as_bool()?,
        blocks: v.get("blocks")?.as_f64()?,
    })
}

/// Runs a PowerShell script without elevation; its stdout and exit code.
pub type RunFirewallScript =
    Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<RunnerResult>> + Send + Sync>;
/// Runs a PowerShell script elevated (one UAC prompt); its exit code, 1223 when declined, None when it could not run.
pub type RunElevatedFirewallScript =
    Arc<dyn Fn(&str) -> BoxFuture<'static, Option<i32>> + Send + Sync>;

#[derive(Clone)]
pub struct HostFirewallDeps {
    /// The running exe (process.execPath): the one Windows' Block rules name.
    pub exe: PathBuf,
    /// Run a script without elevation; stdout and exit code.
    pub run_script: RunFirewallScript,
    /// Run a script elevated (one UAC prompt); its exit code, 1223 when declined, None when it could not run.
    pub run_elevated_script: RunElevatedFirewallScript,
    /// userData/streaming/firewall.json
    pub state_file: PathBuf,
    pub log: Logger,
}

#[async_trait]
pub trait HostFirewall: Send + Sync {
    /// Make sure other PCs can reach these ports; asks for admin once when the rules are missing.
    async fn ensure(&self, tcp: i64, udp: i64) -> anyhow::Result<FirewallResult>;
    /// Hosting switched on by the user: a declined prompt is asked again.
    async fn forget_declined(&self) -> anyhow::Result<()>;
}

/// An attempt everyone waiting for the same ports shares (an anyhow error cannot be cloned: its text is kept).
type SharedAttempt = Shared<BoxFuture<'static, Result<FirewallResult, String>>>;

struct Pending {
    key: String,
    id: u64,
    result: SharedAttempt,
}

#[derive(Default)]
struct Attempts {
    /// One check-and-prompt at a time: a host start overtaken while its prompt is up must not open a second one.
    pending: Option<Pending>,
    /// Bumped by forget_declined: an attempt started before it does not record its outcome.
    epoch: u64,
    next_id: u64,
}

struct Inner {
    deps: HostFirewallDeps,
    exe: String,
    attempts: Mutex<Attempts>,
}

/// The [`HostFirewall`] over PowerShell ([`create_host_firewall`]).
#[derive(Clone)]
pub struct WindowsHostFirewall {
    inner: Arc<Inner>,
}

pub fn create_host_firewall(deps: HostFirewallDeps) -> WindowsHostFirewall {
    let exe = deps.exe.to_string_lossy().into_owned();
    WindowsHostFirewall {
        inner: Arc::new(Inner {
            deps,
            exe,
            attempts: Mutex::new(Attempts::default()),
        }),
    }
}

impl Inner {
    async fn read_state(&self) -> FirewallState {
        let Ok(text) = tokio::fs::read_to_string(&self.deps.state_file).await else {
            return FirewallState::default();
        };
        serde_json::from_str::<Value>(&text)
            .map(|v| FirewallState::from_value(&v))
            .unwrap_or_default()
    }

    async fn write_state(&self, state: &FirewallState) -> anyhow::Result<()> {
        if let Some(dir) = self.deps.state_file.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(&self.deps.state_file, serde_json::to_string(state)?).await?;
        Ok(())
    }

    /// Whether other PCs can reach these ports; None when the rules could not be read.
    async fn check(&self, tcp: i64, udp: i64) -> anyhow::Result<Option<bool>> {
        let script = firewall_check_script(tcp, udp, &self.exe)?;
        let parsed = match (self.deps.run_script)(&script).await {
            Ok(r) if r.code == Some(0) => parse_firewall_check(&r.stdout),
            _ => None,
        };
        Ok(parsed.map(|v| v.tcp && v.udp && v.blocks == 0.0))
    }

    async fn attempt(&self, tcp: i64, udp: i64, key: &str) -> anyhow::Result<FirewallResult> {
        let log = &self.deps.log;
        let Some(open) = self.check(tcp, udp).await? else {
            log.warn("firewall: could not read the Windows Firewall rules");
            return Ok(FirewallResult::Unknown);
        };
        if open {
            return Ok(FirewallResult::Ok);
        }
        let state = self.read_state().await;
        if state.declined.as_deref() == Some(key) {
            return Ok(state
                .outcome
                .unwrap_or(FirewallStateOutcome::Declined)
                .into());
        }
        let started = self.attempts.lock().epoch;
        log.info(format!(
            "firewall: opening TCP {tcp} and UDP {udp} for other PCs (admin prompt)"
        ));
        let script = firewall_apply_script(tcp, udp, &self.exe)?;
        let code = (self.deps.run_elevated_script)(&script).await;
        let mut outcome = None;
        if code == Some(1223) {
            outcome = Some(FirewallStateOutcome::Declined);
            log.warn("firewall: the admin prompt was declined");
        } else if code != Some(0) || self.check(tcp, udp).await? != Some(true) {
            // Not answered in time, could not run, or still blocked: not asked again at every start either.
            outcome = Some(FirewallStateOutcome::Failed);
            let code = code.map_or_else(|| "null".to_string(), |c| c.to_string());
            log.warn(format!("firewall: adding the rules failed (exit {code})"));
        }
        if self.attempts.lock().epoch == started {
            let state = match outcome {
                Some(outcome) => FirewallState {
                    declined: Some(key.to_string()),
                    outcome: Some(outcome),
                },
                None => FirewallState::default(),
            };
            let _ = self.write_state(&state).await;
        }
        if let Some(outcome) = outcome {
            return Ok(outcome.into());
        }
        log.info("firewall: other PCs can reach this one");
        Ok(FirewallResult::Added)
    }

    /// The running attempt for these ports, or a new one.
    fn shared_attempt(self: &Arc<Self>, tcp: i64, udp: i64) -> SharedAttempt {
        let key = format!("{tcp}/{udp}");
        let mut attempts = self.attempts.lock();
        if let Some(pending) = attempts.pending.as_ref().filter(|p| p.key == key) {
            return pending.result.clone();
        }
        let id = attempts.next_id;
        attempts.next_id += 1;
        let inner = self.clone();
        let attempt_key = key.clone();
        let result: SharedAttempt = async move {
            let result = crate::main_process::caught(inner.attempt(tcp, udp, &attempt_key)).await;
            let mut attempts = inner.attempts.lock();
            if attempts.pending.as_ref().is_some_and(|p| p.id == id) {
                attempts.pending = None;
            }
            result.map_err(|e| format!("{e:#}"))
        }
        .boxed()
        .shared();
        attempts.pending = Some(Pending {
            key,
            id,
            result: result.clone(),
        });
        // A promise runs whether or not anyone still waits for it: a caller that gives up must not leave the attempt
        // half done and still registered as running.
        crate::main_process::spawn_awaited(result.clone().map(|_| ()));
        result
    }
}

#[async_trait]
impl HostFirewall for WindowsHostFirewall {
    async fn ensure(&self, tcp: i64, udp: i64) -> anyhow::Result<FirewallResult> {
        let result = self.inner.shared_attempt(tcp, udp);
        result.await.map_err(anyhow::Error::msg)
    }

    async fn forget_declined(&self) -> anyhow::Result<()> {
        self.inner.attempts.lock().epoch += 1;
        let declined = self.inner.read_state().await.declined;
        if declined.is_some_and(|d| !d.is_empty()) {
            self.inner.write_state(&FirewallState::default()).await?;
        }
        Ok(())
    }
}

/// The host status text for a firewall that still blocks other PCs, or None.
pub fn firewall_problem(result: FirewallResult, tcp: i64) -> Option<String> {
    match result {
        FirewallResult::Declined => Some(t_main(
            "mainStreaming.firewall.blockedRetry",
            Some(&translate_vars! { "port" => tcp }),
        )),
        FirewallResult::Failed => Some(t_main(
            "mainStreaming.firewall.blocked",
            Some(&translate_vars! { "tcp" => tcp, "udp" => tcp + 1 }),
        )),
        _ => None,
    }
}
