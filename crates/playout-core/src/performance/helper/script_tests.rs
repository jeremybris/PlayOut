use regex::Regex;

use super::script::{
    helper_script, import_modules, install_exit_text, install_script, remove_script,
    InstallScriptFile, InstallScriptModules, InstallScriptOptions, FOLDER_FUNCTIONS, HELPER_TASK,
    INSTALL_EXIT, INSTALL_MODULES, PS_MODULE_PATH_RESET, TASK_DEFINITION,
};
use crate::emulator_setup::run::{
    elevated_script, encoded_power_shell_args, quote_windows_arg, ElevatedScriptOptions,
};
use crate::performance::install::HelperModule;

const SID: &str = "S-1-5-21-3656239912-250964603-1012508381-1001";

fn h1() -> String {
    "a".repeat(64)
}
fn h2() -> String {
    "b".repeat(64)
}
fn h3() -> String {
    "c".repeat(64)
}

fn options() -> InstallScriptOptions {
    InstallScriptOptions {
        helper: InstallScriptFile {
            path: "C:\\Users\\O'Brien\\AppData\\Roaming\\PlayOut\\performance\\downloads\\helper.ps1"
                .to_string(),
            sha256: h1(),
        },
        modules: InstallScriptModules {
            path: "C:\\Users\\x\\AppData\\Roaming\\PlayOut\\performance\\downloads\\modules\\0.2.11\\release_0_2_11.zip"
                .to_string(),
            sha256: h2(),
            module: HelperModule::IntelMsr,
        },
        setup: Some(InstallScriptFile {
            path: "C:\\Users\\x\\cache\\setup\\2.2.0\\PawnIO_setup.exe".to_string(),
            sha256: h3(),
        }),
        user_sid: SID.to_string(),
    }
}

fn no_setup() -> InstallScriptOptions {
    InstallScriptOptions {
        setup: None,
        ..options()
    }
}

fn script_of(o: &InstallScriptOptions) -> String {
    install_script(o).expect("an install script")
}

/// The whole command line run_elevated starts (outer powershell.exe with the Start-Process script).
fn elevated_command_line(script: &str) -> String {
    let inner = encoded_power_shell_args(script);
    let outer = encoded_power_shell_args(&elevated_script(
        "powershell.exe",
        &inner,
        ElevatedScriptOptions::default(),
    ));
    std::iter::once("powershell.exe".to_string())
        .chain(outer)
        .map(|arg| quote_windows_arg(&arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Runs a script in Windows PowerShell (as -EncodedCommand) and returns what it wrote.
#[cfg(windows)]
fn run_power_shell(script: &str) -> String {
    let out = std::process::Command::new("powershell.exe")
        .args(encoded_power_shell_args(script))
        .output()
        .expect("powershell.exe runs");
    if !out.status.success() {
        panic!("{}", String::from_utf8_lossy(&out.stderr));
    }
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// PowerShell's own parser (nothing runs): the parse errors of each script, read from temp files.
#[cfg(windows)]
fn parse_errors(scripts: &[String]) -> Vec<Vec<String>> {
    let dir = tempfile::Builder::new()
        .prefix("playout-ps-parse-")
        .tempdir()
        .unwrap();
    let files: Vec<String> = scripts
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let f = dir.path().join(format!("s{i}.ps1"));
            std::fs::write(&f, s).unwrap();
            f.to_string_lossy().into_owned()
        })
        .collect();
    let check = [
        "$out = @()".to_string(),
        format!(
            "foreach ($f in @({})) {{",
            files
                .iter()
                .map(|f| format!("'{f}'"))
                .collect::<Vec<_>>()
                .join(",")
        ),
        "  $t = [IO.File]::ReadAllText($f, [Text.Encoding]::UTF8)".to_string(),
        "  $tokens = $null; $errors = $null".to_string(),
        "  [void][Management.Automation.Language.Parser]::ParseInput($t, [ref]$tokens, [ref]$errors)"
            .to_string(),
        "  $out += ,@($errors | ForEach-Object { $_.Message })".to_string(),
        "}".to_string(),
        "ConvertTo-Json -InputObject $out -Compress".to_string(),
    ]
    .join("\n");
    let stdout = run_power_shell(&check);
    serde_json::from_str(stdout.trim()).expect("the parser's answer as JSON")
}

// helper.ps1

#[test]
fn is_plain_ascii_powershell_5_1_reads_a_bom_less_script_in_the_ansi_code_page() {
    let text = helper_script();
    let odd: Vec<char> = text
        .chars()
        .filter(|c| {
            let code = *c as u32;
            code > 0x7e || (code < 0x20 && *c != '\t' && *c != '\n' && *c != '\r')
        })
        .collect();
    assert_eq!(odd, Vec::<char>::new());
}

#[test]
fn compiles_the_c_sharp_from_a_single_quoted_here_string_and_runs_the_server() {
    let text = helper_script();
    let lines: Vec<&str> = text.split("\r\n").collect();
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.starts_with(
                "Add-Type -ReferencedAssemblies System.Core, System.Web.Extensions -TypeDefinition @'"
            ))
            .count(),
        1
    );
    // The here-string ends exactly once: no C# line may start with '@.
    assert_eq!(
        lines
            .iter()
            .copied()
            .filter(|l| l.starts_with("'@"))
            .collect::<Vec<_>>(),
        vec!["'@"]
    );
    // Run again a minute after a crash; only what a retry cannot fix (2, 3) ends the script.
    let start = lines
        .iter()
        .position(|l| *l == "while ($true) {")
        .expect("the retry loop");
    let run_loop = &lines[start..];
    assert!(run_loop
        .iter()
        .find(|l| l.contains("[PlayOutPower.Server]::Run("))
        .expect("the server call")
        .contains("$r = [PlayOutPower.Server]::Run($dir, $pawn, 'PlayOut', $sid)"));
    assert!(run_loop.contains(&"  if ($r -eq 2 -or $r -eq 3) { exit $r }"));
    assert!(run_loop.contains(&"  Start-Sleep -Seconds 60"));
    assert_eq!(lines[lines.len() - 2], "}");
    assert!(text.contains("Uninstall\\PawnIO"));
}

