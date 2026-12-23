//! The part of the uninstall outside PlayOut's folders: programs that run from them, and what PlayOut changed in
//! Windows, Steam and RivaTuner. Each change is undone by the code of the feature that made it, from its own record.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use playout_shared::overlay::OverrideStatusState;
use playout_shared::translate_vars;
use playout_shared::upgrades::FoundUpscalerDll;
use serde_json::Value;

use super::{exists, note, Places, Unrestored};
use crate::controller_wake::scripts as controller_wake;
use crate::emulator_setup::run::{
    compressed_power_shell_args, encoded_power_shell_args, run_elevated, run_process,
    RunElevatedOptions, RunOptions,
};
use crate::home_button::game_bar::{create_game_bar_override, CreateGameBarOverrideOptions};
use crate::home_button::io::create_real_io;
use crate::home_button::overrides_store::create_overrides_store;
use crate::home_button::steam_guide::{create_steam_guide_override, SteamGuideDeps};
use crate::i18n::t_main;
use crate::logger::{create_logger, Logger};
use crate::native_host::native_ops::{create_native_ops, NativeOps, NativeOpsDeps};
use crate::overlay::auto_hdr::{create_auto_hdr, reg_command, AutoHdrDeps};
use crate::performance::helper::script::{remove_script, PS_MODULE_PATH_RESET, RTSS_RECORDS_FILE};
use crate::performance::helper_client::{create_helper_client, HelperClientDeps};
use crate::performance::native::create_perf_native;
use crate::performance::profiles::{create_profile_applier, ProfileDeps};
use crate::sleep::wake_sources::{self, WakeSourceLedger};
use crate::streaming::firewall::FIREWALL_GROUP;
use crate::system::power::exec_command;
use crate::system::powershell::ps_quote;
use crate::system::ps_worker::{create_ps_worker, PsWorkerOptions};
use crate::upgrades::dlls::{restore_dlls, DLL_MANIFEST};
use crate::upgrades::optiscaler::{find_opti_scaler_install, remove_opti_scaler};

/// A PowerShell script's output as JSON.
pub(super) async fn power_shell_json(script: &str) -> Option<Value> {
    let result = run_process(
        "powershell.exe",
        &encoded_power_shell_args(script),
        Some(RunOptions {
            timeout_ms: Some(60_000),
            ..Default::default()
        }),
    )
    .await
    .ok()?;
    serde_json::from_str(result.stdout.trim()).ok()
}

/// `@('a', 'b')`: folders, each with the separator that ends it, so that `PlayOut 2` is not in `PlayOut`.
fn folder_list(folders: &[PathBuf]) -> String {
    let list: Vec<String> = folders
        .iter()
        .map(|dir| {
            let text = dir.to_string_lossy();
            ps_quote(&format!("{}\\", text.trim_end_matches('\\')))
        })
        .collect();
    format!("@({})", list.join(","))
}

/// PowerShell: whether a path is in one of `$roots`. No -like or -match: a folder may be called `[Emulators]`.
const IN_ROOTS: &str = "function In($p){foreach($r in $roots){if($p -and $p.StartsWith($r,[StringComparison]::OrdinalIgnoreCase)){return $true}};return $false}";

/// The programs that run from `folders`.
pub(super) async fn programs_in(folders: &[PathBuf]) -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let script = format!(
        "$roots={}\n{IN_ROOTS}\n$l=@(Get-CimInstance Win32_Process -Property ExecutablePath|Where-Object{{In $_.ExecutablePath}}|ForEach-Object{{$_.ExecutablePath}})\nConvertTo-Json -Compress -InputObject $l",
        folder_list(folders)
    );
    match power_shell_json(&script).await {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        // Not known: the sweep then tells what it could not delete.
        _ => Vec::new(),
    }
}

/// End PlayOut's own background tools, which run from `folders`.
pub(super) async fn end_programs(folders: &[PathBuf]) {
    let _ = power_shell_json(&end_script(folders)).await;
}

pub(super) fn end_script(folders: &[PathBuf]) -> String {
    format!(
        "$roots={}\n{IN_ROOTS}\nGet-CimInstance Win32_Process -Property ProcessId,ExecutablePath|Where-Object{{In $_.ExecutablePath}}|ForEach-Object{{Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue}}\n'1'",
        folder_list(folders)
    )
}

