//! Compiles the helper's C# exactly as helper.ps1 does (Windows PowerShell 5.1 Add-Type) and checks its pure parts
//! against the Rust reference: RAPL encoding, the SMU family table and the MP1 mailbox sequence (fake register
//! file), request parsing and the pipe's ACL. Nothing touches a driver.
//!
//! PORT-NOTE: vitest's `beforeAll` (one PowerShell run for the whole file) is a `LazyLock` here; `afterAll` (delete
//! the temporary folder) happens as soon as PowerShell has finished, since no test reads the folder afterwards.
//! `describe.skipIf(process.platform !== 'win32')` is an early return in every test.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use base64::Engine;
use playout_shared::memory::{MemoryStep, MemoryStepState};
use regex::Regex;
use serde_json::{json, Value};

use super::csharp::helper_c_sharp;
use super::protocol::{parse_mem_steps, MAX_PURGE_BELOW_MB, MAX_TRIM_PIDS};
use crate::performance::memory::names::HARD_NEVER_NAMES;
use crate::performance::msr::{
    decode_power_info, decode_power_limit, encode_power_limit, intel_watts_range,
};
use crate::performance::presentmon::{FpsMeter, PRESENTMON_ARGS, PRESENTMON_DOWNLOAD};
use crate::performance::smu::{
    parse_cpu_identifier, smu_family_for, smu_send, SmuRegisters, SMU_FAMILIES,
};
use crate::rtss::ini::{get_ini_value, ini_is_empty, set_ini_value};
use crate::rtss::memory::is_profile_exe;

/// (current MSR value, watts per unit, PL1, PL2).
const ENCODE_CASES: [(u64, f64, Option<f64>, Option<f64>); 6] = [
    (0x0042_8168_00df_8118, 1.0 / 8.0, Some(15.0), Some(25.0)),
    (0x0042_8168_00df_8118, 1.0 / 8.0, Some(28.0), None),
    (0x0042_8168_00df_8118, 1.0 / 8.0, None, Some(64.0)),
    (0x8000_0000_0000_0000, 1.0 / 8.0, Some(10.0), Some(11.0)),
    (0x0000_0000_0000_0000, 1.0 / 16.0, Some(4.5), Some(37.03)),
    (0x00ff_ffff_ffff_ffff, 1.0 / 8.0, Some(5000.0), Some(0.01)),
];

const INFO_CASES: [u64; 4] = [
    0,
    0x0000_0168_0028_00e0,
    0x0000_0000_0000_00e0,
    0x0000_0000_0000_0050,
];

/// An SMU that answers `answer` on the (busyReads + 1)th read of RSP after a message is written.
struct FakeRegs {
    regs: HashMap<u32, u32>,
    log: Vec<String>,
    pending_reads: u32,
    rsp: u32,
    msg: u32,
    answer: u32,
    busy_reads: u32,
}

impl FakeRegs {
    fn new(rsp: u32, msg: u32, answer: u32, busy_reads: u32, initial: u32) -> Self {
        let mut regs = HashMap::new();
        regs.insert(rsp, initial);
        Self {
            regs,
            log: Vec::new(),
            pending_reads: 0,
            rsp,
            msg,
            answer,
            busy_reads,
        }
    }
}

impl SmuRegisters for FakeRegs {
    fn read(&mut self, addr: u32) -> u32 {
        if addr == self.rsp && self.pending_reads > 0 {
            self.pending_reads -= 1;
            if self.pending_reads == 0 {
                self.regs.insert(self.rsp, self.answer);
            }
        }
        let v = self.regs.get(&addr).copied().unwrap_or(0);
        self.log.push(format!("R{addr:x}={v}"));
        v
    }

    fn write(&mut self, addr: u32, value: u32) {
        self.log.push(format!("W{addr:x}={value}"));
        self.regs.insert(addr, value);
        if addr == self.msg {
            self.pending_reads = self.busy_reads + 1;
        }
    }
}

