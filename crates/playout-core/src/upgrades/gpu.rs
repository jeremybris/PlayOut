//! The graphics card games run on, for the Upgrade menu (docs/research/upgrades/gpu-anticheat.md, part A): Windows'
//! video controllers (Win32_VideoController) plus the DirectX adapter cache's dedicated memory, read by one PowerShell
//! script; the vendor from the PCI id, the NVIDIA RTX series from the name, NVIDIA's driver version from the Windows
//! one. The dedicated card wins over the processor's built-in graphics.
//!
//! Port of `src/main/upgrades/gpu.ts`.

use std::ops::Deref;
use std::sync::LazyLock;

use playout_shared::upgrades::{GpuInfo, GpuInfoVendor};
use regex::Regex;
use serde_json::{Map, Value};

use crate::util::text::js_trim;

/// PowerShell printing the computer's video controllers as a JSON array (one object per adapter, even when there is
/// one): Win32_VideoController's name, PCI id, driver version, display state and error code, with the adapter's
/// dedicated memory from the DirectX adapter cache (HKLM\SOFTWARE\Microsoft\DirectX, matched by PCI vendor and device
/// id; as a string, it can be large) and its PCI location ("PCI bus 0, device 2, function 0").
/// [`parse_video_controllers`] reads it. Read-only; nothing is changed.
pub const VIDEO_CONTROLLER_SCRIPT: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
$dx = @(Get-ChildItem 'HKLM:\SOFTWARE\Microsoft\DirectX' | ForEach-Object {
  $p = Get-ItemProperty -LiteralPath $_.PSPath
  if ($null -ne $p.VendorId -and $null -ne $p.DeviceId -and $null -ne $p.DedicatedVideoMemory) {
    [pscustomobject]@{ Ven = [uint32]$p.VendorId; Dev = [uint32]$p.DeviceId; Mem = [uint64]$p.DedicatedVideoMemory }
  }
})
$out = @(Get-CimInstance Win32_VideoController | ForEach-Object {
  $x = $_
  $mem = $null
  if ($x.PNPDeviceID -match 'VEN_([0-9A-Fa-f]{4})&DEV_([0-9A-Fa-f]{4})') {
    $ven = [Convert]::ToUInt32($Matches[1], 16)
    $dev = [Convert]::ToUInt32($Matches[2], 16)
    $hit = $dx | Where-Object { $_.Ven -eq $ven -and $_.Dev -eq $dev } | Sort-Object Mem -Descending | Select-Object -First 1
    if ($hit) { $mem = $hit.Mem.ToString() }
  }
  $loc = $null
  try { $loc = [string](Get-PnpDeviceProperty -InstanceId $x.PNPDeviceID -KeyName DEVPKEY_Device_LocationInfo -ErrorAction Stop).Data } catch {}
  [pscustomobject]@{
    Name = [string]$x.Name
    PNPDeviceID = [string]$x.PNPDeviceID
    DriverVersion = [string]$x.DriverVersion
    AdapterCompatibility = [string]$x.AdapterCompatibility
    CurrentHorizontalResolution = $x.CurrentHorizontalResolution
    ConfigManagerErrorCode = $x.ConfigManagerErrorCode
    DedicatedVideoMemory = $mem
    LocationInfo = $loc
  }
})
ConvertTo-Json -InputObject $out -Compress"#;

/// What primary_gpu weighs beside GpuInfo (kept apart so GpuInfo stays as the menu shows it).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GpuHints {
    /// Dedicated video memory in bytes from the DirectX adapter cache, if known.
    dedicated: Option<f64>,
    /// The adapter drives a display now.
    display: bool,
    /// "PCI bus 0, device 2": the usual slot of Intel's built-in graphics.
    igpu_slot: bool,
}

/// An adapter [`parse_video_controllers`] read: its GpuInfo (which it derefs to) with the ranking hints beside it.
///
/// PORT-NOTE: the TypeScript returned plain GpuInfo objects and kept their hints in a WeakMap keyed by the object, so
/// a copy silently lost them. Rust values have no identity: the hints travel with the adapter instead, and are left
/// behind only where a plain GpuInfo is taken out of it.
#[derive(Debug, Clone, PartialEq)]
pub struct DetectedGpu {
    pub info: GpuInfo,
    hints: GpuHints,
}

impl Deref for DetectedGpu {
    type Target = GpuInfo;

    fn deref(&self) -> &GpuInfo {
        &self.info
    }
}

