use playout_shared::types::SystemStatusBluetooth;
use serde_json::Value;

use super::powershell::as_array;
use super::ps_worker::{PsRunOptions, PsRunner};

pub type BluetoothStatus = SystemStatusBluetooth;

pub const NO_BLUETOOTH: BluetoothStatus = BluetoothStatus {
    available: false,
    on: false,
};

/// WinRT Windows.Devices.Radios from PowerShell (docs/research/electron-stack.md section 6.3): ~4 ms warm and it
/// reports the real radio state (on/off/disabled). The AsTask lookup needs System.Runtime.WindowsRuntime loaded
/// first; both are done once in the worker's init script. `$global:` because worker scripts run in a child scope.
pub const RADIO_INIT: &str = r#"
$global:PlayOutRadioAsTask = $null
try {
  Add-Type -AssemblyName System.Runtime.WindowsRuntime -ErrorAction Stop
  $null = [Windows.Devices.Radios.Radio,Windows.System.Devices,ContentType=WindowsRuntime]
  $global:PlayOutRadioAsTask = ([System.WindowsRuntimeSystemExtensions].GetMethods() |
    Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' }
  )[0].MakeGenericMethod([System.Collections.Generic.IReadOnlyList[Windows.Devices.Radios.Radio]])
} catch {
  $global:PlayOutRadioAsTask = $null
}
"#;

/// Radios first; when WinRT is unavailable (Windows N editions, locked-down policies) fall back to Plug and Play
/// presence, which only tells whether a Bluetooth adapter exists and reports no error.
const SCRIPT: &str = r#"
$radios = $null
if ($null -ne $global:PlayOutRadioAsTask) {
  try {
    $t = $global:PlayOutRadioAsTask.Invoke($null, @([Windows.Devices.Radios.Radio]::GetRadiosAsync()))
    if ($t.Wait(5000)) { $radios = @($t.Result | Select-Object Name, Kind, State) }
  } catch { $radios = $null }
}
if ($null -ne $radios) {
  @{ source = 'radios'; radios = $radios }
} else {
  $devices = @(Get-PnpDevice -Class Bluetooth -PresentOnly -ErrorAction SilentlyContinue |
    Where-Object { $_.FriendlyName -match 'Bluetooth' -and $_.FriendlyName -notmatch 'Enumerator|RFCOMM|Service|Profile' } |
    Select-Object FriendlyName, Status)
  @{ source = 'pnp'; devices = $devices }
}
"#;

/// WinRT RadioKind / RadioState values.
const KIND_BLUETOOTH: f64 = 3.0;
const STATE_ON: f64 = 1.0;

fn is_number(value: Option<&Value>, number: f64) -> bool {
    value.and_then(Value::as_f64) == Some(number)
}

pub fn parse_bluetooth(raw: &Value) -> BluetoothStatus {
    match raw.get("source").and_then(Value::as_str) {
        Some("radios") => {
            let bt: Vec<&Value> = as_array(raw.get("radios"))
                .into_iter()
                .filter(|r| is_number(r.get("Kind"), KIND_BLUETOOTH))
                .collect();
            if bt.is_empty() {
                return NO_BLUETOOTH;
            }
            BluetoothStatus {
                available: true,
                on: bt.iter().any(|r| is_number(r.get("State"), STATE_ON)),
            }
        }
        Some("pnp") => {
            let devices: Vec<&Value> = as_array(raw.get("devices"))
                .into_iter()
                .filter(|d| d.is_object() || d.is_array())
                .collect();
            if devices.is_empty() {
                return NO_BLUETOOTH;
            }
            BluetoothStatus {
                available: true,
                on: devices
                    .iter()
                    .any(|d| d.get("Status").and_then(Value::as_str) == Some("OK")),
            }
        }
        _ => NO_BLUETOOTH,
    }
}

/// `timeout_ms`: default 8 s.
pub async fn read_bluetooth(
    ps: &dyn PsRunner,
    timeout_ms: Option<u64>,
) -> anyhow::Result<BluetoothStatus> {
    let options = PsRunOptions {
        timeout_ms: Some(timeout_ms.unwrap_or(8_000)),
    };
    Ok(parse_bluetooth(&ps.run(SCRIPT, Some(options)).await?))
}
