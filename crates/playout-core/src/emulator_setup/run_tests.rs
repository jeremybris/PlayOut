// Port of src/main/emulator-setup/run.test.ts.
//
// As the original, the programs run here are small Node scripts (`node -e ...`): Node must be on the PATH (or named
// by PLAYOUT_TEST_NODE), which the TypeScript suite had by running under it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures::FutureExt;

use super::run::{
    elevated_script, quote_windows_arg, run_elevated, run_process, run_program, start_hidden,
    ElevatedScriptOptions, StartHiddenOptions,
};
use super::types::{Runner, RunnerOptions, RunnerResult};

/// `process.execPath`.
fn node() -> String {
    std::env::var("PLAYOUT_TEST_NODE").unwrap_or_else(|_| "node".to_string())
}

/// `__dirname`.
fn dirname() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("emulator_setup")
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

fn no_options() -> RunnerOptions {
    RunnerOptions {
        cwd: None,
        timeout_ms: None,
    }
}

fn decode(args: &[String]) -> String {
    let index = args
        .iter()
        .position(|a| a == "-EncodedCommand")
        .expect("-EncodedCommand");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&args[index + 1])
        .expect("base64");
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&units).expect("utf16le")
}

// --- runProcess ---

#[tokio::test]
async fn captures_stdout_stderr_and_the_exit_code() {
    let r = run_process(
        &node(),
        &strings(&[
            "-e",
            "process.stdout.write(\"out\");process.stderr.write(\"err\");process.exit(3)",
        ]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        (r.code, r.stdout.as_str(), r.stderr.as_str()),
        (Some(3), "out", "err")
    );
}

#[tokio::test]
async fn passes_arguments_without_a_shell_and_honours_cwd() {
    let dir = dirname();
    let r = run_program(
        &node(),
        &strings(&[
            "-e",
            "process.stdout.write(process.argv[1] + \"|\" + process.cwd())",
            "a b & c",
        ]),
        RunnerOptions {
            cwd: Some(dir.clone()),
            timeout_ms: None,
        },
    )
    .await;
    assert_eq!(r.stdout, format!("a b & c|{}", dir.display()));
}

#[tokio::test]
async fn caps_the_captured_output_at_64_kb() {
    let r = run_program(
        &node(),
        &strings(&["-e", "process.stdout.write(\"x\".repeat(200000))"]),
        no_options(),
    )
    .await;
    assert_eq!(r.code, Some(0));
    assert_eq!(r.stdout.encode_utf16().count(), 64 * 1024);
}

#[tokio::test]
async fn kills_the_process_on_timeout_and_resolves_with_code_null() {
    let started = Instant::now();
    let r = run_program(
        &node(),
        &strings(&["-e", "setTimeout(() => {}, 60000)"]),
        RunnerOptions {
            cwd: None,
            timeout_ms: Some(300),
        },
    )
    .await;
    assert_eq!(r.code, None);
    assert!(started.elapsed() < Duration::from_millis(15000));
}

#[tokio::test]
async fn resolves_with_the_error_message_when_the_program_cannot_start() {
    let r = run_program("Z:\\no\\such\\program-playout.exe", &[], no_options()).await;
    assert_eq!(r.code, None);
    let lower = r.stderr.to_lowercase();
    assert!(
        lower.contains("enoent") || lower.contains("not found"),
        "{}",
        r.stderr
    );
}

/// A caller that stops waiting neither ends the program nor loses its run (a promise goes on by itself).
#[tokio::test]
async fn goes_on_when_the_caller_stops_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("done.txt");
    let script = format!(
        "setTimeout(() => require('fs').writeFileSync({}, 'done'), 500)",
        serde_json::to_string(&file.to_string_lossy()).unwrap()
    );
    let waited = tokio::time::timeout(
        Duration::from_millis(1),
        run_process(&node(), &["-e".to_string(), script], None),
    )
    .await;
    assert!(waited.is_err());
    for _ in 0..200 {
        if file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(file.exists());
}

/// PORT-NOTE: not in the TypeScript, where libuv did it. `windowsHide` also hides the windows a program shows itself
/// (wShowWindow = SW_HIDE), not only its console: checked with a small GUI program that reports how it was started.
#[cfg(windows)]
#[tokio::test]
async fn starts_a_program_with_its_windows_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("startup info.exe");
    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
Add-Type -OutputType WindowsApplication -OutputAssembly {} -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
public static class StartupReport {{
  [StructLayout(LayoutKind.Sequential)]
  struct Info {{
    public int cb; public IntPtr reserved, desktop, title;
    public int x, y, xSize, ySize, xChars, yChars, fill, flags;
    public short show, reserved2; public IntPtr reserved3, input, output, error;
  }}
  [DllImport("kernel32.dll")] static extern void GetStartupInfoW(out Info info);
  public static int Main(string[] args) {{
    Info info; GetStartupInfoW(out info);
    string text = (info.flags & 1) + "|" + info.show + "|" + args[0];
    if (args.Length > 1) File.WriteAllText(args[1], text);
    Console.Out.Write(text);
    Console.Error.Write("err");
    return 3;
  }}
}}
'@
exit 0"#,
        crate::system::powershell::ps_quote(&exe.to_string_lossy())
    );
    let built = run_program(
        "powershell.exe",
        &super::run::encoded_power_shell_args(&script),
        no_options(),
    )
    .await;
    assert_eq!(built.code, Some(0), "{}", built.stderr);

    let r = run_program(
        &exe.to_string_lossy(),
        &strings(&["a b"]),
        RunnerOptions {
            cwd: Some(dir.path().to_path_buf()),
            timeout_ms: Some(30_000),
        },
    )
    .await;
    assert_eq!(
        (r.code, r.stdout.as_str(), r.stderr.as_str()),
        (Some(3), "1|0|a b", "err")
    );

    let report = dir.path().join("report.txt");
    let p = start_hidden(
        &exe,
        &["c d".to_string(), report.to_string_lossy().into_owned()],
        StartHiddenOptions {
            cwd: dir.path().to_path_buf(),
        },
    );
    assert_eq!(p.exited().await, Some(3));
    assert_eq!(std::fs::read_to_string(&report).unwrap(), "1|0|c d");
}

