// The PowerShell scripts around the power helper:
// - helper.ps1: the host the scheduled task runs as SYSTEM from boot (compiles the C# and serves the pipe);
// - the install script, run once elevated (the one UAC prompt);
// - the remove script, run elevated too.
//
// The install script receives every file with its SHA-256 and checks each one after copying it into the admin-only
// folder: what runs elevated later is exactly what PlayOut downloaded and generated, even though the downloads sit
// in a user-writable cache until then.
//
// Nothing here trusts the user's environment. The task runs as SYSTEM (S-1-5-18), so its process environment is
// SYSTEM's, not one a user-level process can seed through HKCU\Environment (COR_PROFILER, PSModulePath…); PlayOut
// only reaches it through the pipe. The elevated install and remove scripts do inherit the user's environment, so
// they (and helper.ps1) first reset PSModulePath to the system module folders and import every module they use by
// full path from $PSHOME, take the folder from [Environment]::GetFolderPath('CommonApplicationData') (never a path
// from PlayOut or %ProgramData%) and run system programs from [Environment]::SystemDirectory.
//
// The PowerShell text is kept verbatim: it is Windows that runs it.

use playout_shared::translate_vars;
use sha2::{Digest, Sha256};

use super::csharp::helper_c_sharp;
use super::protocol::HELPER_PROTOCOL_VERSION;
use crate::home_button::io::win32_normalize;
use crate::i18n::t_main;
use crate::performance::install::HelperModule;
use crate::performance::presentmon::PRESENTMON_FILE;
use crate::system::powershell::ps_quote;

/// Task Scheduler folder and name.
pub const HELPER_TASK_PATH: &str = "\\PlayOut\\";
pub const HELPER_TASK_NAME: &str = "PowerHelper";
pub const HELPER_TASK: &str = "\\PlayOut\\PowerHelper";

/// Process names the helper watches: it puts the limits back two minutes after the last one is gone.
pub const HELPER_WATCH: &str = "PlayOut";

/// The file in the helper folder that names the user whose pipe the helper serves.
pub const HELPER_USER_FILE: &str = "user.sid";

/// The shape of [`INSTALL_EXIT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallExit {
    pub ok: i32,
    pub failed: i32,
    pub setup_changed: i32,
    pub setup_unsigned: i32,
    pub pawnio_failed: i32,
    pub files: i32,
    pub task: i32,
    pub cancelled: i32,
}

impl InstallExit {
    pub const OK: i32 = 0;
    pub const FAILED: i32 = 1;
    pub const SETUP_CHANGED: i32 = 10;
    pub const SETUP_UNSIGNED: i32 = 11;
    pub const PAWNIO_FAILED: i32 = 12;
    pub const FILES: i32 = 13;
    pub const TASK: i32 = 14;
    pub const CANCELLED: i32 = 1223;
}

/// Exit codes of the install and remove scripts (run_elevated only returns the code).
pub const INSTALL_EXIT: InstallExit = InstallExit {
    ok: InstallExit::OK,
    failed: InstallExit::FAILED,
    setup_changed: InstallExit::SETUP_CHANGED,
    setup_unsigned: InstallExit::SETUP_UNSIGNED,
    pawnio_failed: InstallExit::PAWNIO_FAILED,
    files: InstallExit::FILES,
    task: InstallExit::TASK,
    cancelled: InstallExit::CANCELLED,
};

pub fn install_exit_text(code: Option<i32>) -> String {
    match code {
        Some(InstallExit::OK) => "installed".to_string(),
        Some(InstallExit::CANCELLED) => t_main("mainPerformance.install.declined", None),
        Some(InstallExit::SETUP_CHANGED) => t_main("mainPerformance.install.pawnioChanged", None),
        Some(InstallExit::SETUP_UNSIGNED) => t_main("mainPerformance.install.pawnioUnsigned", None),
        Some(InstallExit::PAWNIO_FAILED) => t_main("mainPerformance.install.pawnioFailed", None),
        Some(InstallExit::FILES) => t_main("mainPerformance.install.copyFailed", None),
        Some(InstallExit::TASK) => t_main("mainPerformance.install.taskFailed", None),
        None => t_main("mainPerformance.install.unfinished", None),
        Some(code) => t_main(
            "mainPerformance.install.exitCode",
            Some(&translate_vars! { "code" => code }),
        ),
    }
}

