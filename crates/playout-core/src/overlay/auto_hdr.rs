//! Windows' global Auto HDR switch (the overlay's Auto HDR tile, docs/home-overlay.md). Windows keeps it as one token
//! of a per-user string value: HKCU\Software\Microsoft\DirectX\UserGpuPreferences, DirectXUserGlobalSettings =
//! "AutoHDREnable=1;SwapEffectUpgradeEnable=1;VRROptimizeEnable=0;". Only the AutoHDREnable token is changed; every
//! other token stays as it was, and the key's other values (each program's own preferences, in other encodings) are
//! never touched. HKCU, so no administrator rights. Games started afterwards pick the change up.

use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::BoxFuture;
use playout_shared::translate_vars;
use regex::Regex;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::i18n::t_main;
use crate::system::power::{CommandResult, CommandRunner};
use crate::util::text::js_trim;

pub const AUTO_HDR_KEY: &str = "HKCU\\Software\\Microsoft\\DirectX\\UserGpuPreferences";
pub const AUTO_HDR_VALUE: &str = "DirectXUserGlobalSettings";
const TOKEN: &str = "AutoHDREnable";
const REG_TIMEOUT_MS: u64 = 10_000;
/// execFile's default maxBuffer: a command that prints more is stopped, which is a failed run.
const MAX_BUFFER: usize = 1024 * 1024;

/// reg.exe's English "not found" answer (exit 1). In other languages the key is listed to tell instead.
static NOT_FOUND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)unable to find the specified registry key or value").expect("static regex")
});

/// One line of `reg query` output that holds a REG_SZ value: its name, then its data (which may be absent).
/// (`[\s\x{FEFF}]` is the JS `\s`.)
static REG_SZ_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\s\x{FEFF}]*(.+?)[\s\x{FEFF}]+REG_SZ(?:[ \t]+(.*))?$").expect("static regex")
});

/// Whether a token that holds a '=' is the AutoHDREnable one (its name compared without case or outer spaces).
fn is_auto_hdr_token(t: &str) -> bool {
    match t.find('=') {
        Some(at) => js_trim(&t[..at]).to_lowercase() == TOKEN.to_lowercase(),
        None => false,
    }
}

/// JS `Number.parseInt(text, 10)` of a trimmed text, as far as its result is used here: `None` for NaN and for a
/// value past what a number holds (Infinity), else whether the number is something other than zero.
fn parse_int_is_non_zero(text: &str) -> Option<bool> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let mut value = 0f64;
    let mut any = false;
    for c in digits.chars() {
        let Some(digit) = c.to_digit(10) else { break };
        any = true;
        value = value * 10.0 + f64::from(digit);
    }
    if !any || !value.is_finite() {
        return None;
    }
    Some(value != 0.0)
}

/// 'AutoHDREnable=1;SwapEffectUpgradeEnable=1;' -> true / false / null (absent). Any non-zero = on.
pub fn parse_auto_hdr(data: Option<&str>) -> Option<bool> {
    let data = data.filter(|d| !d.is_empty())?;
    let token = data
        .split(';')
        .find(|t| t.contains('=') && is_auto_hdr_token(t))?;
    let at = token.find('=')?;
    parse_int_is_non_zero(js_trim(&token[at + 1..]))
}

/// Replace only the AutoHDREnable token (append it when absent), keep every other token and the trailing ';'.
pub fn with_auto_hdr(data: Option<&str>, on: bool) -> String {
    let next = format!("{TOKEN}={}", if on { 1 } else { 0 });
    let mut found = false;
    let mut out: Vec<String> = Vec::new();
    for t in data
        .unwrap_or("")
        .split(';')
        .filter(|t| !js_trim(t).is_empty())
    {
        if !t.contains('=') || !is_auto_hdr_token(t) {
            out.push(t.to_string());
            continue;
        }
        // A repeated token would be ambiguous: the first one takes the new value, the others go.
        if found {
            continue;
        }
        found = true;
        out.push(next.clone());
    }
    if !found {
        out.push(next);
    }
    format!("{};", out.join(";"))
}

/// Reads at most one byte more than MAX_BUFFER (that one tells there was too much); the pipe is closed after it, so
/// the command does not wait for a reader.
async fn read_to_end<R: AsyncRead + Unpin>(pipe: Option<R>, into: &mut Vec<u8>) {
    if let Some(pipe) = pipe {
        // What was read before a failure is kept (execFile hands over the output so far).
        let _ = pipe.take(MAX_BUFFER as u64 + 1).read_to_end(into).await;
    }
}

/// reg.exe for the Auto HDR value: like exec_command, but a run that did not exit by itself (timed out, killed, could
/// not start) is code -1, never 1. reg.exe answers 1 for every failure, so 1 alone never means "the value is absent".
///
/// PORT-NOTE: a `const regCommand: CommandRunner` in TypeScript; here a function, which `Arc::new(reg_command)`
/// turns into a [`CommandRunner`].
pub fn reg_command(
    file: &str,
    args: &[String],
    timeout_ms: u64,
) -> BoxFuture<'static, CommandResult> {
    let file = file.to_string();
    let args = args.to_vec();
    Box::pin(async move {
        let mut command = tokio::process::Command::new(&file);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // windowsHide
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                return CommandResult {
                    code: -1,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            }
        };
        crate::util::child_job::end_with_playout(&child);
        let out = child.stdout.take();
        let err = child.stderr.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let status = {
            let work = async {
                tokio::join!(
                    read_to_end(out, &mut stdout),
                    read_to_end(err, &mut stderr),
                    child.wait()
                )
                .2
            };
            tokio::pin!(work);
            // A timeout of 0 is none (execFile's default).
            if timeout_ms > 0 {
                tokio::select! {
                    status = &mut work => Some(status),
                    _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => None,
                }
            } else {
                Some(work.await)
            }
        };
        let too_much = stdout.len() > MAX_BUFFER || stderr.len() > MAX_BUFFER;
        stdout.truncate(MAX_BUFFER);
        stderr.truncate(MAX_BUFFER);
        let code: i32 = match status {
            Some(_) if too_much => -1,
            // Exited by itself: its own code (a process ended by a signal has none).
            Some(Ok(status)) => status.code().unwrap_or(-1),
            Some(Err(_)) => -1,
            None => {
                let _ = child.kill().await;
                -1
            }
        };
        CommandResult {
            code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }
    })
}