// --- quoteWindowsArg ---

#[test]
fn quotes_only_when_needed_and_escapes_quotes_and_trailing_backslashes() {
    assert_eq!(quote_windows_arg("/install"), "/install");
    assert_eq!(quote_windows_arg(""), "\"\"");
    assert_eq!(
        quote_windows_arg("C:\\Program Files\\app.exe"),
        "\"C:\\Program Files\\app.exe\""
    );
    assert_eq!(quote_windows_arg("C:\\a b\\"), "\"C:\\a b\\\\\"");
    assert_eq!(quote_windows_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
}

// --- runElevated ---

#[tokio::test]
async fn runs_an_encoded_start_process_verb_run_as_script_and_returns_the_exit_code() {
    type Call = (String, Vec<String>, Option<RunnerOptions>);
    let calls: Arc<Mutex<Vec<Call>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let run: Runner = Arc::new(move |file, args, options| {
        recorded
            .lock()
            .unwrap()
            .push((file.to_string(), args.to_vec(), options));
        async move {
            Ok(RunnerResult {
                code: Some(3010),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        .boxed()
    });
    let code = run_elevated(
        "C:\\Owner's Games\\vc_redist.x64.exe",
        &strings(&["/install", "/passive", "C:\\a b"]),
        Some(run),
        ElevatedScriptOptions::default(),
    )
    .await;
    assert_eq!(code, Some(3010));
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let (file, args, options) = &calls[0];
    assert_eq!(file, "powershell.exe");
    assert_eq!(
        args[..5].to_vec(),
        strings(&[
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand"
        ])
    );
    assert_eq!(
        options.as_ref().and_then(|o| o.timeout_ms),
        Some(30 * 60 * 1000)
    );
    let script = decode(args);
    assert!(script.contains(
        "$p = Start-Process -FilePath 'C:\\Owner''s Games\\vc_redist.x64.exe' -ArgumentList '/install /passive \"C:\\a b\"' -Verb RunAs -Wait -PassThru"
    ));
    assert!(script.contains("exit $p.ExitCode"));
    assert!(script.contains("exit 1223"));
    assert!(script.contains("cancel+ed by the user"));
}

#[test]
fn omits_argument_list_when_there_are_no_arguments_and_doubles_quotes_in_arguments() {
    assert!(
        !elevated_script("C:\\app.exe", &[], ElevatedScriptOptions::default())
            .contains("-ArgumentList")
    );
    assert!(elevated_script(
        "C:\\app.exe",
        &strings(&["it's"]),
        ElevatedScriptOptions::default()
    )
    .contains("-ArgumentList 'it''s'"));
}

#[test]
fn hides_the_elevated_window_only_when_asked_installers_keep_their_progress_window() {
    assert!(
        !elevated_script("C:\\app.exe", &[], ElevatedScriptOptions::default())
            .contains("-WindowStyle")
    );
    assert!(elevated_script(
        "C:\\app.exe",
        &[],
        ElevatedScriptOptions { hidden: Some(true) }
    )
    .contains("-Verb RunAs -WindowStyle Hidden -Wait -PassThru"));
}

#[tokio::test]
async fn returns_null_when_power_shell_could_not_run() {
    let run: Runner = Arc::new(|_file, _args, _options| {
        async move {
            Ok(RunnerResult {
                code: None,
                stdout: String::new(),
                stderr: "spawn failed".to_string(),
            })
        }
        .boxed()
    });
    assert_eq!(
        run_elevated(
            "C:\\app.exe",
            &[],
            Some(run),
            ElevatedScriptOptions::default()
        )
        .await,
        None
    );
}

// --- startHidden ---

/// `process.kill(pid, 0)` not throwing.
async fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 sends nothing; it only asks whether the process exists.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let r = run_program(
            "tasklist",
            &strings(&["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]),
            no_options(),
        )
        .await;
        r.stdout.contains(&format!(",\"{pid}\","))
    }
}

#[tokio::test]
async fn resolves_exited_with_the_exit_code_without_waiting_at_start() {
    let p = start_hidden(
        Path::new(&node()),
        &strings(&["-e", "setTimeout(() => process.exit(7), 50)"]),
        StartHiddenOptions { cwd: dirname() },
    );
    assert_eq!(p.exited().await, Some(7));
    p.stop().await;
}

#[tokio::test]
async fn resolves_exited_with_null_when_the_program_cannot_start() {
    let p = start_hidden(
        &dirname().join("no-such-program.exe"),
        &[],
        StartHiddenOptions { cwd: dirname() },
    );
    assert_eq!(p.exited().await, None);
    p.stop().await;
}

#[tokio::test]
async fn stop_kills_the_process_tree_and_resolves_once_it_exited() {
    let dir = tempfile::Builder::new()
        .prefix("playout-hidden-")
        .tempdir()
        .unwrap();
    let pid_file = dir.path().join("child.pid");
    let script = [
        "const { spawn } = require('child_process')".to_string(),
        "const c = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore' })"
            .to_string(),
        format!(
            "require('fs').writeFileSync({}, String(c.pid))",
            serde_json::to_string(&pid_file.to_string_lossy()).unwrap()
        ),
        "setInterval(() => {}, 1000)".to_string(),
    ]
    .join(";");
    let p = start_hidden(
        Path::new(&node()),
        &["-e".to_string(), script],
        StartHiddenOptions {
            cwd: dir.path().to_path_buf(),
        },
    );
    let mut child_pid: u32 = 0;
    for _ in 0..100 {
        if child_pid != 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        child_pid = tokio::fs::read_to_string(&pid_file)
            .await
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0);
    }
    assert!(child_pid > 0);
    p.stop().await;
    // `exited` has resolved by the time stop() returns.
    let exited = tokio::time::timeout(Duration::from_millis(0), p.exited())
        .await
        .is_ok();
    assert!(exited);
    if cfg!(windows) {
        for _ in 0..40 {
            if !alive(child_pid).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(child_pid).await);
    }
}