impl From<DetectedGpu> for GpuInfo {
    fn from(gpu: DetectedGpu) -> Self {
        gpu.info
    }
}

/// What [`primary_gpu`] ranks: adapters from [`parse_video_controllers`], or a plain GpuInfo (no hints).
pub trait RankedGpu {
    fn info(&self) -> &GpuInfo;
    fn hints(&self) -> Option<&GpuHints>;
}

impl RankedGpu for DetectedGpu {
    fn info(&self) -> &GpuInfo {
        &self.info
    }

    fn hints(&self) -> Option<&GpuHints> {
        Some(&self.hints)
    }
}

impl RankedGpu for GpuInfo {
    fn info(&self) -> &GpuInfo {
        self
    }

    fn hints(&self) -> Option<&GpuHints> {
        None
    }
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

fn vendor_of_id(ven: &str) -> Option<GpuInfoVendor> {
    match ven {
        "10DE" => Some(GpuInfoVendor::Nvidia),
        "1002" | "1022" => Some(GpuInfoVendor::Amd),
        "8086" => Some(GpuInfoVendor::Intel),
        _ => None,
    }
}

/// Microsoft Basic Render / Display and virtual display drivers: never the card games run on.
const MICROSOFT_VENDOR: &str = "1414";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

// Adapter names are plain text from Windows; `\b` is JavaScript's (ASCII words), as in `(?-u:\b)`.
static PCI_DEVICE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^PCI\\"));
static VENDOR_ID: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)VEN_([0-9A-F]{4})"));
static IGPU_SLOT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?-u:\b)PCI bus 0, device 2(?-u:\b)"));

/// Reads VIDEO_CONTROLLER_SCRIPT's output (or a plain `Get-CimInstance Win32_VideoController | ConvertTo-Json`; one
/// object or an array; also a JSON string of that JSON, as a PowerShell runner that converts output to JSON returns it)
/// into the computer's real graphics adapters. Skipped: adapters not on PCI, Microsoft's basic and virtual display
/// drivers, disabled or failed devices. Unreadable input gives an empty list.
pub fn parse_video_controllers(json: &str) -> Vec<DetectedGpu> {
    let data = match serde_json::from_str::<Value>(json) {
        Ok(Value::String(inner)) => serde_json::from_str::<Value>(&inner),
        other => other,
    };
    let rows = match data {
        Ok(Value::Array(rows)) => rows,
        Ok(row @ Value::Object(_)) => vec![row],
        _ => return Vec::new(),
    };
    rows.iter()
        .filter_map(Value::as_object)
        .filter_map(read_controller)
        .collect()
}

/// One row of the script's output; None for an adapter games never run on.
fn read_controller(r: &Map<String, Value>) -> Option<DetectedGpu> {
    let pnp = str_of(r.get("PNPDeviceID"));
    if !PCI_DEVICE.is_match(&pnp) {
        return None;
    }
    let ven = VENDOR_ID
        .captures(&pnp)
        .map(|m| m[1].to_uppercase())
        .unwrap_or_default();
    if ven == MICROSOFT_VENDOR {
        return None;
    }
    // A missing or null code is a working adapter.
    if r.get("ConfigManagerErrorCode")
        .is_some_and(|err| js_number(err) != 0.0)
    {
        return None;
    }
    let raw_name = str_of(r.get("Name"));
    let name = js_trim(&raw_name).to_string();
    let vendor = vendor_of_id(&ven)
        .unwrap_or_else(|| vendor_from_name(&name, &str_of(r.get("AdapterCompatibility"))));
    let raw_version = str_of(r.get("DriverVersion"));
    let raw_driver = Some(js_trim(&raw_version))
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let driver = if vendor == GpuInfoVendor::Nvidia {
        nvidia_driver_version(&raw_version).or(raw_driver)
    } else {
        raw_driver
    };
    let mem = number_of_text(&str_of(r.get("DedicatedVideoMemory")));
    Some(DetectedGpu {
        hints: GpuHints {
            dedicated: (mem.is_finite() && mem > 0.0).then_some(mem),
            display: r
                .get("CurrentHorizontalResolution")
                .is_some_and(|w| js_number(w) > 0.0),
            igpu_slot: IGPU_SLOT.is_match(&str_of(r.get("LocationInfo"))),
        },
        info: GpuInfo {
            vendor,
            rtx_series: if vendor == GpuInfoVendor::Nvidia {
                rtx_series_of(&name)
            } else {
                None
            },
            name,
            driver,
        },
    })
}