/// The firewall rules PlayOut made, and those Windows made for a program in one of `$roots` when it asked whether to
/// allow it: `$rules`, their names. Read from the registry, which needs no administrator and takes no time (the
/// firewall cmdlets take seconds).
fn firewall_rules(roots: &[PathBuf]) -> String {
    format!(
        "$roots={}\n{IN_ROOTS}\n$rules=@()\n$k=[Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\\CurrentControlSet\\Services\\SharedAccess\\Parameters\\FirewallPolicy\\FirewallRules')\nif($k){{foreach($n in $k.GetValueNames()){{$app='';$g='';foreach($f in ([string]$k.GetValue($n)).Split('|')){{if($f.StartsWith('App=')){{$app=[Environment]::ExpandEnvironmentVariables($f.Substring(4))}}elseif($f.StartsWith('EmbedCtxt=')){{$g=$f.Substring(10)}}}};if($g -eq {} -or (($n.StartsWith('TCP Query User') -or $n.StartsWith('UDP Query User')) -and (In $app))){{$rules+=$n}}}};$k.Close()}}",
        folder_list(roots),
        ps_quote(FIREWALL_GROUP)
    )
}

/// What the one administrator step has to do.
#[derive(Debug, Default, Clone)]
pub(super) struct AdminWork {
    pub sleep: Option<WakeSourceLedger>,
    pub controller_wake: Vec<String>,
    pub helper: bool,
    /// RivaTuner is gone: the record of its limits is worth nothing.
    pub forget_rtss: bool,
    /// The folders whose programs' firewall rules go; empty: there are none.
    pub firewall: Vec<PathBuf>,
}

impl AdminWork {
    pub fn is_empty(&self) -> bool {
        self.sleep.is_none()
            && self.controller_wake.is_empty()
            && !self.helper
            && self.firewall.is_empty()
    }
}

/// The bits of the administrator step's exit code: which part failed. (Not 1 and 2 alone: PowerShell's own failures.)
const FAILED_BASE: i32 = 64;
const FAILED_SLEEP: i32 = 1;
const FAILED_CONTROLLER: i32 = 2;
const FAILED_HELPER: i32 = 4;
const FAILED_FIREWALL: i32 = 8;

/// One script for one administrator prompt. The features' own scripts each end with `exit`, so each runs as a process
/// of its own; they travel inside the command line, never in a file another program could change.
pub(super) fn admin_script(work: &AdminWork) -> String {
    let mut lines: Vec<String> = vec![
        // Nothing run as administrator may come from a module folder the user can write to.
        PS_MODULE_PATH_RESET.to_string(),
        "$ErrorActionPreference='Continue'".to_string(),
        "$failed=0".to_string(),
        "$ps=[Environment]::SystemDirectory+'\\WindowsPowerShell\\v1.0\\powershell.exe'".to_string(),
        "function Run($s){& $ps -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand ([Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($s)))|Out-Null;return $LASTEXITCODE}".to_string(),
    ];
    let mut run = |script: String, bit: i32| {
        lines.push(format!(
            "if((Run {}) -ne 0){{$failed=$failed -bor {bit}}}",
            ps_quote(&script)
        ));
    };
    if let Some(ledger) = &work.sleep {
        run(wake_sources::revert_script(ledger), FAILED_SLEEP);
    }
    if !work.controller_wake.is_empty() {
        run(
            controller_wake::revert_script(&work.controller_wake),
            FAILED_CONTROLLER,
        );
    }
    if work.helper {
        run(remove_script(), FAILED_HELPER);
        lines.extend([
            // The trace session of the helper's PresentMon outlives it until Windows restarts.
            "& ([Environment]::SystemDirectory+'\\logman.exe') stop PlayOutFps -ets 2>&1|Out-Null".to_string(),
            "$pd=Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'PlayOut'".to_string(),
            format!("$rec=Join-Path $pd {}", ps_quote(RTSS_RECORDS_FILE)),
            if work.forget_rtss {
                "Remove-Item -LiteralPath $rec -Force -ErrorAction SilentlyContinue".to_string()
            } else {
                String::new()
            },
            // A file of the folder may be held a moment after the task ended: a few more tries. rmdir removes a
            // junction as a link. The record of RivaTuner limits that could not be put back stays.
            "for($i=0;$i -lt 20 -and (Test-Path -LiteralPath $pd);$i++){if(Test-Path -LiteralPath $rec){break};& ([Environment]::SystemDirectory+'\\cmd.exe') /d /c rmdir /s /q $pd 2>&1|Out-Null;if(Test-Path -LiteralPath $pd){Start-Sleep -Milliseconds 500}}".to_string(),
            // The user is told of a kept record already.
            format!("if((Test-Path -LiteralPath $pd) -and ((Test-Path -LiteralPath (Join-Path $pd 'PowerHelper')) -or -not (Test-Path -LiteralPath $rec))){{$failed=$failed -bor {FAILED_HELPER}}}else{{$failed=$failed -band (-bnot {FAILED_HELPER})}}"),
            // The task's own folder, when nothing else is in it.
            "try{$t=New-Object -ComObject Schedule.Service;$t.Connect();$t.GetFolder('\\').DeleteFolder('PlayOut',0)}catch{}".to_string(),
        ]);
    }
    if !work.firewall.is_empty() {
        lines.push(firewall_rules(&work.firewall));
        lines.push(format!("if($rules.Count){{try{{Get-NetFirewallRule -ErrorAction Stop|Where-Object{{$rules -contains $_.Name}}|Remove-NetFirewallRule -ErrorAction Stop}}catch{{$failed=$failed -bor {FAILED_FIREWALL}}}}}"));
    }
    lines.push(format!(
        "if($failed){{exit ({FAILED_BASE}+$failed)}}\nexit 0"
    ));
    lines.join("\n")
}

