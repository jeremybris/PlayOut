//! The user-level native calls of the Power section, in a PowerShell worker (create_ps_worker) with one small C#
//! class: ATKACPI DSTS / DEVS (ASUS firmware, no admin), PowerReadAC/DCValueIndex (the processor settings of the
//! active plan, hidden ones included, whatever the Windows language), the Windows power mode overlays for AC and for
//! DC (raw GUIDs from HKLM\...\Power\User\PowerSchemes, readable without admin) and
//! PowerSetUserConfiguredAC/DCPowerMode (powrprof, Windows 11 22H2+; their presence is checked with GetProcAddress
//! first). Windows PowerShell 5.1 compiles C# 5 only.

// NOT-PORTED: the C# class PlayOut.PerfNative and the PowerShell around it stay C# and PowerShell: Windows PowerShell
// compiles the class with Add-Type and runs it in the worker process (see notes/not-ported/core_performance_4.md).
// The text is kept verbatim.
//
// PORT-NOTE: the TypeScript built the scripts from template strings (the ATK ioctl, method tags and device ids of
// asus.ts as hex, the GUIDs of powercfg.ts). They are constants here, with those values written out, so they stay
// `&'static str`; native_tests.rs checks every written-out value against the constant it comes from.

use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::asus::{asus_caps, AsusCaps, AsusProbe};
use super::powercfg::{normalize_guid, CpuPowerValues};
use super::smu::{parse_cpu_identifier, CpuId};
use crate::i18n::t_main;
use crate::system::ps_worker::{PsRunOptions, PsRunner};

/// `0x0022240C`: eight upper-case hex digits, as the scripts write the ATK numbers.
pub(crate) fn hex(n: u32) -> String {
    format!("0x{n:08X}")
}