/// The first statement of every elevated script: only the system module folders ($PSHOME\Modules is
/// System32\WindowsPowerShell\v1.0\Modules; SystemDirectory instead of %windir%, which a user variable can override).
pub const PS_MODULE_PATH_RESET: &str =
    "$env:PSModulePath=$PSHOME+'\\Modules;'+[Environment]::SystemDirectory+'\\WindowsPowerShell\\v1.0\\Modules'";

/// `/^[\w.]+$/` (JS's `\w` is ASCII only).
fn is_module_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// Import-Module by full path from $PSHOME\Modules, so nothing is autoloaded by name.
pub fn import_modules(names: &[&str]) -> anyhow::Result<String> {
    for n in names {
        if !is_module_name(n) {
            return Err(anyhow::anyhow!("Bad module name: {n}"));
        }
    }
    let list = names
        .iter()
        .map(|n| format!("'{n}'"))
        .collect::<Vec<_>>()
        .join(",");
    Ok(format!(
        "foreach($n in {list}){{Import-Module \"$PSHOME\\Modules\\$n\\$n.psd1\" -EA Stop}}"
    ))
}

/// [`import_modules`] for the fixed lists of this file (their names are known to be good).
fn import_known_modules(names: &[&str]) -> String {
    import_modules(names).expect("module names written in this file")
}

/// The helper folder, from the known folder (not %ProgramData%, which the user's environment can override).
const RESOLVE_DIR: &str =
    "$pd=Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'PlayOut';$d=Join-Path $pd 'PowerHelper'";

/// helper.ps1: what the scheduled task runs as SYSTEM.
pub fn helper_script() -> String {
    [
        format!("# PlayOut power helper, protocol {HELPER_PROTOCOL_VERSION}. Run as SYSTEM by the scheduled task {HELPER_TASK}."),
        format!("# Serves \\\\.\\pipe\\PlayOutPower-<SID in {HELPER_USER_FILE}> to that user, SYSTEM and Administrators."),
        PS_MODULE_PATH_RESET.to_string(),
        "$ErrorActionPreference = 'Stop'".to_string(),
        import_known_modules(&["Microsoft.PowerShell.Utility"]),
        "$dir = [IO.Path]::GetDirectoryName($MyInvocation.MyCommand.Path)".to_string(),
        "$pawn = $null".to_string(),
        "try { $k = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\PawnIO'); if ($k) { $pawn = [string]$k.GetValue('InstallLocation'); $k.Close() } } catch { }".to_string(),
        "if (-not $pawn) { $pawn = [IO.Path]::Combine([Environment]::GetFolderPath('ProgramFiles'), 'PawnIO') }".to_string(),
        "# Add-Type compiles through %TEMP%: use a folder only administrators can write.".to_string(),
        "$tmp = [IO.Path]::Combine($dir, 'tmp')".to_string(),
        "[void][IO.Directory]::CreateDirectory($tmp)".to_string(),
        "$env:TMP = $tmp".to_string(),
        "$env:TEMP = $tmp".to_string(),
        "$sid = $null".to_string(),
        format!("try {{ $sid = [IO.File]::ReadAllText([IO.Path]::Combine($dir, '{HELPER_USER_FILE}')) }} catch {{ }}"),
        "Add-Type -ReferencedAssemblies System.Core, System.Web.Extensions -TypeDefinition @'".to_string(),
        helper_c_sharp().to_string(),
        "'@".to_string(),
        // Task Scheduler restarts a task only when it cannot start, not when it exits: a crash is retried here,
        // once a minute. Run only returns by itself on what a retry cannot fix (3: no valid user.sid, 2: the pipe
        // is taken).
        "while ($true) {".to_string(),
        "  $r = 1".to_string(),
        format!(
            "  try {{ $r = [PlayOutPower.Server]::Run($dir, $pawn, {}, $sid) }} catch {{ try {{ Add-Content -LiteralPath ([IO.Path]::Combine($dir, 'helper.log')) -Value ((Get-Date -Format s) + ' crashed: ' + $_.Exception.Message) }} catch {{ }} }}",
            ps_quote(HELPER_WATCH)
        ),
        "  if ($r -eq 2 -or $r -eq 3) { exit $r }".to_string(),
        "  Start-Sleep -Seconds 60".to_string(),
        "}".to_string(),
        String::new(),
    ]
    .join("\r\n")
}