/// Which parts of the administrator step did not work, from its exit code.
pub(super) fn failed_parts(code: Option<i32>) -> i32 {
    match code {
        Some(0) => 0,
        Some(code) if (FAILED_BASE + 1..FAILED_BASE * 2).contains(&code) => code - FAILED_BASE,
        // Declined, or it never ran.
        _ => FAILED_SLEEP | FAILED_CONTROLLER | FAILED_HELPER | FAILED_FIREWALL,
    }
}

async fn sleep_ledger(dir: &Path) -> Option<WakeSourceLedger> {
    let current = wake_sources::read_ledger(&dir.join("wake-sources.json")).await;
    let prior = wake_sources::read_ledger(&dir.join("wake-sources.prior.json")).await;
    let ledger = match prior {
        Some(prior) => wake_sources::merge_ledgers(&prior, current.as_ref()),
        None => current?,
    };
    (!wake_sources::ledger_is_empty(&ledger)).then_some(ledger)
}

/// What `restore` has to know: who this process runs as and, when that is not who is signed in, their name; whether the
/// power helper is there and whose it is; how many firewall rules there are.
pub(super) fn probe_script(roots: &[PathBuf]) -> String {
    format!(
        "{}\n$d=Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'PlayOut'\n$h=Join-Path $d 'PowerHelper'\n$o='';try{{$o=[IO.File]::ReadAllText((Join-Path $h 'user.sid')).Trim()}}catch{{}}\n$u=$null;try{{$s=(Get-Process -Id $PID).SessionId;$x=Get-CimInstance Win32_Process -Filter \"Name='explorer.exe' AND SessionId=$s\"|Select-Object -First 1;if($x){{$w=(Invoke-CimMethod -InputObject $x -MethodName GetOwnerSid).Sid;if($w -and $w -ne [Security.Principal.WindowsIdentity]::GetCurrent().User.Value){{$u=(Invoke-CimMethod -InputObject $x -MethodName GetOwner).User}}}}}}catch{{}}\n[pscustomobject]@{{other=$u;sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value;helper=(Test-Path -LiteralPath $d);owner=$o;rtss=((Test-Path -LiteralPath (Join-Path $h {rtss})) -or (Test-Path -LiteralPath (Join-Path $d {rtss})));firewall=$rules.Count}}|ConvertTo-Json -Compress",
        firewall_rules(roots),
        rtss = ps_quote(RTSS_RECORDS_FILE)
    )
}