const FAKE_CS: &str = r#"
public class FakeRegs : PlayOutPower.IRegs {
  public System.Collections.Generic.List<string> Log = new System.Collections.Generic.List<string>();
  System.Collections.Generic.Dictionary<uint, uint> regs = new System.Collections.Generic.Dictionary<uint, uint>();
  uint rsp, msg, answer; int busyReads, pendingReads;
  public FakeRegs(uint rsp, uint msg, uint answer, int busyReads, uint initial) { this.rsp = rsp; this.msg = msg; this.answer = answer; this.busyReads = busyReads; regs[rsp] = initial; }
  public uint Read(uint addr) {
    if (addr == rsp && pendingReads > 0) { pendingReads--; if (pendingReads == 0) regs[rsp] = answer; }
    uint v; if (!regs.TryGetValue(addr, out v)) v = 0;
    Log.Add("R" + addr.ToString("x") + "=" + v); return v;
  }
  public void Write(uint addr, uint value) {
    Log.Add("W" + addr.ToString("x") + "=" + value); regs[addr] = value;
    if (addr == msg) pendingReads = busyReads + 1;
  }
}
// Looks an export up by name without calling it: the entry points the memory cleanup binds to exist on this Windows.
public static class ExportProbe {
  [System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
  static extern System.IntPtr GetModuleHandleW(string name);
  [System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
  static extern System.IntPtr LoadLibraryW(string name);
  [System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet = System.Runtime.InteropServices.CharSet.Ansi, BestFitMapping = false)]
  static extern System.IntPtr GetProcAddress(System.IntPtr module, string name);
  public static bool Has(string dll, string name) {
    System.IntPtr m = GetModuleHandleW(dll);
    if (m == System.IntPtr.Zero) m = LoadLibraryW(dll);
    return m != System.IntPtr.Zero && GetProcAddress(m, name) != System.IntPtr.Zero;
  }
}
"#;

/// The Windows entry points the memory cleanup's P/Invokes name (trim_cs.rs, csharp.rs Privilege and Mem).
const MEM_EXPORTS: [(&str, &str); 9] = [
    ("kernel32.dll", "OpenProcess"),
    ("kernel32.dll", "K32EmptyWorkingSet"),
    ("kernel32.dll", "QueryFullProcessImageNameW"),
    ("kernel32.dll", "GetProcessTimes"),
    ("ntdll.dll", "NtQuerySystemInformation"),
    ("ntdll.dll", "NtSetSystemInformation"),
    ("advapi32.dll", "OpenProcessToken"),
    ("advapi32.dll", "LookupPrivilegeValueW"),
    ("advapi32.dll", "AdjustTokenPrivileges"),
];

struct SendCase {
    fam: &'static str,
    cmd: u32,
    args: &'static [u32],
    answer: u32,
    busy: u32,
    initial: u32,
}

const SEND_CASES: [SendCase; 4] = [
    SendCase {
        fam: "Phoenix",
        cmd: 0x14,
        args: &[15000],
        answer: 1,
        busy: 3,
        initial: 1,
    },
    SendCase {
        fam: "Strix Point",
        cmd: 0x15,
        args: &[25000, 7],
        answer: 0xfe,
        busy: 0,
        initial: 1,
    },
    SendCase {
        fam: "Dragon Range",
        cmd: 0x4f,
        args: &[],
        answer: 1,
        busy: 40,
        initial: 0,
    },
    SendCase {
        fam: "Renoir",
        cmd: 0x16,
        args: &[1, 2, 3, 4, 5, 6],
        answer: 1,
        busy: 100,
        initial: 1,
    },
];
const MAX_POLLS: u32 = 20;

/// PresentMon CSV lines (2.x columns; a 1.x-style header case and a comma in a name) and when they arrived.
const FPS_HEADER: &str = "Application,ProcessID,SwapChainAddress,PresentRuntime,SyncInterval,PresentFlags,AllowsTearing,PresentMode,CPUStartTime,MsBetweenPresents,MsInPresentAPI";

fn row(app: &str, pid: u32, ms: &str) -> String {
    format!("{app},{pid},0x0000021F,DXGI,1,0,0,Hardware: Independent Flip,1.25,{ms},0.2")
}

fn fps_lines() -> Vec<(String, f64)> {
    let mut lines: Vec<(String, f64)> = vec![
        ("garbage before the header".to_string(), 0.0),
        (FPS_HEADER.to_string(), 10.0),
        (row("old.exe", 100, "50"), 100.0),
    ];
    for i in 0..40u32 {
        lines.push((
            row("game.exe", 100, &format!("{:.3}", f64::from(16 + (i % 3)))),
            f64::from(700 + i * 16),
        ));
    }
    for i in 0..20u32 {
        lines.push((
            row("My, Launcher.exe", 200, "33.333"),
            f64::from(700 + i * 33),
        ));
    }
    lines.push((row("dwm.exe", 300, "4.0"), 1300.0));
    // A watched overlay's burst: a far higher rate than the game, but fewer frames (and one under FPS_MIN_FRAMES).
    for i in 0..6u32 {
        lines.push((row("overlay.exe", 400, "1.0"), f64::from(1300 + i)));
    }
    for i in 0..3u32 {
        lines.push((row("helper.exe", 500, "0.5"), f64::from(1300 + i)));
    }
    lines.push((row("game.exe", 100, "NA"), 1350.0));
    lines.push((row("game.exe", 100, "-3"), 1360.0));
    lines.push(("game.exe,100".to_string(), 1370.0));
    lines
}

const FPS_READS: [f64; 4] = [1400.0, 1800.0, 2600.0, 5000.0];
const FPS_PIDS: [u32; 4] = [100, 200, 400, 500];

fn ps_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// A number as JavaScript's template literals print it (`0.125`, `15`, `37.03`): Rust's `{}` prints the shortest
/// text that reads back the same, without a trailing `.0`, which is what JS does for every value used here.
fn js_num(n: f64) -> String {
    format!("{n}")
}

fn ps_literal(n: Option<f64>) -> String {
    match n {
        None => "-1".to_string(),
        Some(n) => format!("[double]{}", js_num(n)),
    }
}

/// RTSS profile edits: the C# RtssIni must give exactly what rtss/ini.rs gives.
const INI_CASES: [(Option<&str>, &str, &str, Option<&str>); 12] = [
    (None, "Framerate", "Limit", Some("60")),
    (Some(""), "Hooking", "EnableHooking", Some("0")),
    (
        Some("[Hooking]\r\nUseDetours=1\r\n"),
        "Framerate",
        "Limit",
        Some("60"),
    ),
    (
        Some("[OSD]\r\nEnableOSD=1\r\n[Framerate]\r\nlimit = 30\r\nLimitDenominator=1\r\n[Hooking]\r\nX=1\r\n"),
        "framerate",
        "Limit",
        Some("90"),
    ),
    (
        Some("[Framerate]\nLimitDenominator=1\n\n[Hooking]\nX=1"),
        "Framerate",
        "Limit",
        Some("45"),
    ),
    (
        Some("[Framerate]\r\nLimit=60\r\n; Limit=1 comment\r\nLimit=70\r\n[Other]\r\nLimit=5\r\n"),
        "Framerate",
        "Limit",
        None,
    ),
    (
        Some("[Hooking]\r\nUseDetours=1\r\n"),
        "Framerate",
        "Limit",
        None,
    ),
    (
        Some("[Hooking]\nEnableHooking=0"),
        "Hooking",
        "EnableHooking",
        Some("0"),
    ),
    (
        Some("a\r\r\nb=1\n[Framerate]\r\n"),
        "Framerate",
        "Limit",
        Some("72"),
    ),
    (Some("[Framerate]"), "Framerate", "Limit", Some("30")),
    (
        Some("  [ Framerate ]  \r\n Limit =1\r\n\r\n\r\n"),
        "Framerate",
        "Limit",
        Some("120"),
    ),
    (
        Some("[Framerate]\r\n=5\r\nLimitX=3\r\n# Limit=9\r\n"),
        "Framerate",
        "Limit",
        Some("40"),
    ),
];

fn exe_cases() -> Vec<String> {
    let mut cases: Vec<String> = [
        "Game.exe",
        "JWE3.exe",
        "my game (x64).EXE",
        "Global",
        "Config",
        "..\\Global.exe",
        "a/b.exe",
        "...exe",
        " x.exe",
        "x..y.exe",
        "x.exe\n",
        "x?.exe",
    ]
    .map(String::from)
    .to_vec();
    cases.push(format!("{}.exe", "a".repeat(201)));
    cases
}

/// A string for the script, byte for byte (Latin-1, as the helper reads profiles); null stays null.
fn ps_bytes(s: Option<&str>) -> String {
    match s {
        None => "[NullString]::Value".to_string(),
        Some(s) => {
            // Buffer.from(s, 'latin1'): the low byte of every UTF-16 unit.
            let latin1: Vec<u8> = s.encode_utf16().map(|u| (u & 0xff) as u8).collect();
            format!(
                "[Text.Encoding]::GetEncoding(28591).GetString([Convert]::FromBase64String('{}'))",
                base64::engine::general_purpose::STANDARD.encode(latin1)
            )
        }
    }
}

const CRLF: &str = "\"`r`n\"";

/// The original's `${CRLF}` holes, kept as written so the lines below read like the TypeScript ones.
fn crlf(line: &str) -> String {
    line.replace("${CRLF}", CRLF)
}

/// Runs against a temporary folder as RTSS's Profiles; the real RTSS folder (and the registry) is never touched.
fn rtss_lines() -> Vec<String> {
    let exes = exe_cases();
    let join = |parts: Vec<String>| parts.join(", ");
    let mut lines: Vec<String> = vec![
        format!(
            "$r.iniSet = @({})",
            join(
                INI_CASES
                    .iter()
                    .map(|(t, s, k, v)| format!(
                        "[PlayOutPower.RtssIni]::Set({}, '{s}', '{k}', {})",
                        ps_bytes(*t),
                        ps_bytes(*v)
                    ))
                    .collect()
            )
        ),
        format!(
            "$r.iniGet = @({})",
            join(
                INI_CASES
                    .iter()
                    .map(|(t, s, k, _)| format!(
                        "([string][PlayOutPower.RtssIni]::Get({}, '{s}', '{k}') + '|')",
                        ps_bytes(*t)
                    ))
                    .collect()
            )
        ),
        format!(
            "$r.iniEmpty = @({})",
            join(
                INI_CASES
                    .iter()
                    .map(|(t, _, _, _)| format!("[PlayOutPower.RtssIni]::Empty({})", ps_bytes(*t)))
                    .collect()
            )
        ),
        format!(
            "$r.exes = @({})",
            join(
                exes.iter()
                    .map(|e| format!("[PlayOutPower.Rtss]::IsProfileExe({})", ps_bytes(Some(e))))
                    .collect()
            )
        ),
    ];
    lines.extend(
        [
            r#"$pd = Join-Path $env:PLAYOUT_TEST_DIR 'Profiles'"#,
            r#"New-Item -ItemType Directory -Path $pd | Out-Null"#,
            r#"$rf = Join-Path $env:PLAYOUT_TEST_DIR 'rtss-limits.json'"#,
            r#"$read = { param($n) $p = Join-Path $pd $n; if (Test-Path -LiteralPath $p) { [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($p)) } else { '<absent>' } }"#,
            r#"$put = { param($n, $t) [IO.File]::WriteAllText((Join-Path $pd $n), $t) }"#,
            r#"$step = { param($e, $f) $x = [PlayOutPower.Rtss]::Limit($pd, $rf, $e, $f); @{ created = $x['created']; fps = $x['fps']; text = (& $read ($e + '.cfg')); rec = (Test-Path -LiteralPath $rf) } }"#,
            // An existing profile: limited twice, then put back exactly.
            r#"& $put 'A.exe.cfg' ("[Hooking]" + ${CRLF} + "UseDetours=1" + ${CRLF})"#,
            r#"$r.a = @((& $step 'A.exe' 60), (& $step 'A.exe' 90), (& $step 'A.exe' 0))"#,
            // No profile: created, then deleted.
            r#"$r.b = @((& $step 'B.exe' 45), (& $step 'B.exe' 0))"#,
            // Changed by someone else after PlayOut: only the Limit line goes back to its old value.
            r#"& $put 'C.exe.cfg' ("[Framerate]" + ${CRLF} + "Limit=30" + ${CRLF})"#,
            r#"$c1 = & $step 'C.exe' 60"#,
            r#"& $put 'C.exe.cfg' ("[Framerate]" + ${CRLF} + "Limit=60" + ${CRLF} + "LimitDenominator=1" + ${CRLF} + "SyncDisplay=0" + ${CRLF})"#,
            r#"$r.c = @($c1, (& $step 'C.exe' 0))"#,
            // Never limited by PlayOut: 0 changes nothing.
            r#"& $put 'D.exe.cfg' ("[Hooking]" + ${CRLF} + "X=1" + ${CRLF})"#,
            r#"$r.d = & $step 'D.exe' 0"#,
            // Created by PlayOut, then another setting was added: kept, without the limit.
            r#"$e1 = & $step 'E.exe' 72"#,
            r#"[IO.File]::AppendAllText((Join-Path $pd 'E.exe.cfg'), "[Hooking]" + ${CRLF} + "EnableHooking=0" + ${CRLF})"#,
            r#"$r.e = @($e1, (& $step 'E.exe' 0))"#,
            // A fractional limit set in RTSS (59.94 = 5994 / 100): the denominator becomes 1 with PlayOut's limit and
            // comes back.
            r#"& $put 'I.exe.cfg' ("[Framerate]" + ${CRLF} + "Limit=5994" + ${CRLF} + "LimitDenominator=100" + ${CRLF})"#,
            r#"$i1 = & $step 'I.exe' 60"#,
            r#"[IO.File]::AppendAllText((Join-Path $pd 'I.exe.cfg'), "[OSD]" + ${CRLF} + "EnableOSD=1" + ${CRLF})"#,
            r#"$r.i = @($i1, (& $step 'I.exe' 0))"#,
            // Two programs: each record goes on its own.
            r#"$r.fg = @((& $step 'F.exe' 60), (& $step 'G.exe' 30), (& $step 'F.exe' 0), (& $step 'G.exe' 0))"#,
            // PlayOut's own exe: EnableHooking=0, created or set in place, once.
            r#"$r.self = @([PlayOutPower.Rtss]::Self($pd, $rf, 'PlayOut.exe'), (& $read 'PlayOut.exe.cfg'), [PlayOutPower.Rtss]::Self($pd, $rf, 'PlayOut.exe'))"#,
            r#"& $put 'H.exe.cfg' ("[Hooking]" + ${CRLF} + "EnableHooking=1" + ${CRLF} + "UseDetours=1" + ${CRLF})"#,
            r#"$r.selfH = @([PlayOutPower.Rtss]::Self($pd, $rf, 'H.exe'), (& $read 'H.exe.cfg'))"#,
            r#"$r.files = @(Get-ChildItem -LiteralPath $pd | Sort-Object Name | ForEach-Object { $_.Name })"#,
            // Before the helper is removed: every limit and the hooking exclusions go back, and the records with them.
            r#"& $put 'J.exe.cfg' ("[Hooking]" + ${CRLF} + "UseDetours=1" + ${CRLF})"#,
            r#"$null = & $step 'J.exe' 50"#,
            r#"$null = & $step 'L.exe' 40"#,
            r#"$r.restored = [PlayOutPower.Rtss]::RestoreAll($pd, $rf)"#,
            r#"$r.afterRestore = @((& $read 'J.exe.cfg'), (& $read 'L.exe.cfg'), (& $read 'PlayOut.exe.cfg'), (& $read 'H.exe.cfg'), (Test-Path -LiteralPath $rf))"#,
            r#"$r.restoredAgain = [PlayOutPower.Rtss]::RestoreAll($pd, $rf)"#,
            // A hard link to a file elsewhere is never written through.
            r#"$outside = Join-Path $env:PLAYOUT_TEST_DIR 'outside.txt'"#,
            r#"[IO.File]::WriteAllText($outside, 'keep')"#,
            r#"cmd.exe /d /c mklink /H (Join-Path $pd 'M.exe.cfg') $outside | Out-Null"#,
            r#"try { [void][PlayOutPower.Rtss]::Limit($pd, $rf, 'M.exe', 60); $r.hardLink = 'written' } catch { $r.hardLink = $_.Exception.InnerException.Message }"#,
            r#"$r.hardLinkText = [IO.File]::ReadAllText($outside)"#,
            r#"try { [void][PlayOutPower.Rtss]::Limit($pd, $rf, 'Global', 60); $r.global = 'written' } catch { $r.global = $_.Exception.InnerException.Message }"#,
            r#"try { [void][PlayOutPower.Rtss]::Limit($pd, $rf, 'x.exe', 1001); $r.tooHigh = 'written' } catch { $r.tooHigh = $_.Exception.InnerException.Message }"#,
            r#"try { [void][PlayOutPower.Rtss]::Self($pd, $rf, '..\x.exe'); $r.selfBad = 'written' } catch { $r.selfBad = $_.Exception.InnerException.Message }"#,
            // The install folder: absolute, local, with RTSS.exe and Profiles.
            r#"$ci = { param($d) try { [PlayOutPower.Rtss]::CheckInstall($d, $false) } catch { $_.Exception.InnerException.Message } }"#,
            r#"$fake = Join-Path $env:PLAYOUT_TEST_DIR 'rt'"#,
            r#"New-Item -ItemType Directory -Path (Join-Path $fake 'Profiles') | Out-Null"#,
            r#"[IO.File]::WriteAllText((Join-Path $fake 'RTSS.exe'), '')"#,
            r#"$r.install = @((& $ci $env:PLAYOUT_TEST_DIR), (& $ci 'rt\Profiles'), (& $ci '\\server\share\RTSS'), (& $ci ''), (& $ci ('"' + $fake + '"')))"#,
            r#"$r.installWant = (Join-Path $fake 'Profiles')"#,
            // This user made $fake: as SYSTEM the helper would write into a folder users can change, so it is refused,
            // and so is a junction to it. A Windows folder (read only: its owner) is trusted.
            r#"$jn = Join-Path $env:PLAYOUT_TEST_DIR 'rtj'"#,
            r#"cmd.exe /d /c mklink /J $jn $fake | Out-Null"#,
            r#"$r.installUser = @(try { [PlayOutPower.Rtss]::CheckInstall($fake) } catch { $_.Exception.InnerException.Message })"#,
            r#"$r.adminOwned = @([PlayOutPower.Rtss]::AdminOwned($fake), [PlayOutPower.Rtss]::AdminOwned($jn), [PlayOutPower.Rtss]::AdminOwned($env:SystemRoot))"#,
            r#"cmd.exe /d /c rmdir $jn"#,
            // Requests that fail before anything is read: bad names and limits.
            r#"$r.handle = @([PlayOutPower.Server]::Handle('{"op":"rtssLimit","exe":"..\\\\x.exe","fps":60}'), [PlayOutPower.Server]::Handle('{"op":"rtssLimit","exe":"x.exe","fps":60.5}'), [PlayOutPower.Server]::Handle('{"op":"rtssLimit","exe":"x.exe","fps":"60"}'), [PlayOutPower.Server]::Handle('{"op":"rtssLimit","exe":"x.exe"}'), [PlayOutPower.Server]::Handle('{"op":"rtssSelf","exe":"Global"}'), [PlayOutPower.Server]::Handle('{"op":"rtssSelf"}'))"#,
            r#"$fpsReq = $js.DeserializeObject('{"a":[60,0,1000,1001,-1,59.5,"60",true,null]}')"#,
            r#"$r.fpsParse = @(foreach ($v in $fpsReq['a']) { [PlayOutPower.Rtss]::ParseFps($v) })"#,
        ]
        .map(crlf),
    );
    lines
}

/// "Free up memory" (protocol 4): only what is pure or a dry run. Nothing here trims a working set, switches a
/// privilege on or sends Windows a memory list command: every memTrim request below is refused before it starts.
/// (image path, the shell is to be kept, protected).
const PROTECTED_CASES: [(Option<&str>, bool, bool); 14] = [
    (Some("C:\\Windows\\explorer.exe"), false, true),
    (Some("C:\\Windows\\explorer.exe"), true, false),
    (Some("c:\\windows\\Explorer.EXE"), true, false),
    (Some("C:\\Windows\\System32\\notepad.exe"), true, true),
    (Some("C:\\Windows\\System32\\svchost.exe"), true, true),
    (Some("C:\\WindowsApps\\app.exe"), false, false),
    (Some("C:\\Program Files\\App\\app.exe"), false, false),
    (Some("D:\\Tools\\explorer.exe"), false, false),
    (Some("D:\\x\\MsMpEng.exe"), false, true),
    (Some("D:\\Games\\EasyAntiCheat.exe"), false, true),
    (Some("C:\\ProgramData\\x\\SenseNdr.exe"), false, true),
    (
        Some("C:\\Program Files\\Sunshine\\sunshine.exe"),
        false,
        true,
    ),
    (Some("C:\\Program Files\\App\\"), false, true),
    (None, false, true),
];

const MEM_HANDLE_CASES: [&str; 11] = [
    r#"{"op":"memTrim"}"#,
    r#"{"op":"memTrim","pids":"all"}"#,
    r#"{"op":"memTrim","pids":[1234,"5678"]}"#,
    r#"{"op":"memTrim","pids":[1234,3]}"#,
    r#"{"op":"memTrim","pids":[1234],"shell":"yes","purgeBelowMb":0,"createdBefore":1700000000000}"#,
    r#"{"op":"memTrim","pids":[1234],"shell":false,"purgeBelowMb":-5,"createdBefore":1700000000000}"#,
    r#"{"op":"memTrim","pids":[1234],"shell":false,"purgeBelowMb":"2048","createdBefore":1700000000000}"#,
    // Without the time the process list was read (or with a bad one) nothing starts.
    r#"{"op":"memTrim","pids":[1234],"shell":false,"purgeBelowMb":0}"#,
    r#"{"op":"memTrim","pids":[1234],"shell":false,"purgeBelowMb":0,"createdBefore":"1700000000000"}"#,
    r#"{"op":"memTrim","pids":[1234],"shell":false,"purgeBelowMb":0,"createdBefore":0}"#,
    r#"{"op":"memTrim","pids":[1234],"shell":false,"purgeBelowMb":0,"createdBefore":1.5}"#,
];

fn mem_lines() -> Vec<String> {
    let s = |text: &str| text.to_string();
    vec![
        s(r#"$r.memSizes = @([PlayOutPower.Privilege]::StateSize(), [PlayOutPower.Mem]::CombineInfoSize(), [IntPtr]::Size, [PlayOutPower.Mem]::MaxPids, [PlayOutPower.Mem]::MemoryListsSize())"#),
        s(r#"$memReq = $js.DeserializeObject('{"a":[1234,4321,1234],"b":[1234,4],"c":[1234,"77"],"d":"1234","e":[5.5],"f":[],"g":[true],"h":[1234,null],"i":[99999999999]}')"#),
        s(r#"$r.memPids = @(foreach ($k in 'a','b','c','d','e','f','g','h','i') { $x = [PlayOutPower.Mem]::ParsePids($memReq[$k]); if ($null -eq $x) { 'refused' } else { 'ok:' + ($x -join ',') } })"#),
        s(r#"$r.memPidsNone = ($null -eq [PlayOutPower.Mem]::ParsePids($null))"#),
        s(r#"$r.memPidsCap = @(([PlayOutPower.Mem]::ParsePids([object[]](5..1028))).Length, ($null -eq [PlayOutPower.Mem]::ParsePids([object[]](5..1029))))"#),
        s(r#"$mbReq = $js.DeserializeObject('{"a":[0,2048,1048576,1048577,-1,1.5,"5",true,null]}')"#),
        s(r#"$r.memMb = @(foreach ($v in $mbReq['a']) { [PlayOutPower.Mem]::ParseMb($v) })"#),
        format!(
            "$r.memProtected = @({})",
            PROTECTED_CASES
                .iter()
                .map(|(path, shell, _)| format!(
                    r#"[PlayOutPower.Mem]::Protected({}, ${shell}, 'C:\Windows\')"#,
                    match path {
                        None => "[NullString]::Value".to_string(),
                        Some(p) => ps_string(p),
                    }
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        format!(
            "$r.memNever = @({})",
            HARD_NEVER_NAMES
                .iter()
                .map(|n| format!(
                    r#"[PlayOutPower.Mem]::Protected({}, $true, 'C:\Windows\')"#,
                    ps_string(&format!("D:\\Apps\\{n}.exe"))
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        s(r#"$r.memWindowsDir = @([PlayOutPower.Mem]::WindowsDir(), [PlayOutPower.Mem]::Protected([IO.Path]::Combine([PlayOutPower.Mem]::WindowsDir(), 'System32\notepad.exe'), $false))"#),
        // { free MB, standby MB }: asked or not, unreadable, enough free, a small standby list (a 16 GB PC with 700 MB
        // available: purging would only cost the cache), and the one case it is for (little free, a large standby
        // list).
        format!(
            "$r.memStandby = @({}, ($null -eq [PlayOutPower.Mem]::StandbyDecision(2048, [long[]]@(2047, 2048))))",
            [
                "0, [long[]]@(100, 9000)",
                "2048, $null",
                "2048, [long[]]@(-1, 9000)",
                "2048, [long[]]@(2048, 9000)",
                "1024, [long[]]@(200, 500)",
                "2048, [long[]]@(2047, 2047)",
            ]
            .iter()
            .map(|a| format!("([string][PlayOutPower.Mem]::StandbyDecision({a}))"))
            .collect::<Vec<_>>()
            .join(", ")
        ),
        s(r#"$r.memStatus = @([PlayOutPower.Mem]::StatusText(-1073741727), [PlayOutPower.Mem]::StatusText(-1073741821), [PlayOutPower.Mem]::StatusText(-1073741823))"#),
        // Read only; null where Windows does not answer this account.
        s(r#"$r.memLists = [PlayOutPower.Mem]::FreeAndStandbyMb()"#),
        // A dry run opens and checks, and trims nothing: this PowerShell itself and pid 4 are skipped, an odd pid
        // cannot exist, the test's own process is the fourth (would be trimmed, or protected when it sits in Windows'
        // folder).
        s(r#"$dry = [PlayOutPower.Mem]::Run([int[]]@([int]$env:PLAYOUT_TEST_PID, $PID, 4, 999999), $false, [long]::MaxValue, 2048, $true)"#),
        // The same, as if the process list had been read before any of these processes started (a reused process id).
        s(r#"$r.memDryOld = ([PlayOutPower.Mem]::Run([int[]]@([int]$env:PLAYOUT_TEST_PID, $PID, 4, 999999), $false, [long]1000, 2048, $true))['workingSets']"#),
        s(r#"$timeReq = $js.DeserializeObject('{"a":[1700000000000,1,0,-1,1.5,"5",true,null,9007199254740993]}')"#),
        s(r#"$r.memTime = @(foreach ($v in $timeReq['a']) { [PlayOutPower.Mem]::ParseTime($v) })"#),
        // 2023-11-14T22:13:20Z as a FILETIME, the epoch itself, and nothing.
        s(r#"$r.memFileTime = @([PlayOutPower.Mem]::FileTimeToUnixMs(133444736000000000), [PlayOutPower.Mem]::FileTimeToUnixMs(116444736000000000), [PlayOutPower.Mem]::FileTimeToUnixMs(0))"#),
        s(r#"$r.memTooNew = @([PlayOutPower.Mem]::TooNew(999, 1000), [PlayOutPower.Mem]::TooNew(1000, 1000), [PlayOutPower.Mem]::TooNew(1001, 1000), [PlayOutPower.Mem]::TooNew(-1, 1000))"#),
        s(r#"$r.memDry = @{ ws = $dry['workingSets']; rest = @($dry['modifiedList']['state'], $dry['lowPriorityStandby']['state'], $dry['standby']['state'], $dry['combine']['state']); detail = $dry['combine']['detail'] }"#),
        // Timings: a step that ran says how long it took, a skipped one does not; the whole cleanup has its total.
        s(r#"$r.memDryTimes = @{ total = $dry['totalMs']; ws = $dry['workingSets']['ms']; skippedHaveMs = @(foreach ($n in 'modifiedList','lowPriorityStandby','standby','combine') { $dry[$n].ContainsKey('ms') }); json = $js.Serialize($dry); line = [PlayOutPower.Mem]::Summary($dry) }"#),
        // The helper.log line of a made-up result (nothing runs).
        s(r#"$sumReq = New-Object 'System.Collections.Generic.Dictionary[string,object]'"#),
        s(r#"foreach ($kv in $js.DeserializeObject('[["workingSets",{"state":"done","trimmed":131,"ms":412}],["modifiedList",{"state":"done","ms":1830}],["lowPriorityStandby",{"state":"failed","detail":"access denied","ms":95}],["standby",{"state":"skipped","detail":"enough memory is free"}],["combine",{"state":"done","pages":7,"ms":2210}],["totalMs",4547]]')) { $sumReq[$kv[0]] = $kv[1] }"#),
        s(r#"$r.memSummary = [PlayOutPower.Mem]::Summary($sumReq)"#),
        s(r#"$r.memDryNone = [PlayOutPower.Mem]::TrimProcesses([int[]]@(), $false, [long]::MaxValue, $true)"#),
        s(r#"try { [void][PlayOutPower.Mem]::TrimProcesses([int[]](5..1029), $false, [long]::MaxValue, $true); $r.memTooMany = 'ran' } catch { $r.memTooMany = $_.Exception.InnerException.Message }"#),
        // A privilege Windows does not know: refused before anything is adjusted.
        s(r#"$pv = New-Object PlayOutPower.Privilege('SePlayOutNoSuchPrivilege')"#),
        s(r#"$r.memPrivilege = @($pv.Error, $pv.Changed)"#),
        s(r#"$pv.Dispose()"#),
        // Requests refused before a cleanup starts, and the answer while none ever ran.
        format!(
            "$r.memHandle = @({})",
            MEM_HANDLE_CASES
                .iter()
                .map(|c| format!("[PlayOutPower.Server]::Handle({})", ps_string(c)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        s(r#"$r.memIdle = [PlayOutPower.Server]::Handle('{"op":"memResult"}')"#),
        format!(
            "$r.memExports = @({})",
            MEM_EXPORTS
                .iter()
                .map(|(dll, name)| format!("[ExportProbe]::Has('{dll}', '{name}')"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    ]
}

/// The whole check.ps1, line by line: compile the C# with the fakes, fill `$r`, print it as JSON.
fn script_lines() -> Vec<String> {
    let mut lines: Vec<String> = vec![
        "$ErrorActionPreference = 'Stop'".to_string(),
        "Add-Type -ReferencedAssemblies System.Core, System.Web.Extensions -TypeDefinition @'"
            .to_string(),
        helper_c_sharp(),
        FAKE_CS.to_string(),
        "'@".to_string(),
        "$r = @{}".to_string(),
        format!(
            "$r.encode = @({})",
            ENCODE_CASES
                .iter()
                .map(|(v, u, a, b)| format!(
                    "[string][PlayOutPower.Rapl]::Encode([UInt64]::Parse('{v}'), [double]{}, {}, {})",
                    js_num(*u),
                    ps_literal(*a),
                    ps_literal(*b)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        format!(
            "$r.decode = @({})",
            ENCODE_CASES
                .iter()
                .map(|(v, u, _, _)| {
                    let u = js_num(*u);
                    format!(
                        "@([PlayOutPower.Rapl]::Pl1([UInt64]::Parse('{v}'), [double]{u}), [PlayOutPower.Rapl]::Pl2([UInt64]::Parse('{v}'), [double]{u}), [PlayOutPower.Rapl]::Locked([UInt64]::Parse('{v}')))"
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        format!(
            "$r.range = @({})",
            INFO_CASES
                .iter()
                .map(|v| format!(
                    "[PlayOutPower.Rapl]::Range([UInt64]::Parse('{v}'), [double]0.125)"
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        "$r.units = @([PlayOutPower.Rapl]::UnitWatts([UInt64]0xA0E03), [PlayOutPower.Rapl]::EnergyJoules([UInt64]0xA0E03))".to_string(),
        "$fams = @()".to_string(),
        "foreach ($f in 23, 25, 26, 6) { foreach ($m in 0..200) { $x = [PlayOutPower.Smu]::For($f, $m); if ($x) { $fams += ,@($f, $m, $x.Name, $x.Msg, $x.Rsp, $x.Arg, $x.Stapm, $x.Fast, $x.Slow, $x.MaxWatts) } } }".to_string(),
        "$r.families = $fams".to_string(),
        "$sends = @()".to_string(),
    ];
    for c in &SEND_CASES {
        let f = SMU_FAMILIES
            .iter()
            .find(|x| x.name == c.fam)
            .expect("a family of the table");
        lines.push(format!(
            "$fam = [PlayOutPower.Smu]::For({}, {})",
            f.family, f.models[0]
        ));
        lines.push(format!(
            "$fake = New-Object FakeRegs([uint32]{}, [uint32]{}, [uint32]{}, {}, [uint32]{})",
            f.mailbox.rsp, f.mailbox.msg, c.answer, c.busy, c.initial
        ));
        lines.push(format!(
            "$code = [PlayOutPower.Smu]::Send($fake, $fam, [uint32]{}, [uint32[]]@({}), {MAX_POLLS})",
            c.cmd,
            c.args
                .iter()
                .map(|a| a.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        lines.push(r#"$sends += ,@($code, ($fake.Log -join " "))"#.to_string());
    }
    lines.extend(
        [
            r#"$r.sends = $sends"#,
            r#"$r.badJson = [PlayOutPower.Server]::Handle('{nope')"#,
            r#"$r.unknown = [PlayOutPower.Server]::Handle('{"op":"format"}')"#,
            r#"$r.sddl = [PlayOutPower.Server]::Security('S-1-5-21-1-2-3-1001').GetSecurityDescriptorSddlForm('Access')"#,
            // Boot stamp: this boot, compared with one minute either way.
            r#"$boot = [PlayOutPower.Boot]::Minute()"#,
            r#"$r.bootAge = [Math]::Round(([DateTime]::UtcNow - (New-Object DateTime(1970, 1, 1, 0, 0, 0, [DateTimeKind]::Utc))).TotalMinutes - $boot)"#,
            r#"$st = { param($b) $d = New-Object "System.Collections.Generic.Dictionary[string,object]"; if ($b -ne $null) { $d["boot"] = $b }; $d }"#,
            r#"$r.same = @([PlayOutPower.Boot]::Same((& $st $boot), $boot), [PlayOutPower.Boot]::Same((& $st ($boot + 1)), $boot), [PlayOutPower.Boot]::Same((& $st ($boot - 90)), $boot), [PlayOutPower.Boot]::Same((& $st $null), $boot), [PlayOutPower.Boot]::Same((& $st "x"), $boot))"#,
            // A state.json from another boot is dropped (and deleted); one from this boot is kept.
            r#"$sf = Join-Path $env:PLAYOUT_TEST_DIR 'state.json'"#,
            r#"[IO.File]::WriteAllText($sf, '{"intel610":"123","boot":' + ($boot - 600) + '}')"#,
            r#"$r.stale = @(($null -eq [PlayOutPower.Server]::ReadState($sf, $boot)), (Test-Path -LiteralPath $sf))"#,
            r#"[IO.File]::WriteAllText($sf, '{"intel610":"123","boot":' + $boot + '}')"#,
            r#"$kept = [PlayOutPower.Server]::ReadState($sf, $boot)"#,
            r#"$r.fresh = @([string]$kept['intel610'], (Test-Path -LiteralPath $sf))"#,
            r#"[IO.File]::WriteAllText($sf, '{"intel610":"123"}')"#,
            r#"$r.noBoot = ($null -eq [PlayOutPower.Server]::ReadState($sf, $boot))"#,
            // The saved MSR state is only trusted while the register still holds what PlayOut wrote.
            r#"$ours = { param($w) $d = New-Object "System.Collections.Generic.Dictionary[string,object]"; $d["intel610"] = "1"; if ($w -ne $null) { $d["intel610w"] = $w }; $d }"#,
            r#"$r.stillOurs = @([PlayOutPower.Server]::StillOurs((& $ours '18446744073709551615'), [UInt64]::MaxValue), [PlayOutPower.Server]::StillOurs((& $ours '42'), [UInt64]43), [PlayOutPower.Server]::StillOurs((& $ours $null), [UInt64]43), [PlayOutPower.Server]::StillOurs($null, [UInt64]43))"#,
            // AMD: no backup of the limits in force -> refuse.
            r#"try { [void][PlayOutPower.Server]::AmdBackup($null); $r.amdNull = "no error" } catch { $r.amdNull = $_.Exception.InnerException.Message }"#,
            r#"$bk = [PlayOutPower.Server]::AmdBackup([float[]]@(15, 9, 25, 20, 18, 12))"#,
            r#"$r.amdBackup = @($bk["amdStapm"], $bk["amdFast"], $bk["amdSlow"])"#,
            // user.sid: local or domain users only.
            r#"$r.sids = @([PlayOutPower.Server]::UserSid("S-1-5-21-1-2-3-1001`r`n"), [PlayOutPower.Server]::UserSid('S-1-5-18'), [PlayOutPower.Server]::UserSid('S-1-5-21-1-2-3-1001; x'), [PlayOutPower.Server]::UserSid($null))"#,
        ]
        .map(String::from),
    );
    // Dynamic TDP: PresentMon's CSV, the pids of an fpsStart, the fps ops without a PresentMon running.
    lines.push(format!(
        "$meter = [PlayOutPower.FpsMeter]::new([int[]]@({}))",
        FPS_PIDS
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    for (l, t) in fps_lines() {
        lines.push(format!(
            "$meter.Push({}, [double]{})",
            ps_string(&l),
            js_num(t)
        ));
    }
    lines.push(format!(
        "$fr = @(); foreach ($t in {}) {{ $fr += ,($meter.Read([double]$t)) }}; $r.fpsReads = $fr",
        FPS_READS
            .iter()
            .map(|t| js_num(*t))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    lines.extend(
        [
            r#"$js = New-Object System.Web.Script.Serialization.JavaScriptSerializer"#,
            r#"$req = $js.DeserializeObject('{"pids":[1234,4,1234,5.5,"77",true,99999999999,42,null]}')"#,
            r#"$r.pids = @([PlayOutPower.Fps]::ParsePids($req['pids']))"#,
            r#"$r.pidsString = @([PlayOutPower.Fps]::ParsePids('1234'))"#,
            r#"$r.fpsIdle = [PlayOutPower.Server]::Handle('{"op":"fps"}')"#,
            r#"$r.fpsNoPids = [PlayOutPower.Server]::Handle('{"op":"fpsStart","pids":[]}')"#,
            r#"$r.fpsStop = [PlayOutPower.Server]::Handle('{"op":"fpsStop"}')"#,
            r#"$r.fpsConst = @([PlayOutPower.Fps]::Sha256, [PlayOutPower.Fps]::Arguments, [PlayOutPower.Fps]::Exe)"#,
            // Never runs a PresentMon that is missing or not the pinned copy.
            r#"try { [PlayOutPower.Fps]::Start($env:PLAYOUT_TEST_DIR, [int[]]@(1234)); $r.pmMissing = "started" } catch { $r.pmMissing = $_.Exception.InnerException.Message }"#,
            r#"[IO.File]::WriteAllText((Join-Path $env:PLAYOUT_TEST_DIR 'PresentMon.exe'), 'not presentmon')"#,
            r#"try { [PlayOutPower.Fps]::Start($env:PLAYOUT_TEST_DIR, [int[]]@(1234)); $r.pmSwapped = "started" } catch { $r.pmSwapped = $_.Exception.InnerException.Message }"#,
            r#"$r.pmRunning = [PlayOutPower.Fps]::Running()"#,
        ]
        .map(String::from),
    );
    lines.extend(rtss_lines());
    lines.extend(mem_lines());
    lines.push("$r | ConvertTo-Json -Depth 6 -Compress".to_string());
    lines
}

/// How long the PowerShell run may take (compiling the C# is most of it).
const POWERSHELL_TIMEOUT: Duration = Duration::from_secs(120);

/// `beforeAll`: runs check.ps1 once. `None` off Windows (the suite is skipped there).
fn run_powershell() -> Option<Value> {
    if !cfg!(windows) {
        return None;
    }
    let dir = tempfile::Builder::new()
        .prefix("playout-helper-cs-")
        .tempdir()
        .expect("a temporary folder");
    let file = dir.path().join("check.ps1");
    std::fs::write(&file, format!("\u{feff}{}", script_lines().join("\r\n")))
        .expect("check.ps1 written");
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&file)
        .env("PLAYOUT_TEST_DIR", dir.path())
        .env("PLAYOUT_TEST_PID", std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // windowsHide: CREATE_NO_WINDOW.
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().expect("powershell.exe started");
    let read_all = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = read_all(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = read_all(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let started = Instant::now();
    let status = loop {
        match child.try_wait().expect("powershell.exe waited for") {
            Some(status) => break Some(status),
            None if started.elapsed() > POWERSHELL_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    // afterAll: the folder goes with `dir`.
    drop(dir);
    let code = status.and_then(|s| s.code());
    if code != Some(0) {
        let shown = match code {
            Some(c) => c.to_string(),
            None => "null".to_string(),
        };
        let text = if stderr.is_empty() { stdout } else { stderr };
        panic!("PowerShell failed ({shown}): {text}");
    }
    Some(serde_json::from_str(stdout.trim()).expect("the script's JSON result"))
}

static RESULT: LazyLock<Option<Value>> = LazyLock::new(run_powershell);

/// The script's `$r`; `None` where the suite does not run (not Windows).
fn result() -> Option<&'static Value> {
    RESULT.as_ref()
}

/// vitest's `toEqual` over JSON: numbers by value (PowerShell prints a whole double as `15.0`), arrays in order,
/// objects by key.
fn loose_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| loose_eq(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, p)| y.get(k).is_some_and(|q| loose_eq(p, q)))
        }
        _ => a == b,
    }
}

macro_rules! assert_json_eq {
    ($got:expr, $want:expr) => {{
        let got: &Value = &$got;
        let want: &Value = &$want;
        assert!(loose_eq(got, want), "got  {got}\nwant {want}");
    }};
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or_else(|| panic!("not a number: {v}"))
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

fn list(v: &Value) -> &Vec<Value> {
    v.as_array().unwrap_or_else(|| panic!("not a list: {v}"))
}

/// `JSON.parse` of an answer line the helper gave.
fn parsed(v: &Value) -> Value {
    serde_json::from_str(text(v)).unwrap_or_else(|e| panic!("not JSON ({e}): {v}"))
}

fn matches(pattern: &str, v: &str) -> bool {
    Regex::new(pattern).expect("a valid pattern").is_match(v)
}

/// Node's `os.totalmem()`: the PC's physical memory in bytes.
#[cfg(windows)]
fn total_mem() -> u64 {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    // SAFETY: the buffer is a live MEMORYSTATUSEX with its length set, as the call requires.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    assert!(ok != 0, "GlobalMemoryStatusEx failed");
    status.total_phys
}

#[cfg(not(windows))]
fn total_mem() -> u64 {
    u64::MAX
}

// power helper C# (compiled with Add-Type)

#[test]
fn encodes_msr_0x610_like_msr_ts() {
    let Some(result) = result() else { return };
    let got: Vec<u64> = list(&result["encode"])
        .iter()
        .map(|s| text(s).parse::<u64>().expect("a 64-bit value"))
        .collect();
    let want: Vec<u64> = ENCODE_CASES
        .iter()
        .map(|(v, u, a, b)| encode_power_limit(*v, *u, *a, *b))
        .collect();
    assert_eq!(got, want);
}

#[test]
fn decodes_msr_0x610_like_msr_ts() {
    let Some(result) = result() else { return };
    let want: Vec<Value> = ENCODE_CASES
        .iter()
        .map(|(v, u, _, _)| {
            let d = decode_power_limit(*v, *u);
            json!([d.pl1, d.pl2, d.locked])
        })
        .collect();
    assert_json_eq!(result["decode"], Value::Array(want));
}

#[test]
fn computes_the_intel_watts_range_like_msr_ts() {
    let Some(result) = result() else { return };
    let want: Vec<Value> = INFO_CASES
        .iter()
        .map(|v| {
            let r = intel_watts_range(&decode_power_info(*v, 0.125));
            json!([r.min, r.max])
        })
        .collect();
    assert_json_eq!(result["range"], Value::Array(want));
    assert_json_eq!(result["units"], json!([1.0 / 8.0, 1.0 / 16384.0]));
}

#[test]
fn has_the_same_smu_family_table_as_smu_ts() {
    let Some(result) = result() else { return };
    let mut want: Vec<Value> = Vec::new();
    for f in [23, 25, 26, 6] {
        for m in 0..=200 {
            // PORT-NOTE: the original builds `{ vendor: 'amd', family, model }` by hand; the identifier text AMD
            // CPUs report gives the same CpuId through parse_cpu_identifier.
            let cpu = parse_cpu_identifier(Some(&format!("AMD64 Family {f} Model {m} Stepping 1")));
            if let Some(x) = smu_family_for(cpu.as_ref()) {
                want.push(json!([
                    f,
                    m,
                    x.name,
                    x.mailbox.msg,
                    x.mailbox.rsp,
                    x.mailbox.arg,
                    x.cmds.stapm,
                    x.cmds.fast,
                    x.cmds.slow,
                    x.max_watts
                ]));
            }
        }
    }
    assert_json_eq!(result["families"], Value::Array(want));
}

#[test]
fn drives_the_mp1_mailbox_in_the_same_order_as_smu_ts() {
    let Some(result) = result() else { return };
    let got = list(&result["sends"]);
    for (i, c) in SEND_CASES.iter().enumerate() {
        let f = SMU_FAMILIES
            .iter()
            .find(|x| x.name == c.fam)
            .expect("a family of the table");
        let mut fake = FakeRegs::new(
            f.mailbox.rsp as u32,
            f.mailbox.msg as u32,
            c.answer,
            c.busy,
            c.initial,
        );
        let code = smu_send(
            &mut fake,
            &f.mailbox,
            c.cmd as _,
            c.args,
            Some(MAX_POLLS as _),
        );
        assert_eq!(num(&got[i][0]), code as f64);
        assert_eq!(text(&got[i][1]), fake.log.join(" "));
    }
    // The reference itself: success after the busy reads, unknown command passed through, timeout = 0.
    let codes: Vec<f64> = got.iter().map(|g| num(&g[0])).collect();
    assert_eq!(codes, vec![1.0, 254.0, 0.0, 0.0]);
}

#[test]
fn answers_bad_requests_with_an_error_line() {
    let Some(result) = result() else { return };
    assert_json_eq!(
        parsed(&result["badJson"]),
        json!({ "ok": false, "error": "Not a JSON request." })
    );
    assert_json_eq!(
        parsed(&result["unknown"]),
        json!({ "ok": false, "error": "Unknown request." })
    );
}

#[test]
fn opens_the_pipe_to_the_installing_user_system_and_administrators_only_never_over_the_network() {
    let Some(result) = result() else { return };
    let sddl = text(&result["sddl"]);
    // Network logons: denied all; SYSTEM and Administrators: all; the user (from user.sid): generic read + write
    // (0x12019f), no WRITE_DAC or delete.
    assert!(matches(r"\(D;;0x1f019f;;;NU\)", sddl), "{sddl}");
    assert!(matches(r"\(A;;0x1f019f;;;SY\)", sddl), "{sddl}");
    assert!(matches(r"\(A;;0x1f019f;;;BA\)", sddl), "{sddl}");
    assert!(
        matches(r"\(A;;0x12019f;;;S-1-5-21-1-2-3-1001\)", sddl),
        "{sddl}"
    );
    assert!(!matches(r";;;(WD|AU|BU|IU)\)", sddl), "{sddl}");
}

#[test]
fn reads_the_user_the_pipe_is_for_from_user_sid_local_or_domain_users_only() {
    let Some(result) = result() else { return };
    assert_json_eq!(
        result["sids"],
        json!(["S-1-5-21-1-2-3-1001", null, null, null])
    );
}

#[test]
fn stamps_the_saved_limits_with_this_boot_and_drops_a_state_from_another_boot() {
    let Some(result) = result() else { return };
    // Boot minute = now minus the uptime: in the past, and the same for two readings.
    assert!(num(&result["bootAge"]) >= 0.0);
    assert_json_eq!(result["same"], json!([true, true, false, false, false]));
    // Another boot: dropped and deleted, so the next set reads the limits in force as the new "before".
    assert_json_eq!(result["stale"], json!([true, false]));
    assert_json_eq!(result["fresh"], json!(["123", true]));
    // A state without a boot stamp (an older helper's) is not trusted either.
    assert_json_eq!(result["noBoot"], json!(true));
}

#[test]
fn trusts_the_saved_msr_value_only_while_the_register_still_holds_what_playout_wrote() {
    let Some(result) = result() else { return };
    // Equal; changed by the firmware (a fast-startup boot keeps the uptime) or a tool; no record (a write in flight).
    assert_json_eq!(result["stillOurs"], json!([true, false, true, true]));
}

#[test]
fn reads_presentmon_csv_like_presentmon_ts_fps_meter_busiest_watched_pid_rolling_window() {
    let Some(result) = result() else { return };
    let mut ts = FpsMeter::new(FPS_PIDS.iter().map(|p| i64::from(*p)));
    for (l, t) in fps_lines() {
        ts.push(&l, t);
    }
    let want: Vec<Option<[f64; 4]>> = FPS_READS
        .iter()
        .map(|t| {
            ts.read(*t).map(|x| {
                [
                    x.fps as f64,
                    x.frame_time_ms as f64,
                    x.pid as f64,
                    x.frames as f64,
                ]
            })
        })
        .collect();
    let got: Vec<Option<Vec<f64>>> = list(&result["fpsReads"])
        .iter()
        .map(|x| match x.as_array() {
            Some(a) if !a.is_empty() => Some(a.iter().map(num).collect()),
            _ => None,
        })
        .collect();
    assert_eq!(got.len(), want.len());
    for (g, w) in got.iter().zip(&want) {
        match w {
            None => assert!(g.is_none(), "{g:?}"),
            Some(w) => {
                let g = g.as_ref().expect("a reading");
                for (j, v) in g.iter().enumerate() {
                    // toBeCloseTo(_, 6)
                    assert!((v - w[j]).abs() < 0.5e-6, "{v} is not close to {}", w[j]);
                }
            }
        }
    }
    // The reference: the game's ~60 fps (most frames) wins over the launcher's 30, the overlay's short 1000 fps
    // burst and the unwatched dwm; gone after the window.
    assert_eq!(want[0].expect("a reading")[2], 100.0);
    assert_eq!(want[2].expect("a reading")[2], 100.0);
    assert!(want[0].expect("a reading")[0] > 55.0);
    assert!(want[3].is_none());
}

#[test]
fn takes_only_sane_pids_from_fps_start_and_answers_the_fps_ops_without_presentmon() {
    let Some(result) = result() else { return };
    assert_json_eq!(result["pids"], json!([1234, 42]));
    assert_json_eq!(result["pidsString"], json!([]));
    assert_json_eq!(
        parsed(&result["fpsIdle"]),
        json!({ "ok": true, "running": false, "fps": null })
    );
    assert_json_eq!(
        parsed(&result["fpsNoPids"]),
        json!({ "ok": false, "error": "No processes to measure." })
    );
    assert_json_eq!(parsed(&result["fpsStop"]), json!({ "ok": true }));
    assert_json_eq!(
        result["fpsConst"],
        json!([
            PRESENTMON_DOWNLOAD.sha256,
            PRESENTMON_ARGS.join(" "),
            "PresentMon.exe"
        ])
    );
}

#[test]
fn never_starts_a_presentmon_that_is_missing_or_not_the_pinned_copy() {
    let Some(result) = result() else { return };
    assert_json_eq!(
        result["pmMissing"],
        json!("PresentMon is missing; reinstall the power helper.")
    );
    assert_json_eq!(
        result["pmSwapped"],
        json!("PresentMon.exe is not the copy PlayOut installed; reinstall the power helper.")
    );
    assert_json_eq!(result["pmRunning"], json!(false));
}

#[test]
fn edits_rtss_profiles_exactly_like_rtss_ini_ts() {
    let Some(result) = result() else { return };
    let set: Vec<Value> = INI_CASES
        .iter()
        .map(|(t, s, k, v)| json!(set_ini_value(*t, s, k, *v)))
        .collect();
    assert_json_eq!(result["iniSet"], Value::Array(set));
    let get: Vec<Value> = INI_CASES
        .iter()
        .map(|(t, s, k, _)| json!(format!("{}|", get_ini_value(*t, s, k).unwrap_or_default())))
        .collect();
    assert_json_eq!(result["iniGet"], Value::Array(get));
    let empty: Vec<Value> = INI_CASES
        .iter()
        .map(|(t, _, _, _)| json!(ini_is_empty(*t)))
        .collect();
    assert_json_eq!(result["iniEmpty"], Value::Array(empty));
    let exes: Vec<Value> = exe_cases()
        .iter()
        .map(|e| json!(is_profile_exe(e)))
        .collect();
    assert_json_eq!(result["exes"], Value::Array(exes));
}

#[test]
fn limits_a_program_in_its_own_profile_and_puts_back_exactly_what_was_there() {
    let Some(result) = result() else { return };
    let hooking = "[Hooking]\r\nUseDetours=1\r\n";
    assert_json_eq!(
        result["a"],
        json!([
            {
                "created": false,
                "fps": 60,
                "text": format!("{hooking}[Framerate]\r\nLimit=60\r\nLimitDenominator=1\r\n"),
                "rec": true
            },
            {
                "created": false,
                "fps": 90,
                "text": format!("{hooking}[Framerate]\r\nLimit=90\r\nLimitDenominator=1\r\n"),
                "rec": true
            },
            { "created": false, "fps": 0, "text": hooking, "rec": false }
        ])
    );
    assert_json_eq!(
        result["b"],
        json!([
            {
                "created": true,
                "fps": 45,
                "text": "[Framerate]\r\nLimit=45\r\nLimitDenominator=1\r\n",
                "rec": true
            },
            { "created": true, "fps": 0, "text": "<absent>", "rec": false }
        ])
    );
    // Someone else changed the file since: only the Limit and LimitDenominator lines go back.
    assert_eq!(
        text(&result["c"][1]["text"]),
        "[Framerate]\r\nLimit=30\r\nSyncDisplay=0\r\n"
    );
    // A fractional limit: the denominator is 1 while PlayOut's limit is on, then back to RTSS's own.
    let i = &result["i"];
    assert_eq!(
        text(&i[0]["text"]),
        "[Framerate]\r\nLimit=60\r\nLimitDenominator=1\r\n"
    );
    assert_eq!(
        text(&i[1]["text"]),
        "[Framerate]\r\nLimit=5994\r\nLimitDenominator=100\r\n[OSD]\r\nEnableOSD=1\r\n"
    );
    // Never limited by PlayOut: left alone.
    assert_json_eq!(
        result["d"],
        json!({ "created": false, "fps": 0, "text": "[Hooking]\r\nX=1\r\n", "rec": false })
    );
    // Created by PlayOut but holding another setting now: kept, without the limit.
    assert_eq!(
        text(&result["e"][1]["text"]),
        "[Framerate]\r\n[Hooking]\r\nEnableHooking=0\r\n"
    );
    let recs: Vec<Value> = list(&result["fg"])
        .iter()
        .map(|x| x["rec"].clone())
        .collect();
    assert_json_eq!(Value::Array(recs), json!([true, true, true, false]));
}

#[test]
fn excludes_playout_from_hooking_keeping_the_rest_of_its_profile() {
    let Some(result) = result() else { return };
    assert_json_eq!(
        result["self"],
        json!([true, "[Hooking]\r\nEnableHooking=0\r\n", false])
    );
    assert_json_eq!(
        result["selfH"],
        json!([true, "[Hooking]\r\nEnableHooking=0\r\nUseDetours=1\r\n"])
    );
}

#[test]
fn writes_only_exe_cfg_files_in_profiles_never_global_and_leaves_no_temporary_file() {
    let Some(result) = result() else { return };
    assert_json_eq!(
        result["files"],
        json!([
            "A.exe.cfg",
            "C.exe.cfg",
            "D.exe.cfg",
            "E.exe.cfg",
            "H.exe.cfg",
            "I.exe.cfg",
            "PlayOut.exe.cfg"
        ])
    );
    assert_json_eq!(result["global"], json!("Not a program name."));
    assert_json_eq!(result["tooHigh"], json!("Not a frame rate limit."));
    assert_json_eq!(result["selfBad"], json!("Not a program name."));
}

#[test]
fn takes_rtss_from_an_absolute_local_install_folder_with_rtss_exe_and_profiles_only() {
    let Some(result) = result() else { return };
    let missing = "RivaTuner Statistics Server is not installed";
    assert_json_eq!(
        result["install"],
        json!([missing, missing, missing, missing, result["installWant"]])
    );
}

#[test]
fn refuses_an_rtss_folder_users_can_change_a_junction_and_a_hard_linked_profile() {
    let Some(result) = result() else { return };
    assert_json_eq!(
        result["installUser"],
        json!([
            "RivaTuner's folder is not protected (any user could change it), so PlayOut does not write its profiles."
        ])
    );
    assert_json_eq!(result["adminOwned"], json!([false, false, true]));
    assert_json_eq!(
        result["hardLink"],
        json!("The RivaTuner profile of M.exe is a link; it was left alone.")
    );
    assert_json_eq!(result["hardLinkText"], json!("keep"));
}

#[test]
fn puts_back_every_limit_and_the_hooking_exclusions_before_the_helper_is_removed() {
    let Some(result) = result() else { return };
    // J and L limits, PlayOut.exe and H.exe exclusions.
    assert_json_eq!(result["restored"], json!(4));
    assert_json_eq!(
        result["afterRestore"],
        json!([
            "[Hooking]\r\nUseDetours=1\r\n",
            "<absent>",
            "<absent>",
            "[Hooking]\r\nEnableHooking=1\r\nUseDetours=1\r\n",
            false
        ])
    );
    assert_json_eq!(result["restoredAgain"], json!(0));
}

#[test]
fn refuses_bad_rtss_requests_before_touching_anything() {
    let Some(result) = result() else { return };
    let answers: Vec<Value> = list(&result["handle"]).iter().map(parsed).collect();
    assert_json_eq!(
        Value::Array(answers),
        json!([
            { "ok": false, "error": "Not a program name." },
            { "ok": false, "error": "Not a frame rate limit." },
            { "ok": false, "error": "Not a frame rate limit." },
            { "ok": false, "error": "Not a frame rate limit." },
            { "ok": false, "error": "Not a program name." },
            { "ok": false, "error": "Not a program name." }
        ])
    );
    assert_json_eq!(
        result["fpsParse"],
        json!([60, 0, 1000, -1, -1, -1, -1, -1, -1])
    );
}

#[test]
fn lays_out_the_token_privilege_and_memory_combine_structures_as_windows_expects() {
    let Some(result) = result() else { return };
    let sizes: Vec<f64> = list(&result["memSizes"]).iter().map(num).collect();
    let (state, combine, pointer, max_pids, lists) =
        (sizes[0], sizes[1], sizes[2], sizes[3], sizes[4]);
    assert_eq!(state, 16.0);
    assert_eq!(combine, if pointer == 8.0 { 24.0 } else { 12.0 });
    assert_eq!(lists, 22.0 * pointer);
    assert_eq!(max_pids, MAX_TRIM_PIDS as f64);
}

#[test]
fn takes_a_memory_cleanup_pid_list_only_when_every_entry_is_a_whole_pid_above_4_at_most_the_cap() {
    let Some(result) = result() else { return };
    assert_json_eq!(
        result["memPids"],
        json!([
            "ok:1234,4321",
            "refused",
            "refused",
            "refused",
            "refused",
            "ok:",
            "refused",
            "refused",
            "refused"
        ])
    );
    assert_json_eq!(result["memPidsNone"], json!(true));
    assert_json_eq!(result["memPidsCap"], json!([MAX_TRIM_PIDS, true]));
    assert_json_eq!(
        result["memMb"],
        json!([0, 2048, MAX_PURGE_BELOW_MB, -1, -1, -1, -1, -1, 0])
    );
}

#[test]
fn never_trims_windows_security_software_anti_cheat_or_streaming_whatever_the_pid_list_says() {
    let Some(result) = result() else { return };
    let want: Vec<Value> = PROTECTED_CASES
        .iter()
        .map(|(_, _, want)| json!(want))
        .collect();
    assert_json_eq!(result["memProtected"], Value::Array(want));
    let never: Vec<Value> = HARD_NEVER_NAMES.iter().map(|_| json!(true)).collect();
    assert_json_eq!(result["memNever"], Value::Array(never));
    let windows_dir = text(&result["memWindowsDir"][0]);
    let notepad = &result["memWindowsDir"][1];
    assert!(matches(r"^[A-Za-z]:\\.*\\$", windows_dir), "{windows_dir}");
    assert_json_eq!(*notepad, json!(true));
}

#[test]
fn purges_the_whole_standby_list_only_when_asked_little_memory_is_free_and_the_list_is_large() {
    let Some(result) = result() else { return };
    assert_json_eq!(
        result["memStandby"],
        json!([
            "not asked for",
            "the memory lists could not be read",
            "the memory lists could not be read",
            "enough memory is free",
            "the standby list is small",
            "the standby list is small",
            true
        ])
    );
    assert_json_eq!(
        result["memStatus"],
        json!([
            "the privilege is not held",
            "this Windows version does not support it",
            "status 0xC0000001"
        ])
    );
    // Free and standby memory are parts of the PC's memory, and both are available memory.
    let read = &result["memLists"];
    if !read.is_null() {
        let read: Vec<f64> = list(read).iter().map(num).collect();
        assert_eq!(read.len(), 2);
        assert!(read[0] >= 0.0);
        assert!(read[1] >= 0.0);
        assert!(read[0] + read[1] <= (total_mem() as f64 / 1_048_576.0).ceil());
    }
}

#[test]
fn opens_and_checks_the_processes_in_a_dry_run_and_does_nothing_else() {
    let Some(result) = result() else { return };
    let dry = &result["memDry"];
    let ws = &dry["ws"];
    assert_eq!(text(&ws["state"]), "done");
    // The PowerShell running this and pid 4 are skipped; the odd pid does not exist; this test's process is the
    // fourth.
    assert_eq!(num(&ws["gone"]), 1.0);
    assert!(num(&ws["skipped"]) >= 2.0);
    assert_eq!(
        num(&ws["trimmed"]) + num(&ws["denied"]) + num(&ws["skipped"]) + num(&ws["gone"]),
        4.0
    );
    assert_json_eq!(
        dry["rest"],
        json!(["skipped", "skipped", "skipped", "skipped"])
    );
    assert_eq!(text(&dry["detail"]), "dry run");
    assert_json_eq!(result["memDryNone"], json!([0, 0, 0, 0]));
}

#[test]
fn times_each_step_that_ran_and_the_whole_cleanup_in_whole_milliseconds() {
    let Some(result) = result() else { return };
    let t = &result["memDryTimes"];
    let (total, ws) = (num(&t["total"]), num(&t["ws"]));
    for ms in [ws, total] {
        assert_eq!(ms.fract(), 0.0);
        assert!(ms >= 0.0);
        assert!(ms < 60_000.0);
    }
    assert!(total >= ws);
    assert_json_eq!(t["skippedHaveMs"], json!([false, false, false, false]));
    // As it goes over the pipe, and as PlayOut reads it.
    let steps = parse_mem_steps(&parsed(&t["json"]));
    assert_eq!(steps.total_ms.map(|v| v as f64), Some(total));
    assert_eq!(
        steps.steps.working_sets,
        MemoryStep {
            state: MemoryStepState::Done,
            detail: None,
            ms: Some(ws as i64),
        }
    );
    assert_eq!(
        steps.steps.combine,
        Some(MemoryStep {
            state: MemoryStepState::Skipped,
            detail: Some("dry run".to_string()),
            ms: None,
        })
    );
    let line = text(&t["line"]);
    assert!(
        matches(
            r"^memory: workingSets=done \(\d+ trimmed, \d+ ms\) modifiedList=skipped \(dry run\) lowPriorityStandby=skipped \(dry run\) standby=skipped \(dry run\) combine=skipped \(dry run\) total=\d+ ms$",
            line
        ),
        "{line}"
    );
    assert_json_eq!(
        result["memSummary"],
        json!("memory: workingSets=done (131 trimmed, 412 ms) modifiedList=done (1830 ms) lowPriorityStandby=failed (access denied, 95 ms) standby=skipped (enough memory is free) combine=done (2210 ms) total=4547 ms")
    );
}

#[test]
fn refuses_a_list_of_too_many_processes() {
    let Some(result) = result() else { return };
    assert_json_eq!(result["memTooMany"], json!("Too many processes."));
}

#[test]
fn leaves_alone_every_process_created_after_the_process_list_was_read_a_reused_process_id() {
    let Some(result) = result() else { return };
    let old = &result["memDryOld"];
    assert_eq!(text(&old["state"]), "done");
    // This test's process, which the run above let through, is now skipped (or denied when it could not be opened).
    assert_eq!(num(&old["trimmed"]), 0.0);
    assert_eq!(num(&old["gone"]), 1.0);
    assert_eq!(num(&old["skipped"]) + num(&old["denied"]), 3.0);
    assert_json_eq!(
        result["memTime"],
        json!([1_700_000_000_000_i64, 1, -1, -1, -1, -1, -1, -1, -1])
    );
    assert_json_eq!(
        result["memFileTime"],
        json!([1_700_000_000_000_i64, -1, -1])
    );
    // Created before the list was read: fine. At that moment, later, or unknown: too new.
    assert_json_eq!(result["memTooNew"], json!([false, true, true, true]));
}

#[test]
fn reports_a_privilege_windows_does_not_know_instead_of_adjusting_anything() {
    let Some(result) = result() else { return };
    let error = text(&result["memPrivilege"][0]);
    let changed = &result["memPrivilege"][1];
    assert!(
        matches(
            r"^Windows does not know the privilege SePlayOutNoSuchPrivilege \(error \d+\)$",
            error
        ),
        "{error}"
    );
    assert_json_eq!(*changed, json!(false));
}

#[test]
fn refuses_bad_memory_cleanup_requests_before_anything_starts() {
    let Some(result) = result() else { return };
    let answers: Vec<Value> = list(&result["memHandle"]).iter().map(parsed).collect();
    let not_list = json!({ "ok": false, "error": "Not a list of processes." });
    assert_json_eq!(
        Value::Array(answers),
        json!([
            not_list,
            not_list,
            not_list,
            not_list,
            { "ok": false, "error": "Not a yes or no." },
            { "ok": false, "error": "Not a memory amount." },
            { "ok": false, "error": "Not a memory amount." },
            { "ok": false, "error": "Not a time." },
            { "ok": false, "error": "Not a time." },
            { "ok": false, "error": "Not a time." },
            { "ok": false, "error": "Not a time." }
        ])
    );
    // No cleanup ever ran in this process.
    assert_json_eq!(
        parsed(&result["memIdle"]),
        json!({ "ok": true, "id": 0, "running": false })
    );
}

#[test]
fn binds_the_memory_cleanup_to_entry_points_this_windows_exports_looked_up_never_called() {
    let Some(result) = result() else { return };
    let want: Vec<Value> = MEM_EXPORTS.iter().map(|_| json!(true)).collect();
    assert_json_eq!(result["memExports"], Value::Array(want));
}

#[test]
fn refuses_to_set_amd_limits_when_the_limits_in_force_could_not_be_backed_up() {
    let Some(result) = result() else { return };
    assert_json_eq!(
        result["amdNull"],
        json!("Could not read the current power limits, so they were not changed.")
    );
    assert_json_eq!(result["amdBackup"], json!([15, 25, 18]));
}