#[test]
fn trusts_nothing_from_the_environment_system_modules_only_imported_by_full_path() {
    let text = helper_script();
    let code: Vec<&str> = text
        .split("\r\n")
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    // The very first statement resets PSModulePath to the system folders.
    assert_eq!(code[0], PS_MODULE_PATH_RESET);
    assert_eq!(
        PS_MODULE_PATH_RESET,
        "$env:PSModulePath=$PSHOME+'\\Modules;'+[Environment]::SystemDirectory+'\\WindowsPowerShell\\v1.0\\Modules'"
    );
    let imports = import_modules(&["Microsoft.PowerShell.Utility"]).unwrap();
    assert!(text.contains(&imports));
    assert!(text.find(&imports).unwrap() < text.find("Add-Type").unwrap());
    // No cmdlets of other modules (they would autoload by name), no %ProgramFiles% / %ProgramData%.
    for cmdlet in [
        "Split-Path",
        "Join-Path",
        "New-Item",
        "Get-ItemProperty",
        "Get-Content",
    ] {
        assert!(!text.contains(cmdlet), "{cmdlet}");
    }
    assert!(!Regex::new(r"(?i)\$env:Program").unwrap().is_match(&text));
    assert!(text.contains("[IO.Path]::Combine($dir, 'user.sid')"));
}

// install script

#[test]
fn checks_the_installer_hash_and_signature_before_running_it_silently() {
    let s = script_of(&options());
    assert!(s.contains(&format!(
        "if((Sha $s) -ne '{}'){{exit {}}}",
        h3(),
        INSTALL_EXIT.setup_changed
    )));
    assert!(s.contains("$g.Status -ne 'Valid'"));
    assert!(s.contains("-ArgumentList '-install -silent'"));
    assert!(s.find("Get-AuthenticodeSignature").unwrap() < s.find("Start-Process").unwrap());
    // Run from the admin-only folder (copied there, then checked), never from the user-writable cache.
    assert!(s.contains(
        "$s=Join-Path $d PawnIO_setup.exe;Copy-Item -LiteralPath 'C:\\Users\\x\\cache\\setup\\2.2.0\\PawnIO_setup.exe' -Destination $s -Force"
    ));
    assert!(s.find("M $d 'OICI'").unwrap() < s.find("PawnIO_setup.exe").unwrap());
    assert!(s.contains("-notmatch '(^|,\\s*)CN=namazso\\.eu(,|$)'"));
}