/// Added to the worker's init (once per powershell.exe).
pub const PERF_NATIVE_INIT: &str = r##"
if (-not ('PlayOut.PerfNative' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using Microsoft.Win32;
namespace PlayOut {
  public static class PerfNative {
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateFile(string name, uint access, uint share, IntPtr sa, uint creation, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(IntPtr h, uint code, byte[] inBuf, int inLen, byte[] outBuf, int outLen, out int returned, IntPtr overlapped);
    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr h);
    [DllImport("powrprof.dll")]
    static extern uint PowerGetActiveScheme(IntPtr root, out IntPtr scheme);
    [DllImport("powrprof.dll")]
    static extern uint PowerReadACValueIndex(IntPtr root, ref Guid scheme, ref Guid sub, ref Guid setting, out uint value);
    [DllImport("powrprof.dll")]
    static extern uint PowerReadDCValueIndex(IntPtr root, ref Guid scheme, ref Guid sub, ref Guid setting, out uint value);
    [DllImport("kernel32.dll")]
    static extern IntPtr LocalFree(IntPtr p);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr LoadLibraryW(string path);
    [DllImport("kernel32.dll", CharSet = CharSet.Ansi, BestFitMapping = false)]
    static extern IntPtr GetProcAddress(IntPtr module, string name);
    // Bound on first call only: never called unless OverlayApi() found both exports.
    [DllImport("powrprof.dll")]
    static extern uint PowerSetUserConfiguredACPowerMode(ref Guid mode);
    [DllImport("powrprof.dll")]
    static extern uint PowerSetUserConfiguredDCPowerMode(ref Guid mode);
    [StructLayout(LayoutKind.Sequential)]
    struct PowerStatus { public byte AcLine, BatteryFlag, BatteryPercent, SystemStatus; public int LifeTime, FullLifeTime; }
    [DllImport("kernel32.dll")]
    static extern bool GetSystemPowerStatus(out PowerStatus status);

    // -2: no ATKACPI device (not an ASUS PC); -1: the firmware refused the call; else the raw 32-bit answer.
    static long Atk(uint method, uint devid, uint value) {
      IntPtr h = CreateFile(@"\\.\ATKACPI", 0xC0000000, 3, IntPtr.Zero, 3, 0x80, IntPtr.Zero);
      if (h == new IntPtr(-1)) return -2;
      try {
        byte[] inb = new byte[16];
        BitConverter.GetBytes(method).CopyTo(inb, 0);
        BitConverter.GetBytes(8u).CopyTo(inb, 4);
        BitConverter.GetBytes(devid).CopyTo(inb, 8);
        BitConverter.GetBytes(value).CopyTo(inb, 12);
        byte[] outb = new byte[16];
        int ret;
        if (!DeviceIoControl(h, 0x0022240C, inb, 16, outb, 16, out ret, IntPtr.Zero)) return -1;
        return BitConverter.ToUInt32(outb, 0);
      } finally {
        CloseHandle(h);
      }
    }

    public static long AtkGet(uint devid) { return Atk(0x53545344, devid, 0); }
    public static long AtkSet(uint devid, uint value) { return Atk(0x53564544, devid, value); }

    // The active plan's GUID, or null.
    public static string ActiveScheme() {
      IntPtr p;
      if (PowerGetActiveScheme(IntPtr.Zero, out p) != 0) return null;
      Guid scheme = (Guid)Marshal.PtrToStructure(p, typeof(Guid));
      LocalFree(p);
      return scheme.ToString("D");
    }

    // [ac, dc] of a processor setting in the given plan, or null.
    public static long[] ReadProcessor(string schemeId, string setting) {
      if (String.IsNullOrEmpty(schemeId)) return null;
      Guid scheme = new Guid(schemeId);
      Guid sub = new Guid("54533251-82be-4824-96c1-47b60b740d00");
      Guid s = new Guid(setting);
      uint ac, dc;
      if (PowerReadACValueIndex(IntPtr.Zero, ref scheme, ref sub, ref s, out ac) != 0) return null;
      if (PowerReadDCValueIndex(IntPtr.Zero, ref scheme, ref sub, ref s, out dc) != 0) return null;
      return new long[] { ac, dc };
    }

    // [ac, dc] power mode overlays as Windows stores them ("" when a value is missing); null without the key.
    public static string[] Overlays() {
      using (RegistryKey k = Registry.LocalMachine.OpenSubKey(@"SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes")) {
        if (k == null) return null;
        return new string[] {
          Convert.ToString(k.GetValue("ActiveOverlayAcPowerScheme", "")),
          Convert.ToString(k.GetValue("ActiveOverlayDcPowerScheme", ""))
        };
      }
    }

    // True when powrprof exports PowerSetUserConfiguredAC/DCPowerMode (Windows 11 22H2+). Read-only.
    public static bool OverlayApi() {
      IntPtr h = LoadLibraryW(System.IO.Path.Combine(Environment.SystemDirectory, "powrprof.dll"));
      if (h == IntPtr.Zero) return false;
      return GetProcAddress(h, "PowerSetUserConfiguredACPowerMode") != IntPtr.Zero
        && GetProcAddress(h, "PowerSetUserConfiguredDCPowerMode") != IntPtr.Zero;
    }

    public static bool OnBattery() {
      PowerStatus s;
      return GetSystemPowerStatus(out s) && s.AcLine == 0;
    }

    // 0 when Windows took the overlay, else its error code. Only after OverlayApi() returned true.
    public static long SetOverlay(bool dc, string mode) {
      Guid g = new Guid(mode);
      return dc ? PowerSetUserConfiguredDCPowerMode(ref g) : PowerSetUserConfiguredACPowerMode(ref g);
    }
  }
}
'@
}
"##;

/// One read of everything the Power section needs from Windows and the ASUS firmware.
pub const PERF_READ_SCRIPT: &str = r##"
$atk = @(
  [PlayOut.PerfNative]::AtkGet(0x00110019),
  [PlayOut.PerfNative]::AtkGet(0x00120075),
  [PlayOut.PerfNative]::AtkGet(0x001200A3),
  [PlayOut.PerfNative]::AtkGet(0x001200A0)
)
$scheme = [PlayOut.PerfNative]::ActiveScheme()
@{
  atk = $atk
  scheme = $scheme
  max = [PlayOut.PerfNative]::ReadProcessor($scheme, 'bc5038f7-23e0-4960-96da-33abaf5935ec')
  boost = [PlayOut.PerfNative]::ReadProcessor($scheme, 'be337238-0d82-4146-a960-4f3749d470c7')
  overlay = [PlayOut.PerfNative]::Overlays()
}
"##;

pub const OVERLAY_API_SCRIPT: &str = r##"
@{ api = [PlayOut.PerfNative]::OverlayApi(); onBattery = [PlayOut.PerfNative]::OnBattery() }
"##;

pub const CPU_SCRIPT: &str = r##"
Get-CimInstance Win32_Processor -ErrorAction SilentlyContinue | Select-Object -First 1 Name, Caption, Manufacturer
"##;

/// Which power source an overlay is for: plugged in ('ac') or battery ('dc').
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OverlaySource {
    #[serde(rename = "ac")]
    Ac,
    #[serde(rename = "dc")]
    Dc,
}

impl OverlaySource {
    pub fn as_str(&self) -> &'static str {
        match self {
            OverlaySource::Ac => "ac",
            OverlaySource::Dc => "dc",
        }
    }
}