/// Undo everything there is a record of.
pub(super) async fn restore(places: &Places, notes: &mut Vec<String>) -> Unrestored {
    let log = create_logger("uninstall");
    let mut left = Unrestored::default();

    restore_game_upgrades(places, notes).await;
    restore_power_profile(places, &log, notes, &mut left).await;
    restore_home_button(places, &log, notes, &mut left).await;
    restore_auto_hdr(places, notes).await;

    let roots = [places.install.clone(), places.user_data.clone()];
    // Who is signed in, whose power helper is installed, and whether there are firewall rules.
    let probe = power_shell_json(&probe_script(&roots)).await;
    if probe.is_none() {
        notes.push(t_main("mainApp.uninstall.system", None));
    }
    let probe = probe.unwrap_or_default();
    let text = |key: &str| probe.get(key).and_then(Value::as_str).unwrap_or_default();
    let yes = |key: &str| probe.get(key).and_then(Value::as_bool).unwrap_or(false);
    let sid = text("sid");
    let owner = text("owner");
    if let Some(user) = probe.get("other").and_then(Value::as_str) {
        // Installed for all users and approved by another account: this process sees that account's data.
        notes.push(t_main(
            "mainApp.uninstall.otherAccount",
            Some(&translate_vars! { "user" => user }),
        ));
    }
    // Another Windows user's helper is theirs.
    let helper = yes("helper") && (owner.is_empty() || owner == sid);
    let forget_rtss = helper && stop_helper(sid, yes("rtss"), &log, notes).await;

    let work = AdminWork {
        sleep: sleep_ledger(&places.user_data.join("sleep")).await,
        controller_wake: controller_ledger(&places.user_data.join("controller-wake")).await,
        helper,
        forget_rtss,
        firewall: if probe.get("firewall").and_then(Value::as_i64).unwrap_or(0) > 0 {
            roots.to_vec()
        } else {
            Vec::new()
        },
    };
    if !work.is_empty() {
        let code = run_elevated(
            "powershell.exe",
            &compressed_power_shell_args(&admin_script(&work)),
            None,
            RunElevatedOptions { hidden: Some(true) },
        )
        .await;
        let failed = failed_parts(code);
        left.sleep = work.sleep.is_some() && failed & FAILED_SLEEP != 0;
        left.controller_wake = !work.controller_wake.is_empty() && failed & FAILED_CONTROLLER != 0;
        let helper_left = work.helper && failed & FAILED_HELPER != 0;
        let firewall_left = !work.firewall.is_empty() && failed & FAILED_FIREWALL != 0;
        if (left.sleep || left.controller_wake || helper_left || firewall_left) && !probe.is_null()
        {
            notes.push(t_main("mainApp.uninstall.system", None));
        }
    }
    left
}

async fn controller_ledger(dir: &Path) -> Vec<String> {
    match tokio::fs::read(dir.join("ledger.json")).await {
        Ok(bytes) => {
            controller_wake::parse_ledger(&String::from_utf8_lossy(&bytes)).unwrap_or_default()
        }
        Err(_) => Vec::new(),
    }
}

/// A PlayOut that was ended instead of closed left its power mode and processor limits in place.
async fn restore_power_profile(
    places: &Places,
    log: &Logger,
    notes: &mut Vec<String>,
    left: &mut Unrestored,
) {
    let state_file = places.user_data.join("performance").join("before.json");
    if !exists(&state_file).await {
        return;
    }
    let worker = Arc::new(create_ps_worker(PsWorkerOptions {
        log: log.clone(),
        init: Some(crate::performance::native::PERF_NATIVE_INIT.to_string()),
        exe: None,
        idle_ms: None,
        keep_warm: None,
    }));
    let applier = create_profile_applier(ProfileDeps {
        native: Arc::new(create_perf_native(worker.clone())),
        run: Arc::new(|file: &str, args: &[String], timeout_ms: u64| {
            let (file, args) = (file.to_string(), args.to_vec());
            Box::pin(async move { exec_command(&file, &args, timeout_ms).await })
        }),
        state_file,
        log: log.clone(),
        now: None,
    });
    let problems = applier.restore().await;
    worker.dispose();
    if !problems.is_empty() {
        left.power_profile = true;
        notes.push(note(
            "mainApp.uninstall.powerProfile",
            "error",
            problems.join("; "),
        ));
    }
}