fn not_found(r: &CommandResult) -> bool {
    NOT_FOUND.is_match(&format!("{}\n{}", r.stderr, r.stdout))
}

/// What reg.exe said, for an error: its stderr, else its stdout, else its exit code.
fn failure_text(r: &CommandResult) -> String {
    let said = if r.stderr.is_empty() {
        &r.stdout
    } else {
        &r.stderr
    };
    let said = js_trim(said);
    if said.is_empty() {
        format!("exit {}", r.code)
    } else {
        said.to_string()
    }
}

/// The value's data from `reg query <key> /v <value>` output, or from a listing of the whole key (`reg query <key>`);
/// null when it is confirmed absent: reg's own "unable to find" answer, or a key listing without the value. Anything
/// else throws (a timeout, a start failure, access denied, an exit 1 without that answer), so a failed read is never
/// taken for "not set" and written over.
pub fn parse_reg_query(r: &CommandResult) -> anyhow::Result<Option<String>> {
    if r.code == 1 && not_found(r) {
        return Ok(None);
    }
    if r.code != 0 {
        return Err(anyhow!("reg query failed: {}", failure_text(r)));
    }
    for line in r.stdout.replace('\r', "").split('\n') {
        let Some(m) = REG_SZ_LINE.captures(line) else {
            continue;
        };
        let name = m.get(1).map_or("", |g| g.as_str());
        if js_trim(name).to_lowercase() == AUTO_HDR_VALUE.to_lowercase() {
            return Ok(Some(
                js_trim(m.get(2).map_or("", |g| g.as_str())).to_string(),
            ));
        }
    }
    Ok(None)
}

/// Tests: the value's data instead of reg query.
pub type AutoHdrRead =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Option<String>>> + Send + Sync>;

#[derive(Clone)]
pub struct AutoHdrDeps {
    /// reg.exe (reg_command; tests: a fake). A timeout or a failed start must be a code other than 0 and 1.
    pub run: CommandRunner,
    /// Tests: the value's data instead of reg query.
    pub read: Option<AutoHdrRead>,
}

// PORT-NOTE: the TypeScript `AutoHdr` is an interface that createAutoHdr() answers with and that the overlay's extras
// take as a dependency (their tests fake it): here a trait, and create_auto_hdr() answers with an `Arc<dyn AutoHdr>`.
#[async_trait]
pub trait AutoHdr: Send + Sync {
    /// The global switch: true = on, false = off, null = not set. Throws when the value cannot be read.
    async fn read(&self) -> anyhow::Result<Option<bool>>;
    /// Set it (read first, so only the AutoHDREnable token changes; a failed read writes nothing).
    async fn write(&self, on: bool) -> anyhow::Result<()>;
}

struct RegAutoHdr {
    deps: AutoHdrDeps,
}

fn reg_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

impl RegAutoHdr {
    async fn read_data(&self) -> anyhow::Result<Option<String>> {
        if let Some(read) = &self.deps.read {
            return read().await;
        }
        let r = (self.deps.run)(
            "reg.exe",
            &reg_args(&["query", AUTO_HDR_KEY, "/v", AUTO_HDR_VALUE]),
            REG_TIMEOUT_MS,
        )
        .await;
        if r.code != 1 || not_found(&r) {
            return parse_reg_query(&r);
        }
        // Exit 1 without the English answer: "not found" in another language, or a real failure. A listing of the key
        // that works and lacks the value confirms it is absent; anything else is a failed read (thrown).
        let key = (self.deps.run)(
            "reg.exe",
            &reg_args(&["query", AUTO_HDR_KEY]),
            REG_TIMEOUT_MS,
        )
        .await;
        if key.code != 0 {
            return parse_reg_query(&r);
        }
        parse_reg_query(&key)
    }
}

#[async_trait]
impl AutoHdr for RegAutoHdr {
    async fn read(&self) -> anyhow::Result<Option<bool>> {
        Ok(parse_auto_hdr(self.read_data().await?.as_deref()))
    }

    async fn write(&self, on: bool) -> anyhow::Result<()> {
        let before = self.read_data().await?;
        let data = with_auto_hdr(before.as_deref(), on);
        if before.as_deref() == Some(data.as_str()) {
            return Ok(());
        }
        let r = (self.deps.run)(
            "reg.exe",
            &reg_args(&[
                "add",
                AUTO_HDR_KEY,
                "/v",
                AUTO_HDR_VALUE,
                "/t",
                "REG_SZ",
                "/d",
                &data,
                "/f",
            ]),
            REG_TIMEOUT_MS,
        )
        .await;
        if r.code != 0 {
            return Err(anyhow!(t_main(
                "mainOverlay.extras.autoHdrRefused",
                Some(&translate_vars! { "error" => failure_text(&r) }),
            )));
        }
        Ok(())
    }
}

pub fn create_auto_hdr(deps: AutoHdrDeps) -> Arc<dyn AutoHdr> {
    Arc::new(RegAutoHdr { deps })
}