/// The adapter games run on, ranked by how sure it is a dedicated card: NVIDIA, and AMD or Intel cards known by name
/// (Radeon RX / Pro W / VII, Arc A-series and B5x0), first; then AMD or Intel adapters the name rules do not know but
/// with 1 GB or more of dedicated memory; then built-in graphics. Built-in graphics known by name ("AMD Radeon(TM)
/// Graphics", Radeon 780M / 8060S / Vega 8, Intel UHD / Iris / Arc Graphics / 140V / B390, or in Intel's usual
/// built-in slot) never count as dedicated, whatever memory the BIOS gives them. Then more dedicated memory, then
/// NVIDIA, AMD, Intel; the one driving a display only breaks ties (on laptops the built-in graphics drive the screen).
/// None for an empty list.
///
/// Memory, display and slot are only known for the adapters parse_video_controllers returned: pass that list itself.
/// On plain GpuInfo values it ranks by vendor and name alone.
pub fn primary_gpu<T: RankedGpu>(gpus: &[T]) -> Option<&GpuInfo> {
    let mut best: Option<(&GpuInfo, [f64; 4])> = None;
    for gpu in gpus {
        let (info, h) = (gpu.info(), gpu.hints());
        let key = [
            f64::from(dedicated_tier(info, h)),
            h.and_then(|h| h.dedicated).unwrap_or(0.0),
            f64::from(vendor_rank(info.vendor)),
            f64::from(u8::from(h.is_some_and(|h| h.display))),
        ];
        // The first of equally ranked adapters wins (arrays compare part by part, in order).
        if best.as_ref().map_or(true, |(_, best_key)| key > *best_key) {
            best = Some((info, key));
        }
    }
    best.map(|(info, _)| info)
}

/// NVIDIA's driver version ("561.56") from the Windows one ("31.0.15.6156"): the last five digits of the third and
/// fourth parts (the fourth padded to four digits), a dot after the first three. None when it is not a four-part
/// version of digits.
pub fn nvidia_driver_version(windows_version: &str) -> Option<String> {
    let p: Vec<&str> = js_trim(windows_version).split('.').collect();
    if p.len() != 4
        || !p
            .iter()
            .all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let all = format!("{}{:0>4}", p[2], p[3]);
    let digits = &all[all.len().checked_sub(5)?..];
    Some(format!("{}.{}", &digits[..3], &digits[3..]))
}

static BLACKWELL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)Blackwell"));
static RTX_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(?-u:\b)RTX(?-u:\b)"));
static ADA_GENERATION: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)Ada Generation"));
static TITAN_OR_QUADRO_RTX: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?-u:\b)(?:TITAN|Quadro) RTX(?-u:\b)"));
static RTX_A: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(?-u:\b)RTX\s*A[0-9]{3,4}(?-u:\b)"));
static RTX_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?-u:\b)RTX\s*(?:PRO\s*)?([0-9]{2})([0-9]{2})(?-u:\b)"));

/// The GeForce RTX series (20, 30, 40, 50) of an NVIDIA card's name, else None (GTX, MX, newer unknown ones).
pub fn rtx_series_of(name: &str) -> Option<i64> {
    if BLACKWELL.is_match(name) && RTX_WORD.is_match(name) {
        return Some(50);
    }
    if ADA_GENERATION.is_match(name) {
        return Some(40);
    }
    if TITAN_OR_QUADRO_RTX.is_match(name) {
        return Some(20);
    }
    if RTX_A.is_match(name) {
        return Some(30);
    }
    let series: i64 = RTX_NUMBER.captures(name)?[1].parse().ok()?;
    [20, 30, 40, 50].contains(&series).then_some(series)
}

fn vendor_rank(vendor: GpuInfoVendor) -> u8 {
    match vendor {
        GpuInfoVendor::Nvidia => 3,
        GpuInfoVendor::Amd => 2,
        GpuInfoVendor::Intel => 1,
        GpuInfoVendor::Other => 0,
    }
}

