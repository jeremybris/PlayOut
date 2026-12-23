use std::sync::LazyLock;

use playout_shared::types::{SystemStatusNetwork, SystemStatusNetworkKind};
use regex::Regex;
use serde_json::Value;

use super::powershell::as_array;
use super::ps_worker::{PsRunOptions, PsRunner};
use crate::util::text::js_trim;

pub type NetworkStatus = SystemStatusNetwork;

pub const OFFLINE: NetworkStatus = NetworkStatus {
    connected: false,
    kind: SystemStatusNetworkKind::None,
    ssid: None,
    signal: None,
};

/// One round trip in the warm worker, language-independent first (docs/research/electron-stack.md section 6.2):
///
/// 1. Connection profiles (Get-NetConnectionProfile): which adapters have a network and how far it reaches.
/// 2. Physical adapters (Get-NetAdapter -Physical, 20 ms warm; the ~2 s cost is cold only): `PhysicalMediaType`
///    is the untranslated NDIS medium, 'Native 802.11' for Wi-Fi, joined to the profiles by InterfaceIndex.
/// 3. WinRT connection profiles (35 ms warm): `IsWlanConnectionProfile`, the connected SSID and signal bars (0-5),
///    none of which depend on the display language. Only profiles with at least local access are returned.
/// 4. The raw `netsh wlan show interfaces` text, whose labels are localized: it is enrichment only (an exact
///    signal percentage, the SSID when WinRT is unavailable) and the last resort for the kind on an English Windows
///    where the modern cmdlets failed.
///
/// Each probe is wrapped so a failure (Windows N, policy, an old PowerShell) degrades to the next one.
const SCRIPT: &str = r#"
$profiles = @(Get-NetConnectionProfile -ErrorAction SilentlyContinue |
  Select-Object Name, InterfaceAlias, InterfaceIndex, IPv4Connectivity, IPv6Connectivity)
$adapters = @()
try {
  $adapters = @(Get-NetAdapter -Physical -ErrorAction Stop |
    Select-Object InterfaceIndex, Name, @{n='PhysicalMediaType';e={ [string]$_.PhysicalMediaType }})
} catch { $adapters = @() }
$winrt = @()
try {
  $null = [Windows.Networking.Connectivity.NetworkInformation,Windows.Networking.Connectivity,ContentType=WindowsRuntime]
  foreach ($cp in [Windows.Networking.Connectivity.NetworkInformation]::GetConnectionProfiles()) {
    $level = [int]$cp.GetNetworkConnectivityLevel()
    if ($level -lt 1) { continue }
    $entry = @{ isWlan = [bool]$cp.IsWlanConnectionProfile; level = $level; adapterId = ''; bars = $null; ssid = '' }
    try { if ($cp.NetworkAdapter) { $entry.adapterId = [string]$cp.NetworkAdapter.NetworkAdapterId } } catch {}
    try { $b = $cp.GetSignalBars(); if ($null -ne $b) { $entry.bars = [int]$b } } catch {}
    if ($cp.IsWlanConnectionProfile) {
      try { $entry.ssid = [string]$cp.WlanConnectionProfileDetails.GetConnectedSsid() } catch {}
    }
    $winrt += $entry
  }
} catch { $winrt = @() }
$wlan = ''
try { $wlan = (& netsh.exe wlan show interfaces 2>&1 | Out-String) } catch { $wlan = '' }
@{ profiles = $profiles; adapters = $adapters; winrt = $winrt; wlan = [string]$wlan }
"#;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WlanInterface {
    pub name: String,
    pub state: String,
    pub ssid: Option<String>,
    /// 0-100
    pub signal: Option<f64>,
}

/// NLM connectivity levels: 0 Disconnected, 1 NoTraffic, 2 Subnet, 3 LocalNetwork, 4 Internet.
const LOCAL_NETWORK: f64 = 3.0;

/// WinRT NetworkConnectivityLevel.LocalAccess; anything at or above it is a connected profile.
const WINRT_LOCAL_ACCESS: f64 = 1.0;

/// NdisPhysicalMedium value for Native802_11 (the numeric form of 'Native 802.11').
const NDIS_NATIVE_802_11: f64 = 9.0;

/// `label : value`; the label is any text without a colon.
static LABEL_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\s\x{FEFF}]*([^\s\x{FEFF}:][^:]*?)[\s\x{FEFF}]*:[\s\x{FEFF}]*([^\r\n\x{2028}\x{2029}]*?)[\s\x{FEFF}]*$")
        .expect("static regex")
});

