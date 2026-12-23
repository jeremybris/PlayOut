use serde_json::Value;

use super::ps_worker::{PsRunOptions, PsRunner};
use super::volume::clamp_percent;

/// Internal panel brightness through WMI (docs/research/electron-stack.md section 6.5). Only displays with a WMI
/// brightness driver expose these classes; external monitors need DDC/CI, so the result is null for them and the
/// UI hides the slider. Setting the value works as a standard user (no admin needed).
const READ_SCRIPT: &str = r#"
$b = @(Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorBrightness -ErrorAction SilentlyContinue |
  Where-Object { $_.Active -ne $false } | Select-Object -First 1 CurrentBrightness)
if ($b.Count -gt 0) { @{ brightness = [int]$b[0].CurrentBrightness } } else { @{ brightness = $null } }
"#;

pub fn parse_brightness(raw: &Value) -> Option<f64> {
    raw.get("brightness")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map(clamp_percent)
}

/// Current brightness in percent, or `None` when no display supports WMI brightness control. `timeout_ms`: default
/// 5 s.
pub async fn read_brightness(
    ps: &dyn PsRunner,
    timeout_ms: Option<u64>,
) -> anyhow::Result<Option<f64>> {
    let options = PsRunOptions {
        timeout_ms: Some(timeout_ms.unwrap_or(5_000)),
    };
    Ok(parse_brightness(&ps.run(READ_SCRIPT, Some(options)).await?))
}

/// `timeout_ms`: default 8 s.
pub async fn set_brightness(
    ps: &dyn PsRunner,
    percent: f64,
    timeout_ms: Option<u64>,
) -> anyhow::Result<()> {
    let value = clamp_percent(percent);
    let script = format!(
        r#"
$m = @(Get-CimInstance -Namespace root/wmi -ClassName WmiMonitorBrightnessMethods -ErrorAction SilentlyContinue)
if ($m.Count -eq 0) {{ throw 'No display supports brightness control (WmiMonitorBrightnessMethods is absent)' }}
foreach ($i in $m) {{
  Invoke-CimMethod -InputObject $i -MethodName WmiSetBrightness -Arguments @{{ Timeout = [uint32]0; Brightness = [byte]{value} }} | Out-Null
}}
"#
    );
    let options = PsRunOptions {
        timeout_ms: Some(timeout_ms.unwrap_or(8_000)),
    };
    ps.run(&script, Some(options)).await?;
    Ok(())
}