static RADEON_GRAPHICS: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^AMD Radeon\s*(\(TM\))?\s*Graphics$"));
static RADEON_BUILT_IN: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)Radeon\s*(\(TM\))?\s*([0-9]{3}M|[0-9]{4}S|Vega)(?-u:\b)"));
static RADEON_RX: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)Radeon.*(?-u:\b)RX\s?([0-9]{3,4}|Vega)"));
static RADEON_PRO: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)Radeon\s*(\(TM\))?\s*(Pro\s*W|VII(?-u:\b))"));
static ARC_CARD: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)Arc\s*(\(TM\))?\s*(Pro\s*)?(A[0-9]{2,3}M?|B5[0-9]0)(?-u:\b)"));
static INTEL_BUILT_IN: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?-u:\b)(UHD|Iris|HD Graphics)(?-u:\b)"));
static ARC_BUILT_IN: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)Arc\s*(\(TM\))?\s*(Graphics|[0-9]{3}V|B3[0-9]0)(?-u:\b)"));

/// 2: a dedicated card by vendor or name; 1: dedicated only by its memory (1 GB or more, a name the rules do not
/// know); 0: built-in graphics. Name rules run before memory, as Ryzen processors report their BIOS frame buffer
/// (often 2 to 16 GB) as dedicated memory.
fn dedicated_tier(gpu: &GpuInfo, h: Option<&GpuHints>) -> u8 {
    match gpu.vendor {
        GpuInfoVendor::Nvidia => return 2,
        GpuInfoVendor::Amd => {
            if RADEON_GRAPHICS.is_match(&gpu.name) || RADEON_BUILT_IN.is_match(&gpu.name) {
                return 0;
            }
            if RADEON_RX.is_match(&gpu.name) || RADEON_PRO.is_match(&gpu.name) {
                return 2;
            }
        }
        GpuInfoVendor::Intel => {
            // Arc A-series and B570 / B580 cards; "Arc(TM) Graphics", 130V / 140V and B370 / B390 are built-in
            // graphics.
            if ARC_CARD.is_match(&gpu.name) {
                return 2;
            }
            if h.is_some_and(|h| h.igpu_slot)
                || INTEL_BUILT_IN.is_match(&gpu.name)
                || ARC_BUILT_IN.is_match(&gpu.name)
            {
                return 0;
            }
        }
        GpuInfoVendor::Other => return 0,
    }
    u8::from(h.and_then(|h| h.dedicated).is_some_and(|mem| mem >= GIB))
}

static NVIDIA_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)NVIDIA"));
static AMD_NAME: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?-u:\b)AMD(?-u:\b)|Advanced Micro Devices|Radeon"));
static INTEL_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)Intel"));

fn vendor_from_name(name: &str, company: &str) -> GpuInfoVendor {
    let s = format!("{name} {company}");
    if NVIDIA_NAME.is_match(&s) {
        GpuInfoVendor::Nvidia
    } else if AMD_NAME.is_match(&s) {
        GpuInfoVendor::Amd
    } else if INTEL_NAME.is_match(&s) {
        GpuInfoVendor::Intel
    } else {
        GpuInfoVendor::Other
    }
}

/// A text or number field as text, anything else as "".
fn str_of(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        // Whole numbers without a fraction, as JavaScript writes them.
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if n.is_f64() => f.to_string(),
            _ => n.to_string(),
        },
        _ => String::new(),
    }
}

/// JS `Number(text || NaN)`: NaN for no text.
fn number_of_text(text: &str) -> f64 {
    if text.is_empty() {
        f64::NAN
    } else {
        js_number_of_str(text)
    }
}

/// JS `Number(string)`: 0 for white space, hexadecimal, octal and binary prefixes read, NaN for anything else.
fn js_number_of_str(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    let radix = match t.get(..2) {
        Some("0x" | "0X") => Some(16),
        Some("0o" | "0O") => Some(8),
        Some("0b" | "0B") => Some(2),
        _ => None,
    };
    if let Some(radix) = radix {
        let digits = &t[2..];
        // from_str_radix would take a sign here; JavaScript does not.
        if digits.starts_with(['+', '-']) {
            return f64::NAN;
        }
        return u64::from_str_radix(digits, radix).map_or(f64::NAN, |n| n as f64);
    }
    // Rust also reads "inf" and "nan"; neither is a size or a code (JavaScript's "Infinity" counts as unknown too).
    t.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .unwrap_or(f64::NAN)
}

/// JS `Number(value)` of a JSON value, a null as 0 (the callers' `?? 0` and null check).
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => js_number_of_str(s),
        // An empty list is '' and a list of one is that value; objects are NaN.
        Value::Array(items) => match items.as_slice() {
            [] => 0.0,
            // Read through its text: 'true' and 'false' are not numbers.
            [Value::Bool(_)] => f64::NAN,
            [one] => js_number(one),
            _ => f64::NAN,
        },
        Value::Object(_) => f64::NAN,
    }
}