/// Lower-case hex SHA-256 of text or bytes.
pub fn sha256(text: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(text.as_ref()))
}

/// A file the install script copies, with the SHA-256 it must have (`{ path, sha256 }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallScriptFile {
    pub path: String,
    pub sha256: String,
}

/// The PawnIO.Modules release zip (`{ path, sha256, module }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallScriptModules {
    pub path: String,
    pub sha256: String,
    pub module: HelperModule,
}

/// PORT-NOTE: no `Default`: there is no module to default to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallScriptOptions {
    /// The generated helper.ps1 in the cache, and its SHA-256. PresentMon.exe (presentmon.rs) waits next to it: it
    /// is copied in too, without a hash check here (the command line has little room left for another hash),
    /// because the helper checks its pinned hash with the file open deny-write before every start, so a swapped
    /// copy never runs.
    pub helper: InstallScriptFile,
    /// The PawnIO.Modules release zip and its SHA-256, and the module to take from it.
    pub modules: InstallScriptModules,
    /// PawnIO_setup.exe and its SHA-256, when PawnIO is not installed yet.
    pub setup: Option<InstallScriptFile>,
    /// The user signed in to PlayOut: the only user (with SYSTEM and Administrators) the pipe lets in.
    pub user_sid: String,
}

/// `/^S-1-5-21(-\d+){3,4}$/`
fn is_user_sid(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-5-21-") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    (3..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// `/^[0-9a-f]{64}$/`
fn is_sha256(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The modules the install script uses (everything else it calls is core or .NET).
pub const INSTALL_MODULES: &[&str] = &[
    "Microsoft.PowerShell.Management",
    "Microsoft.PowerShell.Utility",
    "Microsoft.PowerShell.Security",
    "Microsoft.PowerShell.Archive",
    "ScheduledTasks",
];

/// The install script's folder functions (exported for tests, which run O and V on real folders):
/// - (first) the owners an admin-made folder may have: Administrators, SYSTEM;
/// - O: the owner SID of a path that is not a reparse point ('' for a junction or link);
/// - U: remove a folder a user-level process made (a junction, or not owned by Administrators / SYSTEM);
/// - V: a real directory (not a reparse point) owned by Administrators or SYSTEM, else stop;
/// - A: SYSTEM and Administrators full control, Users read and execute, owner Administrators, nothing inherited
///   from above ($i: 'OICI' to pass it on to everything inside, '' for this folder only);
/// - M: make a folder: U, New-Item, V, A, V (checked right after New-Item, before its ACL is set).
pub const FOLDER_FUNCTIONS: &[&str] = &[
    "$k='S-1-5-32-544','S-1-5-18'",
    "function O($p){if((Get-Item -LiteralPath $p -Force).Attributes -band 1024){return ''};(Get-Acl -LiteralPath $p).GetOwner([Security.Principal.SecurityIdentifier]).Value}",
    "function U($p){if((Test-Path -LiteralPath $p) -and (O $p) -notin $k){& $cmd /d /c rmdir /s /q $p;if(Test-Path -LiteralPath $p){throw \"rm $p\"}}}",
    "function V($p){if(-not (Get-Item -LiteralPath $p -Force).PSIsContainer -or (O $p) -notin $k){throw \"bad $p\"}}",
    "function A($p,$i){$a=New-Object Security.AccessControl.DirectorySecurity;$a.SetSecurityDescriptorSddlForm(\"O:BAD:P(A;$i;FA;;;SY)(A;$i;FA;;;BA)(A;$i;0x1200a9;;;BU)\");Set-Acl -LiteralPath $p -AclObject $a}",
    "function M($p,$i){U $p;New-Item -ItemType Directory -Force -Path $p|Out-Null;V $p;A $p $i;V $p}",
];

/// The scheduled task: SYSTEM (by SID: the account name is localized), at startup, restarted when it fails.
pub const TASK_DEFINITION: &[&str] = &[
    "$e=[Environment]::SystemDirectory+'\\WindowsPowerShell\\v1.0\\powershell.exe'",
    "$c=New-ScheduledTaskAction -Execute $e -Argument ('-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"'+$t+'\"')",
    "$y=([Security.Principal.SecurityIdentifier]'S-1-5-18').Translate([Security.Principal.NTAccount]).Value",
    "$u=New-ScheduledTaskPrincipal -UserId $y -LogonType ServiceAccount -RunLevel Highest",
    "$b=New-ScheduledTaskTrigger -AtStartup",
    "$w=New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0 -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1)",
];

// --- Windows paths -----------------------------------------------------------------------------------------------

// PORT-NOTE: added. The TypeScript used Node's `path.win32` (dirname, relative, isAbsolute) so the script is the
// same whatever the machine building it; std::path follows the host, so the three are ported here.

fn is_win32_separator(c: char) -> bool {
    c == '\\' || c == '/'
}

/// Node's `path.win32.isAbsolute`.
fn win32_is_absolute(path: &str) -> bool {
    let chars: Vec<char> = path.chars().take(3).collect();
    match chars.first() {
        None => false,
        Some(first) if is_win32_separator(*first) => true,
        Some(first) => {
            first.is_ascii_alphabetic()
                && chars.len() > 2
                && chars[1] == ':'
                && is_win32_separator(chars[2])
        }
    }
}

/// Node's `path.win32.dirname`.
fn win32_dirname(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    let text = |to: usize| chars[..to].iter().collect::<String>();
    if len == 0 {
        return ".".to_string();
    }
    let mut root_end: Option<usize> = None;
    let mut offset = 0;
    if len == 1 {
        // A lone separator is its own folder; anything else has none.
        return if is_win32_separator(chars[0]) {
            path.to_string()
        } else {
            ".".to_string()
        };
    }
    if is_win32_separator(chars[0]) {
        // A rooted path, perhaps a UNC one (\\server\share\...).
        root_end = Some(1);
        offset = 1;
        if is_win32_separator(chars[1]) {
            let mut j = 2;
            let mut last = j;
            while j < len && !is_win32_separator(chars[j]) {
                j += 1;
            }
            if j < len && j != last {
                last = j;
                while j < len && is_win32_separator(chars[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_win32_separator(chars[j]) {
                        j += 1;
                    }
                    if j == len {
                        // Only a UNC root.
                        return path.to_string();
                    }
                    if j != last {
                        root_end = Some(j + 1);
                        offset = j + 1;
                    }
                }
            }
        }
    } else if chars[0].is_ascii_alphabetic() && chars[1] == ':' {
        let end = if len > 2 && is_win32_separator(chars[2]) {
            3
        } else {
            2
        };
        root_end = Some(end);
        offset = end;
    }
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    let mut i = len;
    while i > offset {
        i -= 1;
        if is_win32_separator(chars[i]) {
            if !matched_slash {
                end = Some(i);
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    match end.or(root_end) {
        Some(end) => text(end),
        None => ".".to_string(),
    }
}

/// Node's `path.win32.resolve` of one path: absolute (against the working directory when it is not), normalized,
/// without a trailing separator (a root keeps its own).
fn win32_resolve(path: &str) -> String {
    let chars: Vec<char> = path.chars().take(3).collect();
    let drive_absolute = chars.len() > 2
        && chars[0].is_ascii_alphabetic()
        && chars[1] == ':'
        && is_win32_separator(chars[2]);
    let unc = chars.len() > 1 && is_win32_separator(chars[0]) && is_win32_separator(chars[1]);
    let full = if drive_absolute || unc {
        path.to_string()
    } else {
        let cwd = std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !chars.is_empty() && is_win32_separator(chars[0]) {
            // Rooted on the working directory's drive.
            let drive: String = cwd.chars().take(2).collect();
            format!("{drive}{path}")
        } else if path.is_empty() {
            cwd
        } else {
            format!("{cwd}\\{path}")
        }
    };
    let normalized = win32_normalize(&full);
    let trimmed = normalized.trim_end_matches('\\');
    // 'C:' is the root 'C:\' with its separator cut off.
    if trimmed.len() == 2 && trimmed.ends_with(':') && normalized.len() > 2 {
        return format!("{trimmed}\\");
    }
    if trimmed.is_empty() {
        return normalized;
    }
    // A UNC root (\\server\share\) keeps its separator as well.
    if unc && normalized.ends_with('\\') {
        let parts: Vec<&str> = trimmed.split('\\').filter(|p| !p.is_empty()).collect();
        if parts.len() == 2 {
            return normalized;
        }
    }
    trimmed.to_string()
}

/// One character lower-cased without changing the length (the indices of the two spellings must agree).
fn lower_char(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// Node's `path.win32.relative`.
fn win32_relative(from: &str, to: &str) -> String {
    if from == to {
        return String::new();
    }
    let from_orig = win32_resolve(from);
    let to_orig = win32_resolve(to);
    if from_orig == to_orig {
        return String::new();
    }
    let to_orig: Vec<char> = to_orig.chars().collect();
    let from: Vec<char> = from_orig.chars().map(lower_char).collect();
    let to: Vec<char> = to_orig.iter().copied().map(lower_char).collect();
    if from == to {
        return String::new();
    }
    let slice = |start: usize, end: usize| -> String {
        let end = end.min(to_orig.len());
        let start = start.min(end);
        to_orig[start..end].iter().collect()
    };

    // Trim the leading and trailing backslashes.
    let mut from_start = 0;
    while from_start < from.len() && from[from_start] == '\\' {
        from_start += 1;
    }
    let mut from_end = from.len();
    while from_end > from_start + 1 && from[from_end - 1] == '\\' {
        from_end -= 1;
    }
    let from_len = from_end - from_start;
    let mut to_start = 0;
    while to_start < to.len() && to[to_start] == '\\' {
        to_start += 1;
    }
    let mut to_end = to.len();
    while to_end > to_start + 1 && to[to_end - 1] == '\\' {
        to_end -= 1;
    }
    let to_len = to_end - to_start;

    // Compare the paths to find the longest common path from the root.
    let length = from_len.min(to_len);
    let mut last_common_sep: Option<usize> = None;
    let mut i = 0;
    while i < length {
        let from_code = from[from_start + i];
        if from_code != to[to_start + i] {
            break;
        } else if from_code == '\\' {
            last_common_sep = Some(i);
        }
        i += 1;
    }

    // Compare the drive letters or the UNC roots: with nothing in common, `to` is the answer.
    if i != length {
        if last_common_sep.is_none() {
            return to_orig.iter().collect();
        }
    } else {
        if to_len > length {
            if to[to_start + i] == '\\' {
                // `from` is the exact base path of `to`: from='C:\\foo\\bar', to='C:\\foo\\bar\\baz'.
                return slice(to_start + i + 1, to_orig.len());
            } else if i == 2 {
                // `from` is the device root: from='C:\\', to='C:\\foo'.
                return slice(to_start + i, to_orig.len());
            }
        }
        if from_len > length {
            if from[from_start + i] == '\\' {
                // `to` is the exact base path of `from`: from='C:\\foo\\bar', to='C:\\foo'.
                last_common_sep = Some(i);
            } else if i == 2 {
                // `to` is the device root: from='C:\\foo\\bar', to='C:\\'.
                last_common_sep = Some(3);
            }
        }
        if last_common_sep.is_none() {
            last_common_sep = Some(0);
        }
    }
    // `lastCommonSep` is -1 only when the loop above broke with nothing in common, which has returned already.
    let last_common_sep = last_common_sep.unwrap_or(0);

    // One '..' for every folder of `from` after the common root.
    let mut out = String::new();
    let mut i = from_start + last_common_sep + 1;
    while i <= from_end {
        if i == from_end || from[i] == '\\' {
            out.push_str(if out.is_empty() { ".." } else { "\\.." });
        }
        i += 1;
    }

    to_start += last_common_sep;
    // Then the rest of `to` after the common root.
    if !out.is_empty() {
        return format!("{out}{}", slice(to_start, to_end));
    }
    if to_orig.get(to_start) == Some(&'\\') {
        to_start += 1;
    }
    slice(to_start, to_end)
}

/// The elevated install: the admin-only folder first (users may read), then PawnIO when missing (its installer is
/// copied into that folder and its hash and Authenticode signature checked there, so a user process cannot swap it
/// between the check and the run), helper.ps1, the module and user.sid copied in and checked, then the task (SYSTEM,
/// at startup, restarted on failure), started at once. Short on purpose: it travels on the command line
/// (-EncodedCommand), so no file a user process could swap is ever run.
///
/// Users may create folders in ProgramData. A PlayOut or PowerHelper folder there that is a junction, or that is not
/// owned by Administrators or SYSTEM, was made by a user-level process (which could later rename or refill it), so
/// it is removed (rmdir does not follow junctions) and made again elevated. A user process may race that and plant a
/// junction between the removal and New-Item, so each folder is checked again right after it is made (a real
/// directory, owned by Administrators or SYSTEM) before its ACL is set or anything is written, and the install stops
/// otherwise. The log is only written once the folder passed that check. The PlayOut parent gets a protected ACL of
/// its own too: otherwise a user could rename the helper folder away and put another helper.ps1 where the task
/// looks.
pub fn install_script(o: &InstallScriptOptions) -> anyhow::Result<String> {
    if !is_user_sid(&o.user_sid) {
        return Err(anyhow::anyhow!("Not a user SID: {}", o.user_sid));
    }
    let no_setup = "0".repeat(64);
    for h in [
        o.helper.sha256.as_str(),
        o.modules.sha256.as_str(),
        o.setup
            .as_ref()
            .map_or(no_setup.as_str(), |s| s.sha256.as_str()),
    ] {
        if !is_sha256(h) {
            return Err(anyhow::anyhow!("Bad SHA-256"));
        }
    }
    let e = INSTALL_EXIT;
    let q = ps_quote;
    // The cache folder ($cd, helper.ps1's): files under it are named relative to it, which keeps the command line
    // short.
    let cache = win32_dirname(&o.helper.path);
    let src = |p: &str| -> String {
        let rel = win32_relative(&cache, p);
        if !rel.is_empty() && !rel.starts_with("..") && !win32_is_absolute(&rel) {
            format!("(Join-Path $cd {})", q(&rel))
        } else {
            q(p)
        }
    };
    let module = o.modules.module.as_str();

    let mut lines: Vec<String> = vec![
        PS_MODULE_PATH_RESET.to_string(),
        "$ErrorActionPreference='Stop';$ProgressPreference=0".to_string(),
        format!("$cd={}", q(&cache)),
        "function Sha($p){(Get-FileHash -LiteralPath $p).Hash.ToLower()}".to_string(),
        "function L($m){if($ok){try{Add-Content -LiteralPath (Join-Path $d install.log) -Value ((Get-Date -Format s)+\" $m\")}catch{}}}".to_string(),
    ];
    lines.extend(FOLDER_FUNCTIONS.iter().map(|line| line.to_string()));
    lines.extend([
        "try{".to_string(),
        import_known_modules(INSTALL_MODULES),
        "$cmd=[Environment]::SystemDirectory+'\\cmd.exe'".to_string(),
        RESOLVE_DIR.to_string(),
        "try{".to_string(),
        // PlayOut's own parent only, and its entries do not inherit, so nothing below it is walked or changed.
        "M $pd '';M $d 'OICI'".to_string(),
        "$ok=$true".to_string(),
        format!("}}catch{{exit {}}}", e.files),
        match &o.setup {
            Some(setup) => [
                format!(
                    "$s=Join-Path $d PawnIO_setup.exe;Copy-Item -LiteralPath {} -Destination $s -Force",
                    src(&setup.path)
                ),
                format!(
                    "if((Sha $s) -ne '{}'){{exit {}}}",
                    setup.sha256, e.setup_changed
                ),
                "$g=Get-AuthenticodeSignature -LiteralPath $s".to_string(),
                format!(
                    "if($g.Status -ne 'Valid' -or $g.SignerCertificate.Subject -notmatch '(^|,\\s*)CN=namazso\\.eu(,|$)'){{exit {}}}",
                    e.setup_unsigned
                ),
                "$p=Start-Process -FilePath $s -ArgumentList '-install -silent' -Wait -PassThru"
                    .to_string(),
                "Remove-Item -LiteralPath $s -Force -EA 0".to_string(),
                // 3010 = ERROR_SUCCESS_REBOOT_REQUIRED: installed, a restart finishes it.
                format!(
                    "if($p.ExitCode -ne 0 -and $p.ExitCode -ne 3010){{exit {}}}",
                    e.pawnio_failed
                ),
            ]
            .join("\n"),
            None => String::new(),
        },
        // An older helper still serving the pipe would keep running the old code: stop it (its state.json stays,
        // so the new one still restores the firmware's limits).
        format!("$tp={};$tn={}", q(HELPER_TASK_PATH), q(HELPER_TASK_NAME)),
        "try{Stop-ScheduledTask -TaskPath $tp -TaskName $tn}catch{}".to_string(),
        "try{".to_string(),
        format!(
            "$t=Join-Path $d helper.ps1;Copy-Item -LiteralPath {} -Destination $t -Force",
            src(&o.helper.path)
        ),
        format!(
            "if((Sha $t) -ne '{}'){{throw 'helper.ps1 changed'}}",
            o.helper.sha256
        ),
        format!(
            "$z=Join-Path $d modules.zip;Copy-Item -LiteralPath {} -Destination $z -Force",
            src(&o.modules.path)
        ),
        format!(
            "if((Sha $z) -ne '{}'){{throw 'modules changed'}}",
            o.modules.sha256
        ),
        "$x=Join-Path $d modules;Remove-Item -LiteralPath $x -Recurse -Force -EA 0".to_string(),
        "Expand-Archive -LiteralPath $z -DestinationPath $x -Force".to_string(),
        format!(
            "$m=Get-ChildItem -LiteralPath $x -Recurse -File|Where-Object{{$_.Name -eq {}}}|Select-Object -First 1",
            q(module)
        ),
        "if(-not $m){throw 'module missing'}".to_string(),
        format!(
            "Copy-Item -LiteralPath $m.FullName -Destination (Join-Path $d {}) -Force",
            q(module)
        ),
        "Remove-Item -LiteralPath $x,$z -Recurse -Force -EA 0".to_string(),
        // Dynamic TDP's frame-rate source, from next to helper.ps1 (the helper checks its pinned hash before every
        // start).
        format!(
            "Copy-Item -LiteralPath (Join-Path $cd {PRESENTMON_FILE}) -Destination $d -Force"
        ),
        format!(
            "[IO.File]::WriteAllText((Join-Path $d {}),'{}')",
            q(HELPER_USER_FILE),
            o.user_sid
        ),
        format!("}}catch{{L $_.Exception.Message;exit {}}}", e.files),
        "try{".to_string(),
    ]);
    lines.extend(TASK_DEFINITION.iter().map(|line| line.to_string()));
    lines.extend([
        "Register-ScheduledTask -TaskPath $tp -TaskName $tn -Action $c -Principal $u -Trigger $b -Settings $w -Force|Out-Null".to_string(),
        "Start-ScheduledTask -TaskPath $tp -TaskName $tn".to_string(),
        format!("}}catch{{L $_.Exception.Message;exit {}}}", e.task),
        format!("exit {}", e.ok),
        format!("}}catch{{L $_.Exception.Message;exit {}}}", e.failed),
    ]);
    // `.filter(Boolean)`: no setup, no lines for it.
    lines.retain(|line| !line.is_empty());
    Ok(lines.join("\n"))
}

/// The helper's record of the RivaTuner profiles it changed (csharp.rs Rtss), in its folder.
pub const RTSS_RECORDS_FILE: &str = "rtss-limits.json";

/// The elevated removal: stop and delete the task, delete the folder. PawnIO itself stays installed. PlayOut asks
/// the helper to put every RivaTuner profile back first (rtssRestore); when it could not, the helper's record of
/// them is kept in the admin-only PlayOut folder (a real folder, never a junction): a helper installed later takes
/// it back when it starts, so the limits can still be put back instead of being re-recorded as the "original".
pub fn remove_script() -> String {
    [
        PS_MODULE_PATH_RESET.to_string(),
        "$ErrorActionPreference='SilentlyContinue'".to_string(),
        import_known_modules(&["Microsoft.PowerShell.Management", "ScheduledTasks"]),
        format!(
            "Stop-ScheduledTask -TaskPath {} -TaskName {}",
            ps_quote(HELPER_TASK_PATH),
            ps_quote(HELPER_TASK_NAME)
        ),
        format!(
            "Unregister-ScheduledTask -TaskPath {} -TaskName {} -Confirm:$false",
            ps_quote(HELPER_TASK_PATH),
            ps_quote(HELPER_TASK_NAME)
        ),
        RESOLVE_DIR.to_string(),
        "$cmd=[Environment]::SystemDirectory+'\\cmd.exe'".to_string(),
        format!("$rk=Join-Path $d {}", ps_quote(RTSS_RECORDS_FILE)),
        format!(
            "if((Test-Path -LiteralPath $rk) -and -not ((Get-Item -LiteralPath $pd -Force).Attributes -band 1024) -and -not ((Get-Item -LiteralPath $d -Force).Attributes -band 1024)){{Move-Item -LiteralPath $rk -Destination (Join-Path $pd {}) -Force}}",
            ps_quote(RTSS_RECORDS_FILE)
        ),
        // rmdir, not Remove-Item -Recurse: Windows PowerShell 5.1 can follow a junction and empty its target.
        "if(Test-Path -LiteralPath $d){& $cmd /d /c rmdir /s /q $d}".to_string(),
        format!("if(Test-Path -LiteralPath $d){{exit {}}}", INSTALL_EXIT.files),
        format!("exit {}", INSTALL_EXIT.ok),
    ]
    .join("\n")
}
