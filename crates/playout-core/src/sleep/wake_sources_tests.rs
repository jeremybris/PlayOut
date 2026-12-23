// Port of src/main/sleep/wake-sources.test.ts.

use super::wake_sources::{
    apply_script, merge_ledgers, parse_ledger, revert_script, PowerChange, WakeSourceLedger,
    EMPTY_LEDGER, HIBERNATE_AFTER_S, POWER_RULES,
};

const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
const SUB_NONE: &str = "fea3413e-7e05-4911-9a71-700331f1c294";
const SUB_SLEEP: &str = "238c9fa8-0aad-41ed-83f4-97be242c8f20";
const CONNECTIVITY: &str = "f15576e8-98b7-4186-b944-eafa664402d9";
const HIBERNATE_IDLE: &str = "9d7815a6-7ee4-497e-8888-515a05f02364";

fn standby() -> PowerChange {
    PowerChange {
        scheme: BALANCED.to_string(),
        sub: SUB_NONE.to_string(),
        setting: CONNECTIVITY.to_string(),
        target: 0,
        ac: Some(1),
        dc: Some(2),
    }
}

fn hibernate_idle() -> PowerChange {
    PowerChange {
        scheme: BALANCED.to_string(),
        sub: SUB_SLEEP.to_string(),
        setting: HIBERNATE_IDLE.to_string(),
        target: 172_800,
        ac: Some(0),
        dc: None,
    }
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[track_caller]
fn assert_contains(text: &str, part: &str) {
    assert!(text.contains(part), "{part:?} is not in:\n{text}");
}

// --- the wake-source ledger ------------------------------------------------------------------------------------------

#[test]
fn keeps_only_well_formed_entries_and_reads_0_1_98_ledgers() {
    assert_eq!(
        parse_ledger(&format!(
            "\u{FEFF}{{\"devices\":[\"Wi-Fi\",3,\"\"],\"hibernate\":{{\"scheme\":\"{BALANCED}\",\"ac\":0,\"dc\":-1}}}}"
        )),
        Some(WakeSourceLedger {
            devices: strings(&["Wi-Fi"]),
            power: vec![hibernate_idle()],
            hibernation: false,
            maintenance_wake: None,
        })
    );
    let text = serde_json::json!({
        "devices": [],
        "power": [
            standby(),
            PowerChange { sub: "x; rm".to_string(), ..standby() },
            PowerChange { ac: None, dc: None, ..standby() },
        ],
        "hibernation": true,
        "maintenanceWake": 1
    })
    .to_string();
    assert_eq!(
        parse_ledger(&text),
        Some(WakeSourceLedger {
            devices: vec![],
            power: vec![standby()],
            hibernation: true,
            maintenance_wake: Some(1),
        })
    );
    assert_eq!(
        parse_ledger(r#"{"devices":[],"hibernate":{"scheme":"x; rm"}}"#),
        Some(EMPTY_LEDGER)
    );
    assert_eq!(parse_ledger("not json"), None);
}

#[test]
fn merges_an_earlier_ledger_whose_original_values_win() {
    let merged = merge_ledgers(
        &WakeSourceLedger {
            devices: strings(&["A"]),
            power: vec![standby()],
            hibernation: true,
            maintenance_wake: None,
        },
        Some(&WakeSourceLedger {
            devices: strings(&["A", "B"]),
            power: vec![PowerChange {
                ac: Some(0),
                ..standby()
            }],
            hibernation: false,
            maintenance_wake: Some(1),
        }),
    );
    assert_eq!(
        merged,
        WakeSourceLedger {
            devices: strings(&["A", "B"]),
            power: vec![standby()],
            hibernation: true,
            maintenance_wake: Some(1),
        }
    );
    // Per side: what only the new run changed keeps the value it found.
    let side = |ac, dc| WakeSourceLedger {
        power: vec![PowerChange {
            ac,
            dc,
            ..standby()
        }],
        ..EMPTY_LEDGER
    };
    assert_eq!(
        merge_ledgers(&side(Some(1), None), Some(&side(None, Some(2)))).power,
        vec![standby()]
    );
}

#[test]
fn quotes_device_names_in_the_revert_script_they_are_powershell_literals_never_code() {
    let s = revert_script(&WakeSourceLedger {
        devices: strings(&[r"Bob's NIC'; Remove-Item C:\"]),
        ..EMPTY_LEDGER
    });
    assert_contains(
        &s,
        r"powercfg -deviceenablewake 'Bob''s NIC''; Remove-Item C:\'",
    );
}

#[test]
fn reverts_each_setting_only_while_it_is_still_what_playout_set_and_hibernation_only_when_playout_turned_it_on(
) {
    let s = revert_script(&WakeSourceLedger {
        devices: strings(&["Wi-Fi"]),
        power: vec![standby()],
        hibernation: true,
        maintenance_wake: Some(1),
    });
    assert_contains(
        &s,
        &format!("if ($vals[0] -eq 0) {{ powercfg /setacvalueindex '{BALANCED}'"),
    );
    assert_contains(
        &s,
        &format!("'{CONNECTIVITY}' 2; if ($LASTEXITCODE -ne 0) {{ $failed++ }} }}"),
    );
    assert_contains(&s, "powercfg /hibernate off");
    assert_contains(&s, "if ($present -contains 'Wi-Fi')");
    assert_contains(&s, "-Name WakeUp -Value 1");
    assert!(!revert_script(&EMPTY_LEDGER).contains("hibernate"));
}

#[test]
fn disarms_only_network_adapters_and_fingerprint_readers_and_pauses_standby_wake_timers_and_away_mode(
) {
    let s = apply_script(r"C:\Users\x\AppData\Roaming\playout\sleep\wake-sources.json");
    assert_contains(
        &s,
        "if ($class -ne 'Net' -and $class -ne 'Biometric') { continue }",
    );
    assert_contains(&s, CONNECTIVITY);
    assert_contains(&s, "bd3b718a-0680-4d9d-8ab2-e1d2b4ac806d");
    assert_contains(&s, "25dfa149-5dd1-4736-b5ab-e8a37b5b8187");
    assert_contains(&s, "if ($v -eq 0 -or $v -gt 172800)");
    assert_contains(&s, "powercfg /hibernate on");
    assert_contains(&s, "($ram * 0.4 + 10GB)");
}

/// Not in the original, which built the condition from the constant.
#[test]
fn the_hibernate_rule_compares_with_its_own_target() {
    let rule = &POWER_RULES[3];
    assert_eq!(rule.target, HIBERNATE_AFTER_S);
    assert_eq!(
        rule.when,
        format!("$v -eq 0 -or $v -gt {HIBERNATE_AFTER_S}")
    );
}

// --- the scripts on real PowerShell ----------------------------------------------------------------------------------

#[cfg(windows)]
mod real_power_shell {
    use std::process::{Output, Stdio};
    use std::time::Duration;

    use base64::Engine as _;

    use super::*;
    use crate::emulator_setup::run::{
        compressed_power_shell_args, elevated_script, encoded_power_shell_args, quote_windows_arg,
        ElevatedScriptOptions, MAX_COMMAND_LINE,
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// `spawnSync('powershell.exe', args, { timeout: 60_000, windowsHide: true })`.
    async fn power_shell(args: Vec<String>) -> Output {
        let run = tokio::process::Command::new("powershell.exe")
            .args(args)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .kill_on_drop(true)
            .output();
        tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .expect("PowerShell answers in time")
            .expect("PowerShell starts")
    }

    fn stdout(ps: &Output) -> String {
        String::from_utf8_lossy(&ps.stdout).trim().to_string()
    }

    /// The line of the apply script that reads the standby connectivity.
    fn connectivity_line() -> String {
        apply_script(r"C:\x.json")
            .split('\n')
            .find(|l| l.contains(CONNECTIVITY) && l.contains("$vals ="))
            .expect("the script reads the setting")
            .trim()
            .to_string()
    }

    #[tokio::test]
    async fn parse_without_errors_nothing_is_run() {
        let scripts = [
            apply_script(r"C:\Users\O'Brien\sleep\wake-sources.json"),
            revert_script(&WakeSourceLedger {
                devices: strings(&["Intel(R) Wi-Fi 6E AX211 160MHz"]),
                power: vec![standby(), hibernate_idle()],
                hibernation: true,
                maintenance_wake: Some(1),
            }),
        ];
        let mut check = vec!["$out = @()".to_string()];
        check.extend(scripts.iter().map(|s| {
            format!(
                "$t = $null; $e = $null; [void][Management.Automation.Language.Parser]::ParseInput([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')), [ref]$t, [ref]$e); $out += ,@($e | ForEach-Object {{ $_.Message }})",
                base64::engine::general_purpose::STANDARD.encode(s)
            )
        }));
        check.push("ConvertTo-Json -InputObject $out -Compress".to_string());
        check.push("exit 0".to_string());
        let ps = power_shell(compressed_power_shell_args(&check.join("\n"))).await;
        assert_eq!(
            ps.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&ps.stderr)
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stdout(&ps)).unwrap(),
            serde_json::json!([[], []])
        );
    }

    #[tokio::test]
    async fn reads_the_values_whatever_the_windows_language_and_the_last_two_for_a_range_setting() {
        let script = [
            // powercfg stands in: German labels, and a range setting's minimum, maximum and step first.
            "function powercfg { 'Minimaler möglicher Wert: 0x00000000'; 'Maximaler möglicher Wert: 0xffffffff'; 'Schrittweite: 0x00000001'; 'Aktueller Wechselstrom-Einstellungsindex: 0x00000001'; 'Aktueller Gleichstrom-Einstellungsindex: 0x00000002' }",
            "$scheme = \"x\"",
            &connectivity_line(),
            "$vals -join \",\"",
        ]
        .join("\n");
        let ps = power_shell(encoded_power_shell_args(&script)).await;
        assert_eq!(stdout(&ps), "1,2");
    }

    #[tokio::test]
    async fn fits_on_a_windows_command_line_once_wrapped_for_elevation_and_keeps_its_exit_code() {
        let args = encoded_power_shell_args(&elevated_script(
            "powershell.exe",
            &compressed_power_shell_args(&apply_script(r"C:\Users\O'Brien\a.json")),
            ElevatedScriptOptions { hidden: Some(true) },
        ));
        let line = std::iter::once("powershell.exe")
            .chain(args.iter().map(String::as_str))
            .map(quote_windows_arg)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            (line.encode_utf16().count() as f64) < MAX_COMMAND_LINE as f64 * 0.75,
            "{} characters",
            line.len()
        );
        let run = power_shell(compressed_power_shell_args("$x = 1\nexit 2")).await;
        assert_eq!(run.status.code(), Some(2));
        // A script that cannot run is a failure, never 0.
        let broken = power_shell(compressed_power_shell_args("if (")).await;
        assert_eq!(broken.status.code(), Some(1));
    }

    #[tokio::test]
    async fn reads_the_current_values_of_a_hidden_setting_the_way_the_scripts_do_read_only() {
        // The read_values line, run against this PC: two values, AC then DC.
        let script = [
            "$scheme = ([regex]'[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}').Match((powercfg /getactivescheme) -join ' ').Value",
            &connectivity_line(),
            "\"$($vals.Count)\"",
        ]
        .join("\n");
        let ps = power_shell(encoded_power_shell_args(&script)).await;
        // Modern Standby PCs have the setting (two values); others have none.
        let count = stdout(&ps);
        assert!(["0", "2"].contains(&count.as_str()), "{count:?}");
    }
}