#[test]
fn skips_pawnio_when_it_is_installed() {
    let s = script_of(&no_setup());
    assert!(!s.contains("PawnIO_setup"));
    assert!(!s.contains("Start-Process"));
}

#[test]
fn starts_with_the_system_module_path_and_imports_every_module_it_uses_by_full_path() {
    let s = script_of(&options());
    let lines: Vec<&str> = s.split('\n').collect();
    assert_eq!(lines[0], PS_MODULE_PATH_RESET);
    let imports = import_modules(INSTALL_MODULES).unwrap();
    assert_eq!(
        imports,
        "foreach($n in 'Microsoft.PowerShell.Management','Microsoft.PowerShell.Utility','Microsoft.PowerShell.Security','Microsoft.PowerShell.Archive','ScheduledTasks'){Import-Module \"$PSHOME\\Modules\\$n\\$n.psd1\" -EA Stop}"
    );
    // Imported before the first statement that runs a cmdlet of those modules (function lines only define).
    let uses = Regex::new(r"Join-Path|Get-FileHash|New-Item|Get-Item|^M ").unwrap();
    let first_use = lines
        .iter()
        .position(|l| !l.starts_with("function ") && uses.is_match(l))
        .expect("a first use");
    let import_at = lines
        .iter()
        .position(|l| *l == imports)
        .expect("the imports line");
    assert!(import_at > 0);
    assert!(import_at < first_use);
    assert!(import_modules(&["x;calc"])
        .expect_err("a bad name")
        .to_string()
        .contains("module"));
    // System programs from the system folder, not through PATH or %SystemRoot% / %windir%.
    assert!(
        !Regex::new(r"(?i)\$env:(SystemRoot|windir|ProgramData|ProgramFiles)")
            .unwrap()
            .is_match(&s)
    );
    assert!(s.contains("$cmd=[Environment]::SystemDirectory+'\\cmd.exe'"));
    assert!(
        s.contains("$e=[Environment]::SystemDirectory+'\\WindowsPowerShell\\v1.0\\powershell.exe'")
    );
    assert!(s.contains("& $cmd /d /c rmdir /s /q $p"));
}

#[test]
fn finds_programdata_itself_and_takes_no_folder_from_playout() {
    let s = script_of(&options());
    assert!(s.contains(
        "$pd=Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'PlayOut';$d=Join-Path $pd 'PowerHelper'"
    ));
    assert!(!s.contains("ProgramData\\PlayOut"));
}

#[test]
fn checks_each_folder_it_made_is_a_real_admin_owned_directory_before_using_it() {
    let s = script_of(&options());
    assert!(FOLDER_FUNCTIONS.contains(
        &"function M($p,$i){U $p;New-Item -ItemType Directory -Force -Path $p|Out-Null;V $p;A $p $i;V $p}"
    ));
    for f in FOLDER_FUNCTIONS {
        assert!(s.contains(f), "{f}");
    }
    // ProgramData\PlayOut (this folder only), then PowerHelper (inherited by everything in it).
    assert!(s.contains("M $pd '';M $d 'OICI'"));
    assert!(s.contains(&format!("}}catch{{exit {}}}", INSTALL_EXIT.files)));
    // Nothing is logged into a folder before it passed the check (the log could land in a junction's target).
    assert!(s.contains("function L($m){if($ok){"));
    assert!(s.find("$ok=$true").unwrap() > s.find("M $pd '';M $d 'OICI'").unwrap());
}