/// Steam's Guide button and overlay, and Xbox Game Bar's keys. Steam is closed for it and started again.
async fn restore_home_button(
    places: &Places,
    log: &Logger,
    notes: &mut Vec<String>,
    left: &mut Unrestored,
) {
    let dir = places.user_data.join("home-button");
    if !exists(&dir.join("overrides.json")).await {
        return;
    }
    let dir = dir.to_string_lossy().into_owned();
    let io = create_real_io();
    let store = create_overrides_store(io.clone(), &dir);
    let record = store.read().await.unwrap_or_default();
    if record.game_bar.is_some() {
        let game_bar = create_game_bar_override(CreateGameBarOverrideOptions {
            run: io.run(),
            store: store.clone(),
            log: log.clone(),
        });
        let status = game_bar.restore().await;
        if status.state != OverrideStatusState::Off {
            left.home_button = true;
            notes.push(note(
                "mainApp.uninstall.gameBar",
                "error",
                status
                    .message
                    .unwrap_or_else(|| status.state.as_str().to_string()),
            ));
        }
    }
    if record.steam.is_some() || record.steam_closed.is_some() {
        let mut deps = SteamGuideDeps::new(io, store, &dir, log.clone());
        // Nobody is left to start Steam again later: wait for a slow one here.
        deps.shutdown_timeout_ms = Some(5 * 60_000);
        let steam = create_steam_guide_override(deps);
        steam.recover().await;
        let status = steam.restore(None).await;
        if status.state != OverrideStatusState::Off {
            left.home_button = true;
            notes.push(note(
                "mainApp.uninstall.steam",
                "error",
                status
                    .message
                    .unwrap_or_else(|| status.state.as_str().to_string()),
            ));
        }
    }
}

/// Windows' Auto HDR, when a session ended without putting it back (`$autoHdr.before` of overlay/game-extras.json).
async fn restore_auto_hdr(places: &Places, notes: &mut Vec<String>) {
    let file = places.user_data.join("overlay").join("game-extras.json");
    let Some(mut extras) = super::read_json(&file).await else {
        return;
    };
    let Some(record) = extras
        .get_mut(crate::overlay::game_extras_store::AUTO_HDR_KEY)
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let Some(before) = record.remove("before") else {
        return;
    };
    let written = create_auto_hdr(AutoHdrDeps {
        run: Arc::new(reg_command),
        read: None,
    })
    .write(before.as_bool().unwrap_or(false))
    .await;
    match written {
        // A PlayOut installed again must not put it back a second time.
        Ok(_) => {
            let _ = tokio::fs::write(&file, extras.to_string()).await;
        }
        Err(err) => notes.push(note("mainApp.uninstall.autoHdr", "error", err.to_string())),
    }
}

/// A game PlayOut paused (the overlay, or sleep) runs again: PlayOut may have been ended before it could do that. Only
/// that very process: its start time has to match.
pub(super) async fn resume_paused(user_data: &Path) {
    let mut ops = None;
    for file in [
        user_data.join("sleep").join("frozen.json"),
        user_data.join("overlay").join("paused.json"),
    ] {
        let Some(record) = super::read_json(&file).await else {
            continue;
        };
        let number = |key: &str| record.get(key).and_then(Value::as_i64).filter(|n| *n > 0);
        let (Some(pid), Some(created)) = (number("pid"), number("created")) else {
            continue;
        };
        let ops = ops.get_or_insert_with(|| {
            create_native_ops(NativeOpsDeps {
                log: create_logger("uninstall"),
                runner: None,
                idle_ms: None,
                keep_warm: None,
            })
        });
        let result = ops.pause_process(pid, false, Some(created)).await;
        if result.ok || result.error.as_deref() == Some("gone") {
            let _ = tokio::fs::remove_file(&file).await;
        }
    }
    if let Some(ops) = ops {
        ops.dispose();
    }
}

