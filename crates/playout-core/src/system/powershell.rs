// One-shot Windows PowerShell scripts, and `exec_file` (Node's `child_process.execFile`), which the other modules of
// this folder run their command line tools with.

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Semaphore;

use crate::logger::{create_logger, Logger};
use crate::util::fs::error_code;
use crate::util::text::js_trim;

fn log() -> Logger {
    create_logger("powershell")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowerShellOptions {
    /// Default 20 s; 0 = no limit.
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PowerShellResult {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// The options of [`run_power_shell_json`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunPowerShellJsonOptions {
    /// Default 20 s; 0 = no limit.
    pub timeout_ms: Option<u64>,
    /// ConvertTo-Json's -Depth (default 6).
    pub depth: Option<u32>,
}

const PREAMBLE: &str = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n\
    $ProgressPreference = 'SilentlyContinue'\n\
    $ErrorActionPreference = 'Stop'\n";

const DEFAULT_TIMEOUT_MS: u64 = 20_000;
const MAX_BUFFER: usize = 32 * 1024 * 1024;

const MAX_CONCURRENT: usize = 3;
/// First come, first served, like the original's queue.
static SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT);

// ---------------------------------------------------------------------------
// execFile
// ---------------------------------------------------------------------------

/// `execFile`'s default `maxBuffer`.
pub(super) const EXEC_FILE_MAX_BUFFER: usize = 1024 * 1024;

/// What `execFile`'s callback got.
#[derive(Debug, Clone, Default)]
pub(super) struct ExecFileOutput {
    /// The output so far, also of a command that failed or was stopped.
    pub stdout: String,
    pub stderr: String,
    pub error: Option<ExecFileError>,
}

#[derive(Debug, Clone)]
pub(super) struct ExecFileError {
    /// The exit code of a command that ended by itself; `None` when it could not start, timed out, printed too much
    /// or was killed.
    pub code: Option<i32>,
    pub message: String,
}

/// An exit code as Node gives it: Windows' codes are unsigned there (3221225477, not -1073741819).
pub(super) const fn node_exit_code(code: i32) -> u32 {
    code as u32
}

/// Node's message for a program that could not be started: `spawn powershell.exe ENOENT`.
pub(super) fn spawn_error_text(file: &str, err: &std::io::Error) -> String {
    match error_code(err) {
        "" => format!("spawn {file} {err}"),
        code => format!("spawn {file} {code}"),
    }
}

/// Read a pipe to its end; `false` when it gave more than `max` bytes (the first `max` are kept).
async fn read_capped<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    into: &mut Vec<u8>,
    max: usize,
) -> bool {
    let Some(mut pipe) = pipe else {
        return true;
    };
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        match pipe.read(&mut chunk).await {
            // What was read before a failure is kept.
            Ok(0) | Err(_) => return true,
            Ok(n) => {
                let room = max - into.len();
                into.extend_from_slice(&chunk[..n.min(room)]);
                if n > room {
                    return false;
                }
            }
        }
    }
}

enum End {
    Exited(ExitStatus),
    WaitFailed(std::io::Error),
    TooMuchOutput(&'static str),
    TimedOut,
}

/// `execFile(file, args, { windowsHide: true, timeout, maxBuffer, encoding: 'utf8' })`: run a command hidden and
/// collect its output. Never fails: what went wrong is in `error`. A timeout of 0 is none.
pub(super) async fn exec_file(
    file: &str,
    args: &[String],
    timeout_ms: u64,
    max_buffer: usize,
) -> ExecFileOutput {
    let mut command = tokio::process::Command::new(file);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ExecFileOutput {
                error: Some(ExecFileError {
                    code: None,
                    message: spawn_error_text(file, &err),
                }),
                ..Default::default()
            };
        }
    };
    crate::util::child_job::end_with_playout(&child);
    let (out_pipe, err_pipe) = (child.stdout.take(), child.stderr.take());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let end = {
        let out = async {
            match read_capped(out_pipe, &mut stdout, max_buffer).await {
                true => Ok(()),
                false => Err(End::TooMuchOutput("stdout")),
            }
        };
        let err = async {
            match read_capped(err_pipe, &mut stderr, max_buffer).await {
                true => Ok(()),
                false => Err(End::TooMuchOutput("stderr")),
            }
        };
        let exit = async { child.wait().await.map_err(End::WaitFailed) };
        let work = async {
            match tokio::try_join!(out, err, exit) {
                Ok((_, _, status)) => End::Exited(status),
                Err(end) => end,
            }
        };
        if timeout_ms == 0 {
            work.await
        } else {
            tokio::time::timeout(Duration::from_millis(timeout_ms), work)
                .await
                .unwrap_or(End::TimedOut)
        }
    };
    if !matches!(end, End::Exited(_)) {
        let _ = child.kill().await;
    }
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    let failed = || {
        let line = std::iter::once(file)
            .chain(args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        format!("Command failed: {line}\n{stderr}")
    };
    let error = match end {
        End::Exited(status) if status.success() => None,
        End::Exited(status) => Some(ExecFileError {
            code: status.code(),
            message: failed(),
        }),
        End::TimedOut => Some(ExecFileError {
            code: None,
            message: failed(),
        }),
        End::WaitFailed(err) => Some(ExecFileError {
            code: None,
            message: err.to_string(),
        }),
        End::TooMuchOutput(pipe) => Some(ExecFileError {
            code: None,
            message: format!("{pipe} maxBuffer length exceeded"),
        }),
    };
    ExecFileOutput {
        stdout,
        stderr,
        error,
    }
}