#[test]
fn locks_the_folder_down_before_copying_then_checks_every_copied_file() {
    let s = script_of(&options());
    assert!(s.find("M $d 'OICI'").unwrap() < s.find("Copy-Item").unwrap());
    // SYSTEM and Administrators full control, Users read and execute, owner Administrators, protected.
    assert!(s.contains("\"O:BAD:P(A;$i;FA;;;SY)(A;$i;FA;;;BA)(A;$i;0x1200a9;;;BU)\""));
    assert!(s.contains(&format!(
        "if((Sha $t) -ne '{}'){{throw 'helper.ps1 changed'}}",
        h1()
    )));
    assert!(s.contains(&format!(
        "if((Sha $z) -ne '{}'){{throw 'modules changed'}}",
        h2()
    )));
    // PresentMon (Dynamic TDP) comes from next to helper.ps1 into the admin-only folder.
    assert!(
        s.contains("Copy-Item -LiteralPath (Join-Path $cd PresentMon.exe) -Destination $d -Force")
    );
    assert!(s.contains("$_.Name -eq 'IntelMSR.bin'"));
    // Quotes in paths are doubled inside PowerShell literals.
    assert!(s.contains("'C:\\Users\\O''Brien\\AppData"));
}

#[test]
fn registers_a_system_task_that_starts_at_boot_restarts_on_failure_and_starts_it_now() {
    let s = script_of(&options());
    for line in TASK_DEFINITION {
        assert!(s.contains(line), "{line}");
    }
    assert!(TASK_DEFINITION.contains(
        &"$y=([Security.Principal.SecurityIdentifier]'S-1-5-18').Translate([Security.Principal.NTAccount]).Value"
    ));
    assert!(TASK_DEFINITION.contains(
        &"$u=New-ScheduledTaskPrincipal -UserId $y -LogonType ServiceAccount -RunLevel Highest"
    ));
    assert!(!s.contains(&format!("-UserId '{SID}'")));
    assert!(TASK_DEFINITION.contains(&"$b=New-ScheduledTaskTrigger -AtStartup"));
    assert!(s.contains("-RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1)"));
    assert!(s.contains("$tp='\\PlayOut\\';$tn='PowerHelper'"));
    assert!(s.contains(
        "Register-ScheduledTask -TaskPath $tp -TaskName $tn -Action $c -Principal $u -Trigger $b -Settings $w -Force"
    ));
    assert!(
        s.find("Start-ScheduledTask -TaskPath $tp -TaskName $tn")
            .unwrap()
            > s.find("Register-ScheduledTask").unwrap()
    );
    // The user's SID goes into the admin-only folder, for the pipe's ACL.
    assert!(s.contains(&format!(
        "[IO.File]::WriteAllText((Join-Path $d 'user.sid'),'{SID}')"
    )));
    assert_eq!(HELPER_TASK, "\\PlayOut\\PowerHelper");
}

#[test]
fn refuses_a_bad_sid_or_hash() {
    let bad_sid = InstallScriptOptions {
        user_sid: "S-1-5-21-1-2-3-1001'; calc".to_string(),
        ..options()
    };
    assert!(install_script(&bad_sid)
        .expect_err("a bad SID")
        .to_string()
        .contains("SID"));
    let bad_hash = InstallScriptOptions {
        helper: InstallScriptFile {
            path: "x".to_string(),
            sha256: "zz".to_string(),
        },
        ..options()
    };
    assert!(install_script(&bad_hash)
        .expect_err("a bad hash")
        .to_string()
        .contains("SHA"));
}

#[test]
fn fits_on_the_command_line_run_elevated_builds_32767_characters() {
    let long = format!(
        "C:\\Users\\{}\\AppData\\Roaming\\PlayOut\\performance\\downloads",
        "a".repeat(60)
    );
    let s = script_of(&InstallScriptOptions {
        helper: InstallScriptFile {
            path: format!("{long}\\helper.ps1"),
            sha256: h1(),
        },
        modules: InstallScriptModules {
            path: format!("{long}\\modules\\0.2.11\\release_0_2_11.zip"),
            sha256: h2(),
            module: HelperModule::RyzenSmu,
        },
        setup: Some(InstallScriptFile {
            path: format!("{long}\\setup\\2.2.0\\PawnIO_setup.exe"),
            sha256: h3(),
        }),
        user_sid: SID.to_string(),
    });
    // Files under the cache folder are named relative to it.
    assert!(s.contains("(Join-Path $cd 'modules\\0.2.11\\release_0_2_11.zip')"));
    assert!(elevated_command_line(&s).encode_utf16().count() < 32_000);
}