impl fmt::Display for OverlaySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OverlaySource {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "ac" => Ok(OverlaySource::Ac),
            "dc" => Ok(OverlaySource::Dc),
            other => Err(anyhow!("unknown OverlaySource: {other}")),
        }
    }
}

impl PartialEq<&str> for OverlaySource {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// The power mode overlay GUIDs for AC and DC; a side is None when Windows has no (valid) value for it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OverlayValues {
    pub ac: Option<String>,
    pub dc: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeRead {
    /// None on a PC without \\.\ATKACPI.
    pub asus: Option<AsusProbe>,
    /// The active power plan's GUID when read; None when it could not be read.
    pub scheme: Option<String>,
    /// The processor values of `scheme`; None when they could not be read.
    pub cpu: Option<CpuPowerValues>,
    /// None when the overlays could not be read.
    pub overlay: Option<OverlayValues>,
}

/// `typeof v === 'number' && Number.isFinite(v) ? v : -1`.
fn num(v: &Value) -> f64 {
    match v.as_f64() {
        Some(n) if n.is_finite() => n,
        _ => -1.0,
    }
}

/// An array of exactly two numbers.
fn pair(v: Option<&Value>) -> Option<[f64; 2]> {
    let list = v?.as_array()?;
    if list.len() != 2 {
        return None;
    }
    Some([list[0].as_f64()?, list[1].as_f64()?])
}

/// A whole number from 0 to `max`, as the processor values must be (valid_cpu_values).
fn whole(n: f64, max: i64) -> Option<i64> {
    (n.fract() == 0.0 && n >= 0.0 && n <= max as f64).then_some(n as i64)
}

pub fn parse_overlays(v: &Value) -> Option<OverlayValues> {
    let list = v.as_array()?;
    if list.len() != 2 {
        return None;
    }
    Some(OverlayValues {
        ac: normalize_guid(&list[0]),
        dc: normalize_guid(&list[1]),
    })
}

pub fn parse_native_read(raw: &Value) -> NativeRead {
    static NULL: Value = Value::Null;
    let field = |name: &str| raw.as_object().and_then(|o| o.get(name));
    let atk: Vec<f64> = field("atk")
        .and_then(Value::as_array)
        .map(|list| list.iter().map(num).collect())
        .unwrap_or_default();
    let asus = if atk.len() == 4 && atk[0] != -2.0 {
        // The C# answers whole numbers (a long); anything else would be cut to one.
        Some(AsusProbe {
            vivo: atk[0] as i64,
            rog: atk[1] as i64,
            pl1: atk[2] as i64,
            pl2: atk[3] as i64,
        })
    } else {
        None
    };
    let scheme = normalize_guid(field("scheme").unwrap_or(&NULL));
    let max = pair(field("max"));
    let boost = pair(field("boost"));
    // Valid values only (valid_cpu_values): whole numbers 0..100 for the state, 0..6 for boost.
    let cpu = match (&scheme, max, boost) {
        (Some(_), Some(max), Some(boost)) => (|| {
            Some(CpuPowerValues {
                max_ac: whole(max[0], 100)?,
                max_dc: whole(max[1], 100)?,
                boost_ac: whole(boost[0], 6)?,
                boost_dc: whole(boost[1], 6)?,
            })
        })(),
        _ => None,
    };
    NativeRead {
        asus,
        scheme,
        cpu,
        overlay: parse_overlays(field("overlay").unwrap_or(&NULL)),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CpuInfo {
    pub name: String,
    pub id: Option<CpuId>,
}

static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid regex"));
static INTEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)intel").expect("valid regex"));
static AMD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)amd").expect("valid regex"));

pub fn parse_cpu(raw: &Value) -> Option<CpuInfo> {
    // `!raw || typeof raw !== 'object'`: an array is an object too (it then has none of the fields).
    if !raw.is_object() && !raw.is_array() {
        return None;
    }
    let text = |name: &str| raw.get(name).and_then(Value::as_str);
    let name = text("Name")
        .map(|name| WHITESPACE.replace_all(name.trim(), " ").into_owned())
        .unwrap_or_default();
    let mut id = parse_cpu_identifier(Some(text("Caption").unwrap_or("")));
    if let (Some(id), Some(manufacturer)) = (id.as_mut(), text("Manufacturer")) {
        if id.vendor.as_str() == "other" {
            let vendor = if INTEL.is_match(manufacturer) {
                Some("intel")
            } else if AMD.is_match(manufacturer) {
                Some("amd")
            } else {
                None
            };
            if let Some(vendor) = vendor.and_then(|vendor| vendor.parse().ok()) {
                id.vendor = vendor;
            }
        }
    }
    Some(CpuInfo {
        name: if name.is_empty() {
            "Unknown CPU".to_string()
        } else {
            name
        },
        id,
    })
}

/// How this Windows sets the power mode overlay.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OverlayApi {
    /// PowerSetUserConfiguredAC/DCPowerMode exist: each source can be set on its own.
    pub api: bool,
    /// Running on battery now (which overlay `powercfg /overlaysetactive` changes without the API).
    pub on_battery: bool,
}

