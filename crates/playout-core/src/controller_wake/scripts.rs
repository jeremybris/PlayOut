//! Wake with the Xbox button's Windows commands (ported from SoCal IT's Windows11-Xbox-Controller-Wake, MIT,
//! ConsoleStylePCWizard 1.1.0 "Controller wake"): every device Windows can let wake the PC whose name says Xbox (the
//! Xbox Wireless Adapter, a wired Xbox controller) is allowed to (`powercfg -deviceenablewake`). Unlike the wizard,
//! which allows them all and later disallows every armed Xbox device, PlayOut records the devices it allowed and
//! turns only those back off, so a device the user allowed in Device Manager stays allowed.
//!
//! The wizard's other changes (classic S3 sleep, Modern Standby off, timeouts, automatic sign-in) are not ported:
//! they are whole-PC changes the wake does not need where the PC's sleep already lets USB devices wake it.

use std::sync::LazyLock;

use indexmap::IndexSet;
use regex::Regex;
use serde_json::Value;

use crate::controller_wake::service::WakeProbe;
use crate::system::powershell::{ps_quote, run_powershell_json, RunPowerShellJsonOptions};

/// The pattern of [`XBOX_ADAPTER_IDS`] without its flags (JS `XBOX_ADAPTER_IDS.source`), as the scripts embed it.
pub const XBOX_ADAPTER_IDS_SOURCE: &str = "VID_045E&PID_(02FE|0B05|02E6|02F9|091E)";

/// Official Xbox Wireless Adapters (the wizard's VID/PID table): models 1790 and 1713, and later revisions.
pub static XBOX_ADAPTER_IDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("(?i){XBOX_ADAPTER_IDS_SOURCE}"))
        .expect("XBOX_ADAPTER_IDS is a valid regex")
});

/// The pattern of [`XBOX_NAME`] without its flags (JS `XBOX_NAME.source`), as the scripts embed it.
pub const XBOX_NAME_SOURCE: &str = "xbox";

/// A device of the wake lists that is an Xbox one (the wizard's name check).
pub static XBOX_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("(?i){XBOX_NAME_SOURCE}")).expect("XBOX_NAME is a valid regex")
});

/// JS `String.prototype.trim`: Unicode white space and the byte order mark (which Rust's `trim` keeps), but not
/// U+0085 (which Rust's `trim` takes).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}')
}

/// A powercfg device list: one name per line ("NONE" when empty, in English Windows).
pub fn parse_device_list(text: &str) -> Vec<String> {
    text.split('\n')
        // JS split(/\r?\n/): the carriage return before a line feed belongs to the separator.
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .map(js_trim)
        .filter(|line| !line.is_empty() && line.to_uppercase() != "NONE")
        .map(str::to_string)
        .collect()
}

/// The Xbox devices of a list, each once.
pub fn xbox_devices<S: AsRef<str>>(names: &[S]) -> Vec<String> {
    names
        .iter()
        .map(AsRef::as_ref)
        .filter(|n| XBOX_NAME.is_match(n))
        .map(str::to_string)
        .collect::<IndexSet<String>>()
        .into_iter()
        .collect()
}

/// Read without elevation: the Xbox devices that can wake the PC, those that do, and whether an Xbox Wireless
/// Adapter is plugged in. Its last expression is one object for run_powershell_json.
pub static PROBE_SCRIPT: LazyLock<String> = LazyLock::new(|| {
    [
        "$ErrorActionPreference = 'SilentlyContinue'".to_string(),
        "$capable = @(powercfg -devicequery wake_from_any | ForEach-Object { $_.Trim() } | Where-Object { $_ })".to_string(),
        "$armed = @(powercfg -devicequery wake_armed | ForEach-Object { $_.Trim() } | Where-Object { $_ })".to_string(),
        "$programmable = @(powercfg -devicequery wake_programmable | ForEach-Object { $_.Trim() } | Where-Object { $_ })".to_string(),
        "$adapter = $false".to_string(),
        format!("try {{ $adapter = [bool](Get-PnpDevice -PresentOnly -ErrorAction Stop | Where-Object {{ $_.InstanceId -match '{XBOX_ADAPTER_IDS_SOURCE}' }} | Select-Object -First 1) }} catch {{ }}"),
        "[pscustomobject]@{ capable = $capable; armed = $armed; programmable = $programmable; adapter = $adapter }".to_string(),
    ]
    .join("\n")
});