// remove script

#[test]
fn stops_and_deletes_the_task_and_the_folder_and_leaves_pawnio_alone() {
    let s = remove_script();
    assert!(s.contains(
        "Unregister-ScheduledTask -TaskPath '\\PlayOut\\' -TaskName 'PowerHelper' -Confirm:$false"
    ));
    assert!(s.contains("& $cmd /d /c rmdir /s /q $d"));
    assert!(!s.contains("Remove-Item"));
    assert!(!Regex::new(r"(?i)PawnIO").unwrap().is_match(&s));
    assert_eq!(s.split('\n').next().unwrap(), PS_MODULE_PATH_RESET);
    assert!(s.contains(
        &import_modules(&["Microsoft.PowerShell.Management", "ScheduledTasks"]).unwrap()
    ));
    assert!(s.contains("[Environment]::GetFolderPath('CommonApplicationData')"));
}

#[test]
fn keeps_the_rivatuner_records_in_the_admin_only_parent_before_deleting_the_folder() {
    let s = remove_script();
    let keep = s
        .find("Move-Item -LiteralPath $rk -Destination (Join-Path $pd 'rtss-limits.json')")
        .expect("the records are kept");
    assert!(keep < s.find("rmdir /s /q $d").unwrap());
    // Never into (or out of) a junction.
    assert!(s.contains("-not ((Get-Item -LiteralPath $pd -Force).Attributes -band 1024)"));
}

// exit codes

#[test]
fn explains_each_one() {
    assert!(install_exit_text(Some(INSTALL_EXIT.cancelled)).contains("declined"));
    assert!(install_exit_text(Some(INSTALL_EXIT.setup_unsigned)).contains("signed"));
    assert!(install_exit_text(None).contains("did not finish"));
    assert!(install_exit_text(Some(77)).contains("exit 77"));
}

// PowerShell parser

#[cfg(windows)]
#[test]
fn parses_every_generated_script_without_errors_nothing_is_run() {
    let errors = parse_errors(&[
        helper_script(),
        script_of(&options()),
        script_of(&no_setup()),
        remove_script(),
    ]);
    assert_eq!(errors, vec![Vec::<String>::new(); 4]);
}

// install script pieces (run, harmless)
//
// Runs pieces of the install script as this (non-elevated) user, on temp folders only: the folder checks, the ACL
// the A function builds (built, never applied), the module imports and the task objects (built locally, never
// registered). Nothing on the PC changes.