/// JS `Number.parseInt(value, 10)`: the whole number a text starts with (`"75%"` is 75).
fn parse_int(value: &str) -> Option<f64> {
    let text = value.trim_start();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let number: f64 = digits[..end].parse().ok()?;
    Some(if negative { -number } else { number })
}

/// Parse `netsh wlan show interfaces`. Each interface starts with a `Name` line in English; `SSID` is matched on
/// its own so the `AP BSSID` line is not mistaken for it. The labels are localized, so on a non-English Windows
/// `Name`/`State` may not be recognised: labels may be any text (non-Latin included, treated as unknown keys), and
/// an `SSID` or `Signal` line that arrives before any recognised `Name` opens an implicit block (empty name) so
/// the untranslated values still come through. The result decides nothing on its own; `parse_network` uses it to
/// enrich a Wi-Fi status with an exact signal percentage and, failing WinRT, the SSID.
pub fn parse_wlan_interfaces(text: &str) -> Vec<WlanInterface> {
    let mut out: Vec<WlanInterface> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(m) = LABEL_LINE.captures(line) else {
            continue;
        };
        let key = m[1].to_lowercase();
        let value = &m[2];
        if key == "name" {
            out.push(WlanInterface {
                name: value.to_string(),
                ..Default::default()
            });
            continue;
        }
        if !matches!(key.as_str(), "state" | "ssid" | "signal") {
            continue;
        }
        if out.is_empty() {
            out.push(WlanInterface::default());
        }
        let Some(current) = out.last_mut() else {
            continue;
        };
        match key.as_str() {
            "state" => current.state = value.to_lowercase(),
            "ssid" => {
                if !value.is_empty() {
                    current.ssid = Some(value.to_string());
                }
            }
            _ => {
                if let Some(n) = parse_int(value) {
                    current.signal = Some(n.clamp(0.0, 100.0));
                }
            }
        }
    }
    out
}

fn connectivity(value: Option<&Value>) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .unwrap_or(0.0)
}

fn str_of(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or_default()
}

fn to_list(value: Option<&Value>) -> Vec<&Value> {
    as_array(value)
        .into_iter()
        .filter(|item| item.is_object() || item.is_array())
        .collect()
}

/// JS `a === b` for values of a script's answer (an absent field is `undefined`); objects are never the same one.
fn same(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (Some(x), Some(y)) => x == y && !x.is_object() && !x.is_array(),
        _ => false,
    }
}

fn is_wifi_medium(value: Option<&Value>) -> bool {
    if let Some(Value::Number(n)) = value {
        return n.as_f64() == Some(NDIS_NATIVE_802_11);
    }
    let medium: String = str_of(value).split_whitespace().collect();
    medium.to_lowercase() == "native802.11"
}

fn same_alias(a: &str, b: &str) -> bool {
    let x = js_trim(a).to_lowercase();
    !x.is_empty() && x == js_trim(b).to_lowercase()
}