/// The elevated step that allows `targets` (Xbox devices whose wake setting can be changed and that are not allowed
/// yet, from the probe) to wake the PC. Writes the ledger (the devices PlayOut allowed, `prior` ones included) to
/// `ledger_path` as it goes, so a step cut short is still undone. The names are passed in, so the elevated script
/// never reads a file a user process could change; each is checked against powercfg's own lists again.
pub fn apply_script<P: AsRef<str>, T: AsRef<str>>(
    ledger_path: &str,
    prior: &[P],
    targets: &[T],
) -> String {
    let mut lines: Vec<String> = vec![
        "$ErrorActionPreference = 'Continue'".to_string(),
        format!("$ledgerPath = {}", ps_quote(ledger_path)),
        "$devices = New-Object System.Collections.ArrayList".to_string(),
    ];
    lines.extend(
        prior
            .iter()
            .map(|name| format!("[void]$devices.Add({})", ps_quote(name.as_ref()))),
    );
    lines.push("function Save { [IO.File]::WriteAllText($ledgerPath, ((@{ devices = @($devices) }) | ConvertTo-Json -Compress), (New-Object Text.UTF8Encoding $false)) }".to_string());
    lines.push("Save".to_string());
    lines.push("$armed = @(powercfg -devicequery wake_armed | ForEach-Object { $_.Trim() } | Where-Object { $_ })".to_string());
    // -deviceenablewake changes only devices whose wake setting can be changed.
    lines.push("$programmable = @(powercfg -devicequery wake_programmable | ForEach-Object { $_.Trim() } | Where-Object { $_ })".to_string());
    lines.push("$failed = 0".to_string());
    lines.push(format!(
        "foreach ($name in @({})) {{",
        targets
            .iter()
            .map(|t| ps_quote(t.as_ref()))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    lines.push(format!(
        "  if ($name -notmatch '{XBOX_NAME_SOURCE}' -or $programmable -notcontains $name) {{ $failed++; continue }}"
    ));
    lines.push("  if ($armed -contains $name) { continue }".to_string());
    lines.push("  powercfg -deviceenablewake $name | Out-Null".to_string());
    lines.push("  if ($LASTEXITCODE -ne 0) { $failed++; continue }".to_string());
    lines.push(
        "  if (-not $devices.Contains($name)) { [void]$devices.Add($name); Save }".to_string(),
    );
    lines.push("}".to_string());
    // Without a written record nothing could be undone: a failure.
    lines.push("try { Save } catch { exit 3 }".to_string());
    lines.push("if ($failed -gt 0) { exit 5 }".to_string());
    lines.push("exit 0".to_string());
    lines.join("\n")
}

/// The elevated step that turns wake back off for the devices PlayOut allowed (`devices`, from its ledger), those
/// still allowed (a device the user turned off since, or that is gone, needs nothing).
pub fn revert_script<S: AsRef<str>>(devices: &[S]) -> String {
    let mut lines: Vec<String> = vec![
        "$ErrorActionPreference = 'Continue'".to_string(),
        "$armed = @(powercfg -devicequery wake_armed | ForEach-Object { $_.Trim() } | Where-Object { $_ })".to_string(),
        // An unreadable list is a failure (tried again), never "nothing is armed".
        "if ($LASTEXITCODE -ne 0) { exit 4 }".to_string(),
        "$failed = 0".to_string(),
    ];
    lines.extend(devices.iter().map(|name| {
        let quoted = ps_quote(name.as_ref());
        format!(
            "if ($armed -contains {quoted}) {{ powercfg -devicedisablewake {quoted} | Out-Null; if ($LASTEXITCODE -ne 0) {{ $failed++ }} }}"
        )
    }));
    lines.push("if ($failed -gt 0) { exit 5 }".to_string());
    lines.push("exit 0".to_string());
    lines.join("\n")
}

/// JS truthiness of a JSON value.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// A ledger read back from disk (the user's own file: anything odd is dropped).
pub fn parse_ledger(text: &str) -> Option<Vec<String>> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let raw: Value = serde_json::from_str(text).ok()?;
    // `raw?.devices`: nothing for anything that is not an object holding it.
    let devices = raw.as_object().and_then(|o| o.get("devices"));
    let list: Vec<&Value> = match devices {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(other) if js_truthy(other) => vec![other],
        _ => Vec::new(),
    };
    Some(
        list.into_iter()
            .filter_map(Value::as_str)
            // `d.length` counts UTF-16 units.
            .filter(|d| !js_trim(d).is_empty() && d.encode_utf16().count() < 300)
            .map(str::to_string)
            .collect::<IndexSet<String>>()
            .into_iter()
            .collect(),
    )
}

/// One list of the probe's answer: PowerShell 5.1 unrolls a one-element array to its element (TS `asArray`), and
/// anything that is not text is dropped.
fn device_list(value: Option<&Value>) -> Vec<String> {
    let items: Vec<&Value> = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().collect(),
        Some(other) => vec![other],
    };
    parse_device_list(
        &items
            .into_iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Reads the wake lists without elevation (PROBE_SCRIPT); None when PowerShell could not.
pub async fn read_wake_devices() -> Option<WakeProbe> {
    let raw: Value = run_powershell_json(
        &PROBE_SCRIPT,
        RunPowerShellJsonOptions {
            timeout_ms: Some(30_000),
            ..Default::default()
        },
    )
    .await?;
    // `if (!raw) return null`: an answer that is no value at all.
    if !js_truthy(&raw) {
        return None;
    }
    Some(WakeProbe {
        capable: device_list(raw.get("capable")),
        armed: device_list(raw.get("armed")),
        programmable: device_list(raw.get("programmable")),
        adapter: raw.get("adapter") == Some(&Value::Bool(true)),
    })
}