/// The folders the library's games are installed in.
pub(super) fn install_dirs(library: &Value) -> Vec<PathBuf> {
    fn collect(value: &Value, into: &mut Vec<PathBuf>) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    match value.as_str() {
                        Some(dir) if key == "installDir" => {
                            let dir = PathBuf::from(dir);
                            if dir.is_absolute() && !into.contains(&dir) {
                                into.push(dir);
                            }
                        }
                        _ => collect(value, into),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| collect(item, into)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    collect(library.get("games").unwrap_or(&Value::Null), &mut out);
    out
}

/// OptiScaler and newer upscaler files that the Upgrade menu put into games' own folders: the games' files go back
/// from the copies beside them. Each is done from PlayOut's record in that folder, which leaves files changed since
/// alone.
async fn restore_game_upgrades(places: &Places, notes: &mut Vec<String>) {
    let Some(library) = super::read_json(&places.user_data.join("library.json")).await else {
        return;
    };
    let deleted = places.deleted_roots();
    let dirs: Vec<PathBuf> = install_dirs(&library)
        .into_iter()
        .filter(|dir| dir.is_dir() && !deleted.iter().any(|root| dir.starts_with(root)))
        .collect();
    let found: Vec<Option<String>> = futures::stream::iter(dirs)
        .map(|dir| async move {
            let mut problem = None;
            // Looking through a large game takes a moment; only the looking may be cut short.
            let look = find_opti_scaler_install(&dir, None);
            match tokio::time::timeout(Duration::from_secs(60), look).await {
                Ok(None) => {}
                Ok(Some(_)) => {
                    if let Err(err) = remove_opti_scaler(&dir, None).await {
                        problem = Some(err.to_string());
                    }
                }
                Err(_) => problem = Some("OptiScaler".to_string()),
            }
            if exists(&dir.join(DLL_MANIFEST)).await {
                let result = restore_dlls(&dir, &[] as &[FoundUpscalerDll], None).await;
                if let Some(failed) = result.failed.first() {
                    problem = Some(format!("{}: {}", failed.rel_path, failed.reason));
                }
            }
            problem.map(|problem| {
                t_main(
                    "mainApp.uninstall.gameUpgrade",
                    Some(&translate_vars! { "path" => dir.display().to_string(), "error" => problem }),
                )
            })
        })
        .buffer_unordered(6)
        .collect()
        .await;
    notes.extend(found.into_iter().flatten());
}

/// Before the power helper goes: the processor's own watt limits, and RivaTuner's profiles. Whether the record of those
/// can go because RivaTuner itself is gone.
async fn stop_helper(sid: &str, rtss: bool, log: &Logger, notes: &mut Vec<String>) -> bool {
    let client = match create_helper_client(HelperClientDeps {
        sid: sid.to_string(),
        log: log.clone(),
        ..HelperClientDeps::default()
    }) {
        Ok(client) => client,
        Err(err) => {
            log.warn(format!("no power helper client: {err}"));
            return false;
        }
    };
    let _ = client.restore().await;
    let mut forget = false;
    if rtss {
        if let Err(err) = client.rtss_restore().await {
            let err = err.to_string();
            forget = err.contains(RTSS_NOT_INSTALLED);
            if !forget {
                notes.push(note("mainApp.uninstall.rtss", "error", err));
            }
        }
    }
    client.close();
    forget
}

/// The helper's own words (performance/helper/csharp.rs NotInstalled).
const RTSS_NOT_INSTALLED: &str = "RivaTuner Statistics Server is not installed";

/// PlayOut's own values in HKEY_CURRENT_USER: launch at login, the folder it runs from, and links registered by
/// programs that were in the deleted folder.
pub(super) async fn clean_registry(roots: &[PathBuf], folder_too: bool) {
    let _ = power_shell_json(&registry_script(roots, folder_too)).await;
}

pub(super) fn registry_script(roots: &[PathBuf], folder_too: bool) -> String {
    let own_key = if folder_too {
        "Remove-Item -LiteralPath 'HKCU:\\Software\\PlayOut' -Recurse -Force"
    } else {
        ""
    };
    format!(
        "$ErrorActionPreference='SilentlyContinue'\n$roots={roots}\n{IN_ROOTS}\nforeach($k in 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run','HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run'){{Remove-ItemProperty -LiteralPath $k -Name {id} -Force}}\n{own_key}\nforeach($k in Get-ChildItem -LiteralPath 'HKCU:\\Software\\Classes'|Where-Object{{$_.PSChildName.StartsWith('discord-')}}){{$c=(Get-ItemProperty -LiteralPath ($k.PSPath+'\\shell\\open\\command')).'(default)';if($c -and (In $c.TrimStart('\"'))){{Remove-Item -LiteralPath $k.PSPath -Recurse -Force}}}}\n'1'",
        roots = folder_list(roots),
        id = ps_quote(crate::host::APP_USER_MODEL_ID),
    )
}