#[cfg(windows)]
#[test]
fn rejects_a_junction_and_a_user_owned_folder_builds_the_admin_acl_and_the_system_task() {
    let dir = tempfile::Builder::new()
        .prefix("playout-folders-")
        .tempdir()
        .unwrap();
    let mut check: Vec<String> = vec![
        PS_MODULE_PATH_RESET.to_string(),
        "$ErrorActionPreference='Stop'".to_string(),
        import_modules(INSTALL_MODULES).unwrap(),
    ];
    check.extend(FOLDER_FUNCTIONS.iter().map(|l| l.to_string()));
    check.extend(
        [
            format!("$root='{}'", dir.path().to_string_lossy()),
            "$real=Join-Path $root 'real';New-Item -ItemType Directory -Path $real|Out-Null"
                .to_string(),
            "$target=Join-Path $root 'target';New-Item -ItemType Directory -Path $target|Out-Null"
                .to_string(),
            "$link=Join-Path $root 'link';cmd.exe /d /c mklink /J $link $target|Out-Null"
                .to_string(),
            "$r=@{}".to_string(),
            "$r.ownerReal=O $real".to_string(),
            "$r.me=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value".to_string(),
            "$r.ownerLink=O $link".to_string(),
            "try{V $real;$r.vReal=\"ok\"}catch{$r.vReal=$_.Exception.Message}".to_string(),
            "try{V $link;$r.vLink=\"ok\"}catch{$r.vLink=$_.Exception.Message}".to_string(),
            "$a=New-Object Security.AccessControl.DirectorySecurity".to_string(),
            "$i='OICI';$a.SetSecurityDescriptorSddlForm(\"O:BAD:P(A;$i;FA;;;SY)(A;$i;FA;;;BA)(A;$i;0x1200a9;;;BU)\")".to_string(),
            "$r.protected=$a.AreAccessRulesProtected".to_string(),
            "$r.owner=$a.GetOwner([Security.Principal.SecurityIdentifier]).Value".to_string(),
            "$r.rules=@($a.GetAccessRules($true,$false,[Security.Principal.SecurityIdentifier])|ForEach-Object{$_.IdentityReference.Value+\" \"+[string]$_.FileSystemRights+\" \"+[string]$_.InheritanceFlags})".to_string(),
            "$t=Join-Path $root 'helper.ps1'".to_string(),
        ],
    );
    check.extend(TASK_DEFINITION.iter().map(|l| l.to_string()));
    check.extend(
        [
            "$r.taskUser=$u.UserId",
            "$r.taskLogon=[string]$u.LogonType",
            "$r.trigger=$b.CimClass.CimClassName",
            "$r.restart=@($w.RestartCount,$w.RestartInterval,$w.ExecutionTimeLimit)",
            "$r.exe=$c.Execute",
            "cmd.exe /d /c rmdir $link",
            "$r|ConvertTo-Json -Depth 4 -Compress",
        ]
        .map(str::to_string),
    );
    let stdout = run_power_shell(&check.join("\n"));
    let r: serde_json::Value = serde_json::from_str(stdout.trim()).expect("the answer as JSON");
    let text = |key: &str| r[key].as_str().unwrap_or_default().to_string();
    // A folder this user made is the user's: the install would remove it, and refuses it after New-Item.
    assert_eq!(r["ownerReal"], r["me"]);
    assert!(text("vReal").starts_with("bad "));
    // A junction is never trusted, whoever owns it.
    assert_eq!(r["ownerLink"], serde_json::json!(""));
    assert!(text("vLink").starts_with("bad "));
    assert_eq!(r["protected"], serde_json::json!(true));
    assert_eq!(r["owner"], serde_json::json!("S-1-5-32-544"));
    assert_eq!(
        r["rules"],
        serde_json::json!([
            "S-1-5-18 FullControl ContainerInherit, ObjectInherit",
            "S-1-5-32-544 FullControl ContainerInherit, ObjectInherit",
            "S-1-5-32-545 ReadAndExecute, Synchronize ContainerInherit, ObjectInherit"
        ])
    );
    assert!(text("taskUser").to_uppercase().ends_with("SYSTEM"));
    assert_eq!(r["taskLogon"], serde_json::json!("ServiceAccount"));
    assert_eq!(r["trigger"], serde_json::json!("MSFT_TaskBootTrigger"));
    assert_eq!(r["restart"], serde_json::json!([999, "PT1M", "PT0S"]));
    assert!(text("exe")
        .to_lowercase()
        .ends_with("\\system32\\windowspowershell\\v1.0\\powershell.exe"));
}

