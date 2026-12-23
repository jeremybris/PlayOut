// Port of src/main/streaming/firewall.test.ts.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::oneshot;

use super::firewall::{
    create_host_firewall, firewall_apply_script, firewall_check_script, firewall_problem,
    parse_firewall_check, FirewallCheck, FirewallResult, HostFirewall, HostFirewallDeps,
    WindowsHostFirewall,
};
use crate::emulator_setup::types::RunnerResult;
use crate::logger::Logger;

const EXE: &str = "C:\\Users\\O'Brien\\AppData\\Local\\Programs\\PlayOut\\PlayOut.exe";
const OPEN: &str = r#"{"tcp":true,"udp":true,"blocks":0}"#;
const CLOSED: &str = r#"{"tcp":false,"udp":false,"blocks":0}"#;

fn temp_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("playout-fw-")
        .tempdir()
        .unwrap()
}

fn printed(stdout: impl Into<String>) -> RunnerResult {
    RunnerResult {
        code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

/// A firewall whose scripts answer `checks` and `elevated` in turn, and the elevated scripts it ran.
fn firewall(
    dir: &Path,
    checks: &[&str],
    elevated: &[Option<i32>],
) -> (WindowsHostFirewall, Arc<Mutex<Vec<String>>>) {
    let checks: Arc<Mutex<VecDeque<String>>> =
        Arc::new(Mutex::new(checks.iter().map(|c| c.to_string()).collect()));
    let answers: Arc<Mutex<VecDeque<Option<i32>>>> =
        Arc::new(Mutex::new(elevated.iter().copied().collect()));
    let ran = Arc::new(Mutex::new(Vec::new()));
    let ran_log = ran.clone();
    let fw = create_host_firewall(HostFirewallDeps {
        exe: EXE.into(),
        run_script: Arc::new(move |_script| {
            let stdout = checks.lock().pop_front().unwrap_or_default();
            async move { Ok(printed(stdout)) }.boxed()
        }),
        run_elevated_script: Arc::new(move |script| {
            ran_log.lock().push(script.to_string());
            let code = answers.lock().pop_front().flatten();
            async move { code }.boxed()
        }),
        state_file: dir.join("firewall.json"),
        log: Logger::silent(),
    });
    (fw, ran)
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn asks_nothing_when_the_rules_are_there() {
    let dir = temp_dir();
    let (fw, ran) = firewall(dir.path(), &[OPEN], &[]);
    assert_eq!(fw.ensure(47900, 47901).await.unwrap(), FirewallResult::Ok);
    assert!(ran.lock().is_empty());
}

#[tokio::test]
async fn adds_the_rules_once_with_one_admin_prompt_when_they_are_missing_or_a_block_rule_names_the_exe(
) {
    let dir = temp_dir();
    let (fw, ran) = firewall(dir.path(), &[CLOSED, OPEN], &[Some(0)]);
    assert_eq!(
        fw.ensure(47900, 47901).await.unwrap(),
        FirewallResult::Added
    );
    assert_eq!(
        *ran.lock(),
        vec![firewall_apply_script(47900, 47901, EXE).unwrap()]
    );
    let (blocked, _) = firewall(
        dir.path(),
        &[r#"{"tcp":true,"udp":true,"blocks":1}"#, OPEN],
        &[Some(0)],
    );
    assert_eq!(
        blocked.ensure(47900, 47901).await.unwrap(),
        FirewallResult::Added
    );
}

#[tokio::test]
async fn does_not_ask_again_after_a_declined_prompt_until_hosting_is_switched_on_again() {
    let dir = temp_dir();
    let (fw, ran) = firewall(
        dir.path(),
        &[CLOSED, CLOSED, CLOSED, OPEN],
        &[Some(1223), Some(0)],
    );
    assert_eq!(
        fw.ensure(47900, 47901).await.unwrap(),
        FirewallResult::Declined
    );
    // The file other versions read keeps its shape.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("firewall.json")).unwrap(),
        r#"{"declined":"47900/47901","outcome":"declined"}"#
    );
    assert_eq!(
        fw.ensure(47900, 47901).await.unwrap(),
        FirewallResult::Declined
    );
    assert_eq!(ran.lock().len(), 1);
    fw.forget_declined().await.unwrap();
    assert_eq!(
        fw.ensure(47900, 47901).await.unwrap(),
        FirewallResult::Added
    );
}

#[tokio::test]
async fn does_not_ask_again_after_a_failed_or_unanswered_prompt_either() {
    let dir = temp_dir();
    let (fw, ran) = firewall(dir.path(), &[CLOSED, CLOSED, CLOSED], &[None]);
    assert_eq!(
        fw.ensure(47900, 47901).await.unwrap(),
        FirewallResult::Failed
    );
    assert_eq!(
        fw.ensure(47900, 47901).await.unwrap(),
        FirewallResult::Failed
    );
    assert_eq!(ran.lock().len(), 1);
}

#[tokio::test]
async fn opens_one_prompt_for_overlapping_starts_and_a_decline_from_before_hosting_was_switched_on_again_is_not_kept(
) {
    let dir = temp_dir();
    // The prompts that are up: each is answered through its sender.
    let prompts: Arc<Mutex<Vec<Option<oneshot::Sender<i32>>>>> = Arc::new(Mutex::new(Vec::new()));
    let shown = prompts.clone();
    let fw = create_host_firewall(HostFirewallDeps {
        exe: EXE.into(),
        run_script: Arc::new(|_script| async { Ok(printed(CLOSED)) }.boxed()),
        run_elevated_script: Arc::new(move |_script| {
            let (tx, rx) = oneshot::channel();
            shown.lock().push(Some(tx));
            async move { rx.await.ok() }.boxed()
        }),
        state_file: dir.path().join("firewall.json"),
        log: Logger::silent(),
    });
    let answer = |index: usize, code: i32| {
        let tx = prompts.lock()[index].take().unwrap();
        tx.send(code).unwrap();
    };
    let start = || {
        let fw = fw.clone();
        tokio::spawn(async move { fw.ensure(47900, 47901).await.unwrap() })
    };
    let first = start();
    let second = start();
    wait_for("the first prompt", || prompts.lock().len() == 1).await;
    fw.forget_declined().await.unwrap();
    answer(0, 1223);
    assert_eq!(first.await.unwrap(), FirewallResult::Declined);
    assert_eq!(second.await.unwrap(), FirewallResult::Declined);
    assert_eq!(prompts.lock().len(), 1);
    // Switched on again while that prompt was up: the next start asks again.
    let third = start();
    wait_for("the second prompt", || prompts.lock().len() == 2).await;
    answer(1, 1223);
    assert_eq!(third.await.unwrap(), FirewallResult::Declined);
}

#[tokio::test]
async fn reports_an_unreadable_check() {
    let dir = temp_dir();
    let (fw, _) = firewall(dir.path(), &["oops"], &[]);
    assert_eq!(
        fw.ensure(47900, 47901).await.unwrap(),
        FirewallResult::Unknown
    );
    assert!(firewall_problem(FirewallResult::Declined, 47900)
        .unwrap()
        .contains("switch hosting off and on"));
    assert!(firewall_problem(FirewallResult::Failed, 47900)
        .unwrap()
        .contains("TCP 47900 and UDP 47901"));
    assert_eq!(firewall_problem(FirewallResult::Ok, 47900), None);
    assert_eq!(firewall_problem(FirewallResult::Unknown, 47900), None);
}

#[test]
fn builds_rules_for_every_network_profile_by_port_and_quotes_the_exe_path() {
    let s = firewall_apply_script(47900, 47901, EXE).unwrap();
    assert!(s.contains("-Protocol TCP -LocalPort 47900 -Profile Any"));
    assert!(s.contains("-Protocol UDP -LocalPort 47901 -Profile Any"));
    assert!(s.contains("$exe = 'C:\\Users\\O''Brien\\"));
    assert!(s.contains("Disable-NetFirewallRule"));
    // Only the Block rules Windows made from its prompt; a rule the user made stays.
    assert!(s.contains("$_.Name -match '^(TCP|UDP) Query User\\{'"));
    assert!(firewall_check_script(47900, 47901, EXE)
        .unwrap()
        .contains("Query User\\{"));
    // Curly apostrophes end a PowerShell literal too.
    assert!(
        firewall_apply_script(47900, 47901, "C:\\Users\\O\u{2019}Brien\\PlayOut.exe")
            .unwrap()
            .contains("'C:\\Users\\O\u{2019}\u{2019}Brien\\PlayOut.exe'")
    );
    assert!(!s.contains("Remove-NetFirewallRule -Program"));
    assert!(firewall_apply_script(0, 1, EXE)
        .unwrap_err()
        .to_string()
        .contains("invalid port"));
    assert_eq!(
        parse_firewall_check(OPEN),
        Some(FirewallCheck {
            tcp: true,
            udp: true,
            blocks: 0.0
        })
    );
    assert_eq!(parse_firewall_check(r#"{"tcp":1}"#), None);
}

/// Not in the original: JS `trim` strips a byte order mark, Rust's does not.
#[test]
fn reads_a_check_printed_after_a_byte_order_mark() {
    assert_eq!(
        parse_firewall_check(&format!("\u{feff}{OPEN}\r\n")),
        parse_firewall_check(OPEN)
    );
    assert!(parse_firewall_check(OPEN).is_some());
}

/// The scripts on real PowerShell.
#[cfg(windows)]
mod real_power_shell {
    use base64::Engine as _;
    use serde_json::{json, Value};

    use super::*;
    use crate::emulator_setup::run::{compressed_power_shell_args, run_process, RunOptions};

    async fn power_shell(script: &str, timeout_ms: u64) -> RunnerResult {
        run_process(
            "powershell.exe",
            &compressed_power_shell_args(script),
            Some(RunOptions {
                cwd: None,
                timeout_ms: Some(timeout_ms),
            }),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn parse_without_errors_nothing_is_run() {
        let curly = "C:\\Users\\O\u{2019}Brien\\PlayOut.exe";
        let scripts = [
            firewall_check_script(47900, 47901, EXE).unwrap(),
            firewall_apply_script(47900, 47901, EXE).unwrap(),
            firewall_check_script(47900, 47901, curly).unwrap(),
            firewall_apply_script(47900, 47901, curly).unwrap(),
        ];
        let mut check = vec!["$out = @()".to_string()];
        check.extend(scripts.iter().map(|s| {
            let packed = base64::engine::general_purpose::STANDARD.encode(s);
            format!("$t = $null; $e = $null; [void][Management.Automation.Language.Parser]::ParseInput([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{packed}')), [ref]$t, [ref]$e); $out += ,@($e | ForEach-Object {{ $_.Message }})")
        }));
        check.push("ConvertTo-Json -InputObject $out -Compress".to_string());
        check.push("exit 0".to_string());
        let ps = power_shell(&check.join("\n"), 60_000).await;
        let errors: Value = serde_json::from_str(ps.stdout.trim()).unwrap();
        assert_eq!(errors, json!([[], [], [], []]));
    }

    #[tokio::test]
    async fn reads_this_pcs_rules_without_admin_rights_read_only() {
        let exe = std::env::current_exe().unwrap();
        let script = firewall_check_script(47900, 47901, &exe.to_string_lossy()).unwrap();
        let ps = power_shell(&script, 120_000).await;
        assert_eq!(ps.code, Some(0));
        assert!(parse_firewall_check(&ps.stdout).is_some());
    }
}