/// The netsh block that describes `alias`, else the only block that carries an SSID (a one-radio machine).
fn wlan_for<'a>(interfaces: &'a [WlanInterface], alias: &str) -> Option<&'a WlanInterface> {
    if let Some(by_name) = interfaces.iter().find(|w| same_alias(&w.name, alias)) {
        return Some(by_name);
    }
    let mut with_ssid = interfaces
        .iter()
        .filter(|w| w.ssid.is_some() || w.signal.is_some());
    match (with_ssid.next(), with_ssid.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

fn wifi_status(ssid: Option<String>, signal: Option<f64>) -> NetworkStatus {
    NetworkStatus {
        connected: true,
        kind: SystemStatusNetworkKind::Wifi,
        ssid: ssid.filter(|ssid| !ssid.is_empty()),
        signal,
    }
}

/// Decide the kind in order of trust: WinRT says the connected profile is WLAN; the connected profile's adapter
/// is a Native 802.11 medium; the English netsh block for the profile's alias says connected; otherwise any
/// connected profile is wired for our purposes (Ethernet, USB tethering, VPN adapters). netsh supplies the exact
/// signal percentage when it parsed; WinRT's bars (0-5, scaled to 0-100) otherwise.
pub fn parse_network(raw: &Value) -> NetworkStatus {
    let connected_profiles: Vec<&Value> = to_list(raw.get("profiles"))
        .into_iter()
        .filter(|p| {
            connectivity(p.get("IPv4Connectivity")).max(connectivity(p.get("IPv6Connectivity")))
                >= LOCAL_NETWORK
        })
        .collect();
    let connected_winrt: Vec<&Value> = to_list(raw.get("winrt"))
        .into_iter()
        .filter(|p| connectivity(p.get("level")) >= WINRT_LOCAL_ACCESS)
        .collect();
    let wifi_adapters: Vec<&Value> = to_list(raw.get("adapters"))
        .into_iter()
        .filter(|a| is_wifi_medium(a.get("PhysicalMediaType")))
        .collect();
    let wlan_interfaces = parse_wlan_interfaces(str_of(raw.get("wlan")));

    // 1. WinRT: language-independent, carries the SSID and bars itself.
    let winrt_wlan = connected_winrt
        .iter()
        .find(|p| p.get("isWlan") == Some(&Value::Bool(true)));
    if let Some(winrt_wlan) = winrt_wlan {
        let on_adapter =
            |p: &Value, a: &Value| same(p.get("InterfaceIndex"), a.get("InterfaceIndex"));
        let adapter = wifi_adapters
            .iter()
            .find(|a| connected_profiles.iter().any(|p| on_adapter(p, a)));
        let alias = adapter.and_then(|a| {
            connected_profiles
                .iter()
                .find(|p| on_adapter(p, a))
                .and_then(|p| p.get("InterfaceAlias"))
                .filter(|alias| !alias.is_null())
                .or_else(|| a.get("Name"))
        });
        let netsh = wlan_for(&wlan_interfaces, str_of(alias));
        let bars = winrt_wlan.get("bars").and_then(Value::as_f64);
        let signal = netsh
            .and_then(|w| w.signal)
            .or_else(|| bars.map(|bars| (bars * 20.0).clamp(0.0, 100.0)));
        let ssid = match str_of(winrt_wlan.get("ssid")) {
            "" => netsh.and_then(|w| w.ssid.clone()),
            ssid => Some(ssid.to_string()),
        };
        return wifi_status(ssid, signal);
    }

    // 2. Adapter medium: the connected profile sits on a Native 802.11 adapter.
    let wifi_profile = connected_profiles.iter().find(|p| {
        wifi_adapters.iter().any(|a| {
            let index = a.get("InterfaceIndex");
            (index.is_some_and(Value::is_number) && same(index, p.get("InterfaceIndex")))
                || same_alias(str_of(a.get("Name")), str_of(p.get("InterfaceAlias")))
        })
    });
    if let Some(wifi_profile) = wifi_profile {
        let netsh = wlan_for(&wlan_interfaces, str_of(wifi_profile.get("InterfaceAlias")));
        return wifi_status(
            netsh.and_then(|w| w.ssid.clone()),
            netsh.and_then(|w| w.signal),
        );
    }

    // 3. English netsh: a connected radio whose name is a connected profile's alias (or the only evidence at all).
    let connected_wlan: Vec<&WlanInterface> = wlan_interfaces
        .iter()
        .filter(|w| w.state == "connected")
        .collect();
    let on_a_profile = connected_profiles.iter().find_map(|p| {
        connected_wlan
            .iter()
            .find(|w| same_alias(&w.name, str_of(p.get("InterfaceAlias"))))
    });
    let no_profile = connected_profiles.is_empty() && connected_winrt.is_empty();
    let netsh = match on_a_profile {
        None if no_profile => connected_wlan.first(),
        found => found,
    };
    if let Some(netsh) = netsh {
        return wifi_status(netsh.ssid.clone(), netsh.signal);
    }

    if no_profile {
        return OFFLINE;
    }
    NetworkStatus {
        connected: true,
        kind: SystemStatusNetworkKind::Ethernet,
        ssid: None,
        signal: None,
    }
}

/// `timeout_ms`: default 8 s.
pub async fn read_network(
    ps: &dyn PsRunner,
    timeout_ms: Option<u64>,
) -> anyhow::Result<NetworkStatus> {
    let options = PsRunOptions {
        timeout_ms: Some(timeout_ms.unwrap_or(8_000)),
    };
    Ok(parse_network(&ps.run(SCRIPT, Some(options)).await?))
}