/// The PowerShell functions a script defines (`function Name(`).
#[cfg(windows)]
fn defined_functions(script: &str) -> Vec<String> {
    let pattern = Regex::new(r"function ([0-9A-Za-z_-]+)\(").unwrap();
    let mut names: Vec<String> = Vec::new();
    for m in pattern.captures_iter(script) {
        let name = m[1].to_string();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

// install script on real PowerShell

#[cfg(windows)]
#[test]
fn defines_no_function_an_alias_or_command_would_shadow_aliases_win_over_functions() {
    let mut names = defined_functions(&script_of(&options()));
    names.extend(defined_functions(&remove_script()));
    assert!(names.len() > 5);
    let check = [
        PS_MODULE_PATH_RESET.to_string(),
        import_modules(INSTALL_MODULES).unwrap(),
        format!(
            "$r=@(foreach($n in @({})){{$c=Get-Command $n -EA 0;if($c){{\"$n is $($c.CommandType) $($c.Definition)\"}}}})",
            names
                .iter()
                .map(|n| format!("'{n}'"))
                .collect::<Vec<_>>()
                .join(",")
        ),
        "ConvertTo-Json -InputObject $r -Compress".to_string(),
    ]
    .join("\n");
    let stdout = run_power_shell(&check);
    let answer = stdout.trim();
    // `h` is Get-History: a function named H was never called.
    let shadowed: serde_json::Value =
        serde_json::from_str(if answer.is_empty() { "[]" } else { answer }).unwrap();
    assert_eq!(shadowed, serde_json::json!([]));
}

#[cfg(windows)]
#[test]
fn copies_checks_and_unpacks_the_files_the_steps_after_the_folder_is_made_run_in_a_temp_folder() {
    let dir = tempfile::Builder::new()
        .prefix("playout-install-")
        .tempdir()
        .unwrap();
    let src = dir.path().join("downloads");
    let dest = dir.path().join("PowerHelper");
    let make = [
        "$ErrorActionPreference='Stop'".to_string(),
        format!(
            "$s='{}';$d='{}'",
            src.to_string_lossy(),
            dest.to_string_lossy()
        ),
        "New-Item -ItemType Directory -Path $s,$d,(Join-Path $s \"zip/release/x64\")|Out-Null"
            .to_string(),
        "Set-Content -LiteralPath (Join-Path $s 'helper.ps1') -Value 'helper' -Encoding ascii"
            .to_string(),
        "Set-Content -LiteralPath (Join-Path $s 'zip/release/x64/IntelMSR.bin') -Value 'module' -Encoding ascii".to_string(),
        "Set-Content -LiteralPath (Join-Path $s 'PresentMon.exe') -Value 'presentmon' -Encoding ascii".to_string(),
        "Compress-Archive -Path (Join-Path $s 'zip/*') -DestinationPath (Join-Path $s 'release_0_2_11.zip')".to_string(),
        "foreach($f in 'helper.ps1','release_0_2_11.zip'){(Get-FileHash -LiteralPath (Join-Path $s $f)).Hash.ToLower()}".to_string(),
    ]
    .join("\n");
    let made = run_power_shell(&make);
    let hashes: Vec<&str> = made.trim().lines().map(str::trim).collect();
    let (helper_hash, zip_hash) = (hashes[0], hashes[1]);
    let script = script_of(&InstallScriptOptions {
        helper: InstallScriptFile {
            path: src.join("helper.ps1").to_string_lossy().into_owned(),
            sha256: helper_hash.to_string(),
        },
        modules: InstallScriptModules {
            path: src
                .join("release_0_2_11.zip")
                .to_string_lossy()
                .into_owned(),
            sha256: zip_hash.to_string(),
            module: HelperModule::IntelMsr,
        },
        setup: None,
        user_sid: SID.to_string(),
    });
    // The generated file steps, as they are: from the helper copy to the user file.
    let start = script
        .find("$t=Join-Path $d helper.ps1")
        .expect("the helper copy");
    let write_at = script
        .find("[IO.File]::WriteAllText(")
        .expect("the user file");
    let end = write_at + script[write_at..].find('\n').expect("a line end");
    assert!(start > 0);
    let lines: Vec<&str> = script.split('\n').collect();
    let sha = lines
        .iter()
        .find(|l| l.starts_with("function Sha("))
        .expect("the Sha function");
    let cd = lines
        .iter()
        .find(|l| l.starts_with("$cd="))
        .expect("the cache folder");
    let check = [
        lines[0].to_string(),
        "$ErrorActionPreference='Stop';$ProgressPreference=0".to_string(),
        import_modules(INSTALL_MODULES).unwrap(),
        sha.to_string(),
        cd.to_string(),
        format!("$d='{}'", dest.to_string_lossy()),
        script[start..end].to_string(),
        "(Get-ChildItem -LiteralPath $d -Name|Sort-Object) -join \",\"".to_string(),
    ]
    .join("\n");
    let stdout = run_power_shell(&check);
    assert_eq!(
        stdout.trim(),
        "helper.ps1,IntelMSR.bin,PresentMon.exe,user.sid"
    );
}