/// What the rest of the module calls (fakes in tests).
#[async_trait]
pub trait PerfNative: Send + Sync {
    async fn read(&self) -> Result<NativeRead>;
    async fn cpu(&self) -> Result<Option<CpuInfo>>;
    /// DEVS: answers with the firmware's answer (1 = done); fails when the call itself failed.
    async fn atk_set(&self, devid: u32, value: i64) -> Result<i64>;
    /// The active plan's GUID; None when it could not be read.
    async fn active_scheme(&self) -> Result<Option<String>>;
    async fn overlay_api(&self) -> Result<OverlayApi>;
    /// PowerSetUserConfiguredAC/DCPowerMode; only when overlay_api() said `api`. Fails with Windows' error.
    async fn set_overlay(&self, source: OverlaySource, guid: &str) -> Result<()>;
}

pub fn asus_caps_of(read: &NativeRead) -> AsusCaps {
    asus_caps(read.asus.as_ref())
}

/// [`PerfNative`] over a PowerShell worker (what [`create_perf_native`] gives).
pub struct PsPerfNative {
    ps: Arc<dyn PsRunner>,
}

impl PsPerfNative {
    async fn run(&self, script: &str, timeout_ms: u64) -> Result<Value> {
        self.ps
            .run(
                script,
                Some(PsRunOptions {
                    timeout_ms: Some(timeout_ms),
                }),
            )
            .await
    }
}

/// `ps` must have PERF_NATIVE_INIT in its init.
pub fn create_perf_native(ps: Arc<dyn PsRunner>) -> PsPerfNative {
    PsPerfNative { ps }
}

#[async_trait]
impl PerfNative for PsPerfNative {
    async fn read(&self) -> Result<NativeRead> {
        Ok(parse_native_read(
            &self.run(PERF_READ_SCRIPT, 15_000).await?,
        ))
    }

    async fn cpu(&self) -> Result<Option<CpuInfo>> {
        Ok(parse_cpu(&self.run(CPU_SCRIPT, 15_000).await?))
    }

    async fn atk_set(&self, devid: u32, value: i64) -> Result<i64> {
        // `Number.isInteger(devid) && Number.isInteger(value)` is in the types here.
        if !(0..=0xffff).contains(&value) {
            bail!("Invalid ASUS firmware value");
        }
        let r = self
            .run(
                &format!("[PlayOut.PerfNative]::AtkSet({}, {value})", hex(devid)),
                10_000,
            )
            .await?;
        match r.as_f64() {
            Some(n) if n >= 0.0 => Ok(n as i64),
            _ => bail!(t_main(
                "mainPerformance.asus.deviceRefused",
                Some(&translate_vars! { "device" => hex(devid) }),
            )),
        }
    }

    async fn active_scheme(&self) -> Result<Option<String>> {
        Ok(normalize_guid(
            &self
                .run("[PlayOut.PerfNative]::ActiveScheme()", 10_000)
                .await?,
        ))
    }

    async fn overlay_api(&self) -> Result<OverlayApi> {
        let r = self.run(OVERLAY_API_SCRIPT, 10_000).await?;
        let is_true = |name: &str| r.get(name).and_then(Value::as_bool) == Some(true);
        Ok(OverlayApi {
            api: is_true("api"),
            on_battery: is_true("onBattery"),
        })
    }

    async fn set_overlay(&self, source: OverlaySource, guid: &str) -> Result<()> {
        let Some(g) = normalize_guid(guid) else {
            bail!("Invalid power mode");
        };
        let dc = source == OverlaySource::Dc;
        let r = self
            .run(
                &format!(
                    "[PlayOut.PerfNative]::SetOverlay(${}, '{g}')",
                    if dc { "true" } else { "false" }
                ),
                10_000,
            )
            .await?;
        if r.as_f64() != Some(0.0) {
            let key = if dc {
                "mainPerformance.mode.refusedBattery"
            } else {
                "mainPerformance.mode.refusedPluggedIn"
            };
            let vars = match r.as_f64() {
                Some(code) => translate_vars! { "error" => code },
                None => translate_vars! { "error" => "?" },
            };
            bail!(t_main(key, Some(&vars)));
        }
        Ok(())
    }
}