// ---------------------------------------------------------------------------
// PowerShell
// ---------------------------------------------------------------------------

/// The powershell.exe argument list that runs `script` (with the UTF-8 preamble) as one -EncodedCommand.
pub fn power_shell_args(script: &str) -> Vec<String> {
    let utf16le: Vec<u8> = PREAMBLE
        .encode_utf16()
        .chain(script.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16le);
    [
        "-NoProfile",
        "-NonInteractive",
        "-NoLogo",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        &encoded,
    ]
    .map(str::to_string)
    .to_vec()
}

/// Run a PowerShell script (Windows PowerShell 5.1) with UTF-8 output. The script is passed as -EncodedCommand so
/// quoting is never an issue. At most three scripts run at once; others queue.
pub async fn run_power_shell(
    script: &str,
    options: impl Into<Option<PowerShellOptions>> + Send,
) -> PowerShellResult {
    let options = options.into().unwrap_or_default();
    // Off Windows there is no PowerShell: answer as a failed run without spawning anything.
    if !cfg!(windows) {
        return PowerShellResult {
            stdout: String::new(),
            stderr: "PowerShell is not available on this system".to_string(),
            code: 1,
        };
    }
    // Never closed, so this cannot fail; the slot is given back when it drops.
    let _slot = SLOTS.acquire().await.ok();
    let result = exec_file(
        "powershell.exe",
        &power_shell_args(script),
        options.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
        MAX_BUFFER,
    )
    .await;
    let code = result.error.as_ref().map_or(0, |e| e.code.unwrap_or(1));
    if let Some(error) = result.error.filter(|_| result.stdout.is_empty()) {
        log().debug(format!(
            "powershell failed ({}): {}",
            node_exit_code(code),
            error.message.split('\n').next().unwrap_or_default()
        ));
    }
    PowerShellResult {
        stdout: result.stdout,
        stderr: result.stderr,
        code,
    }
}

/// Run a script whose last expression is piped to ConvertTo-Json and parse the result.
/// Returns `None` on failure or empty output. Single-element arrays are unrolled by PowerShell 5.1: use [`as_array`].
///
/// PORT-NOTE: TS cast the parsed JSON to `T` unchecked; an answer that does not fit `T` counts as one that could not
/// be parsed (ask for a `Value` to get whatever came).
pub async fn run_power_shell_json<T: DeserializeOwned>(
    script: &str,
    options: impl Into<Option<RunPowerShellJsonOptions>> + Send,
) -> Option<T> {
    let options = options.into().unwrap_or_default();
    let depth = options.depth.unwrap_or(6);
    let wrapped = format!(
        "$__r = (& {{\n{script}\n}})\nif ($null -ne $__r) {{ $__r | ConvertTo-Json -Depth {depth} -Compress }}"
    );
    let result = run_power_shell(
        &wrapped,
        PowerShellOptions {
            timeout_ms: options.timeout_ms,
        },
    )
    .await;
    let text = js_trim(&result.stdout);
    if text.is_empty() {
        return None;
    }
    let parsed = serde_json::from_str::<Value>(text).and_then(|value| match value {
        Value::Null => Ok(None),
        value => serde_json::from_value(value).map(Some),
    });
    match parsed {
        Ok(value) => value,
        Err(err) => {
            log().warn(format!(
                "powershell JSON parse failed: {err}: {}",
                text.chars().take(200).collect::<String>()
            ));
            None
        }
    }
}

// PORT-NOTE: `runPowerShellJson` under the other spelling some modules of the port call it by.
pub use self::run_power_shell_json as run_powershell_json;

/// A script's list, which PowerShell 5.1 gives as the bare element when it has one: none, one or all of them.
pub fn as_array<'a>(value: impl Into<Option<&'a Value>>) -> Vec<&'a Value> {
    match value.into() {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().collect(),
        Some(value) => vec![value],
    }
}

/// Quote a string for use inside a single-quoted PowerShell literal. PowerShell also ends the literal on the curly
/// quotes (U+2018 to U+201B), as in a folder named `Assassin’s Creed`, so those are doubled too.
pub fn ps_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for c in value.chars() {
        out.push(c);
        if matches!(c, '\'' | '\u{2018}'..='\u{201B}') {
            out.push(c);
        }
    }
    out.push('\'');
    out
}
