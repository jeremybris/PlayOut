//! Enhanced Sleep/Wake's Windows changes (docs/sleep-wake.md, "Windows changes"), made in one elevated step and undone
//! exactly when the feature is turned off. Ported from Winhanced's wake-source provisioning, standby and hibernate
//! settings, conservatively:
//! - Network adapters and fingerprint readers stop waking the PC (`powercfg -devicedisablewake`). Only devices whose
//!   Plug and Play class is Net or Biometric, and never an Xbox one; keyboards, mice, controllers (the Xbox Wireless
//!   Adapter too), USB hubs, the power button and the lid keep waking it.
//! - Sleep pauses everything: no network in Modern Standby (so mail, sync, updates and apps stop working in the
//!   background), no wake timers (scheduled tasks and updates cannot wake the PC), no Away Mode (an app cannot keep
//!   the PC running with the screen off), and automatic maintenance cannot wake it.
//! - Windows hibernates after 48 hours of sleep (HIBERNATEIDLE on the active plan, AC and DC), only where it was
//!   never or later than that, with hibernation switched on when it is off and the disk has room for it.
//!
//! The ledger records only what PlayOut changed, so turning the feature off never touches anything else.

use std::path::Path;
use std::sync::LazyLock;

use indexmap::IndexSet;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::system::powershell::ps_quote;
use crate::util::text::js_trim;

/// Hibernate after this many seconds of sleep (Winhanced's handheld default, 48 h).
pub const HIBERNATE_AFTER_S: u32 = 172_800;
/// Bumped when the elevated step changes more: a PC where an older step ran gets the new changes once.
pub const APPLY_VERSION: u32 = 2;

const SUB_NONE: &str = "fea3413e-7e05-4911-9a71-700331f1c294";
const SUB_SLEEP: &str = "238c9fa8-0aad-41ed-83f4-97be242c8f20";
const HIBERNATE_IDLE: &str = "9d7815a6-7ee4-497e-8888-515a05f02364";
const MAINTENANCE_KEY: &str =
    r"HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Schedule\Maintenance";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerRule {
    /// For the log and the docs.
    pub name: &'static str,
    pub sub: &'static str,
    pub setting: &'static str,
    pub target: u32,
    /// PowerShell condition on `$v` (the value found) under which PlayOut changes it.
    pub when: &'static str,
    /// Only while hibernation is on.
    pub needs_hibernation: bool,
}

/// The power plan settings PlayOut changes (active plan, plugged in and on battery).
pub static POWER_RULES: [PowerRule; 4] = [
    // Modern Standby without network ("disconnected standby"): background activity stops while asleep.
    PowerRule {
        name: "network in standby off",
        sub: SUB_NONE,
        setting: "f15576e8-98b7-4186-b944-eafa664402d9",
        target: 0,
        when: "$v -ne 0",
        needs_hibernation: false,
    },
    // Wake timers off: scheduled tasks (updates, maintenance, apps) cannot wake the PC.
    PowerRule {
        name: "wake timers off",
        sub: SUB_SLEEP,
        setting: "bd3b718a-0680-4d9d-8ab2-e1d2b4ac806d",
        target: 0,
        when: "$v -ne 0",
        needs_hibernation: false,
    },
    // Away Mode off: an app cannot keep the PC running behind a dark screen when it is told to sleep.
    PowerRule {
        name: "away mode off",
        sub: SUB_SLEEP,
        setting: "25dfa149-5dd1-4736-b5ab-e8a37b5b8187",
        target: 0,
        when: "$v -ne 0",
        needs_hibernation: false,
    },
    PowerRule {
        name: "hibernate after 48 h",
        sub: SUB_SLEEP,
        setting: HIBERNATE_IDLE,
        target: HIBERNATE_AFTER_S,
        // HIBERNATE_AFTER_S
        when: "$v -eq 0 -or $v -gt 172800",
        needs_hibernation: true,
    },
];

/// One power plan setting PlayOut changed, with the values it found (`None`: that side untouched).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerChange {
    pub scheme: String,
    pub sub: String,
    pub setting: String,
    /// The value PlayOut set (put back only while it is still this).
    pub target: u32,
    // `null` is written, as the original and the apply script do.
    pub ac: Option<u32>,
    pub dc: Option<u32>,
}

/// What the elevated step changed (written by the apply script, read back by PlayOut).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WakeSourceLedger {
    /// Devices whose wake PlayOut disarmed (powercfg names).
    pub devices: Vec<String>,
    /// Power plan settings PlayOut changed.
    pub power: Vec<PowerChange>,
    /// PlayOut switched hibernation on.
    pub hibernation: bool,
    /// The automatic-maintenance WakeUp value PlayOut changed to 0 (`None`, written as `null`: untouched).
    pub maintenance_wake: Option<u32>,
}

pub const EMPTY_LEDGER: WakeSourceLedger = WakeSourceLedger {
    devices: Vec::new(),
    power: Vec::new(),
    hibernation: false,
    maintenance_wake: None,
};

pub fn ledger_is_empty(l: &WakeSourceLedger) -> bool {
    l.devices.is_empty() && l.power.is_empty() && !l.hibernation && l.maintenance_wake.is_none()
}

static GUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .expect("GUID is a valid regex")
});

/// A whole number of 32 bits (`1.0` is one too, as every JavaScript number).
fn num(v: Option<&Value>) -> Option<u32> {
    let v = v?.as_number()?;
    if let Some(n) = v.as_u64() {
        return u32::try_from(n).ok();
    }
    let f = v.as_f64()?;
    (f.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&f)).then_some(f as u32)
}

fn key(c: &PowerChange) -> String {
    format!("{}|{}|{}", c.scheme, c.sub, c.setting).to_lowercase()
}

fn guid(v: Option<&Value>) -> Option<String> {
    v?.as_str().filter(|s| GUID.is_match(s)).map(str::to_string)
}

/// The checks of a power change, whichever ledger it comes from.
fn checked_change(
    scheme: Option<String>,
    sub: Option<String>,
    setting: Option<String>,
    target: Option<u32>,
    ac: Option<u32>,
    dc: Option<u32>,
) -> Option<PowerChange> {
    let (scheme, sub, setting, target) = (scheme?, sub?, setting?, target?);
    if ac.is_none() && dc.is_none() {
        return None;
    }
    Some(PowerChange {
        scheme,
        sub,
        setting,
        target,
        ac,
        dc,
    })
}

fn parse_change(raw: &Value) -> Option<PowerChange> {
    checked_change(
        guid(raw.get("scheme")),
        guid(raw.get("sub")),
        guid(raw.get("setting")),
        num(raw.get("target")),
        num(raw.get("ac")),
        num(raw.get("dc")),
    )
}

/// Validates a ledger read from disk (the file is the user's own; anything odd is dropped).
pub fn parse_ledger(text: &str) -> Option<WakeSourceLedger> {
    let raw: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(text)).ok()?;
    if !raw.is_object() && !raw.is_array() {
        return None;
    }
    let devices = raw
        .get("devices")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .filter(|d| !js_trim(d).is_empty() && d.encode_utf16().count() < 300)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut power: Vec<PowerChange> = Vec::new();
    let mut add = |c: Option<PowerChange>| {
        if let Some(c) = c {
            if !power.iter().any(|p| key(p) == key(&c)) {
                power.push(c);
            }
        }
    };
    match raw.get("power") {
        Some(Value::Array(list)) => list.iter().for_each(|c| add(parse_change(c))),
        // A list of one, which PowerShell may write as the entry alone.
        Some(one) => add(parse_change(one)),
        None => {}
    }
    // 0.1.98's ledger: the hibernate timeout alone.
    if let Some(h) = raw.get("hibernate") {
        add(checked_change(
            guid(h.get("scheme")),
            Some(SUB_SLEEP.to_string()),
            Some(HIBERNATE_IDLE.to_string()),
            Some(HIBERNATE_AFTER_S),
            num(h.get("ac")),
            num(h.get("dc")),
        ));
    }
    Some(WakeSourceLedger {
        devices,
        power,
        hibernation: raw.get("hibernation") == Some(&Value::Bool(true)),
        maintenance_wake: num(raw.get("maintenanceWake")),
    })
}

/// An earlier ledger merged with a new run's: the earlier record holds the original values (a new run only sees what
/// PlayOut set), so it wins for a setting both recorded.
pub fn merge_ledgers(
    prior: &WakeSourceLedger,
    next: Option<&WakeSourceLedger>,
) -> WakeSourceLedger {
    let empty = EMPTY_LEDGER;
    let n = next.unwrap_or(&empty);
    // Per side: a side only the new run changed keeps the value that run found.
    let mut power: Vec<PowerChange> = prior
        .power
        .iter()
        .map(|p| match n.power.iter().find(|x| key(x) == key(p)) {
            Some(c) => PowerChange {
                ac: p.ac.or(c.ac),
                dc: p.dc.or(c.dc),
                ..p.clone()
            },
            None => p.clone(),
        })
        .collect();
    for c in &n.power {
        if !power.iter().any(|p| key(p) == key(c)) {
            power.push(c.clone());
        }
    }
    WakeSourceLedger {
        devices: prior
            .devices
            .iter()
            .chain(&n.devices)
            .cloned()
            .collect::<IndexSet<String>>()
            .into_iter()
            .collect(),
        power,
        hibernation: prior.hibernation || n.hibernation,
        maintenance_wake: prior.maintenance_wake.or(n.maintenance_wake),
    }
}

/// PowerShell: `$vals` = the AC and DC values of one setting (hidden settings included). powercfg's labels are in the
/// Windows language, so the lines ending in a hex value are taken, of which the current AC and DC values are the last
/// two (a range setting's minimum, maximum and step come before them).
fn read_values(scheme: &str, sub: &str, setting: &str) -> String {
    format!(
        r"$vals = @((powercfg /qh {scheme} {sub} {setting}) | ForEach-Object {{ if ($_ -match ':\s*0x([0-9a-fA-F]+)\s*$') {{ [Convert]::ToInt64($Matches[1], 16) }} }}); if ($vals.Count -ge 2) {{ $vals = @($vals[$vals.Count - 2], $vals[$vals.Count - 1]) }}"
    )
}

/// The elevated apply step. Writes the ledger to `ledger_path` (JSON, UTF-8) as it goes, so a step cut short is still
/// undone. Device names come from powercfg itself; nothing is read from a file.
pub fn apply_script(ledger_path: &str) -> String {
    let ledger_line = format!("$ledgerPath = {}", ps_quote(ledger_path));
    let key_line = format!("$mkey = {}", ps_quote(MAINTENANCE_KEY));
    let mut lines: Vec<String> = [
        "$ErrorActionPreference = 'Continue'",
        ledger_line.as_str(),
        "$ledger = [ordered]@{ devices = @(); power = @(); hibernation = $false; maintenanceWake = $null }",
        "function Save { [IO.File]::WriteAllText($ledgerPath, ($ledger | ConvertTo-Json -Depth 5 -Compress), (New-Object Text.UTF8Encoding $false)) }",
        "Save",
        // Wake-armed devices; only network adapters and fingerprint readers are disarmed.
        "$armed = @(powercfg -devicequery wake_armed | Where-Object { $_ -and $_.Trim() })",
        "foreach ($name in $armed) {",
        "  $name = $name.Trim()",
        // An Xbox device (the Xbox Wireless Adapter can be a network device) keeps waking the PC: Wake with the Xbox
        // button.
        "  if ($name -match 'Xbox') { continue }",
        "  $class = $null",
        // powercfg tells same-named devices apart with " (001)", " (002)"; Plug and Play knows them without it.
        r"  $lookup = $name -replace '\s*\(\d{3}\)$', ''",
        "  try { $class = @(Get-PnpDevice -FriendlyName $lookup -ErrorAction Stop | ForEach-Object { $_.Class } | Select-Object -Unique) } catch { }",
        // Only when every device of that name is of that class (one name, one kind of device).
        "  if ($class.Count -eq 1) { $class = $class[0] } else { $class = $null }",
        "  if ($class -ne 'Net' -and $class -ne 'Biometric') { continue }",
        "  powercfg -devicedisablewake $name | Out-Null",
        "  if ($LASTEXITCODE -eq 0) { $ledger.devices += $name; Save }",
        "}",
        // Automatic maintenance may not wake the PC.
        key_line.as_str(),
        "$wake = $null",
        "try { $wake = (Get-ItemProperty -Path $mkey -Name WakeUp -ErrorAction Stop).WakeUp } catch { }",
        "if ($wake -ne $null -and $wake -ne 0) {",
        "  try { Set-ItemProperty -Path $mkey -Name WakeUp -Value 0 -Type DWord -ErrorAction Stop; $ledger.maintenanceWake = [int64]$wake; Save } catch { }",
        "}",
        // Hibernation on, when it is off and the disk has room for the hibernation file (40 % of the memory) and
        // 10 GB.
        r"$powerKey = 'HKLM:\SYSTEM\CurrentControlSet\Control\Power'",
        // Windows uses HibernateEnabledDefault while HibernateEnabled is absent.
        "function HibOn { $p = Get-ItemProperty -Path $powerKey -ErrorAction SilentlyContinue; if ($p -and $p.PSObject.Properties['HibernateEnabled']) { return ($p.HibernateEnabled -eq 1) }; return [bool]($p -and $p.HibernateEnabledDefault -eq 1) }",
        "if (-not (HibOn)) {",
        "  try {",
        "    $ram = [int64](Get-CimInstance Win32_ComputerSystem -ErrorAction Stop).TotalPhysicalMemory",
        "    $free = [int64](New-Object IO.DriveInfo ($env:SystemDrive)).AvailableFreeSpace",
        "    if ($ram -gt 0 -and $free -gt ($ram * 0.4 + 10GB)) {",
        "      powercfg /hibernate on | Out-Null",
        "      if (HibOn) { $ledger.hibernation = $true; Save }",
        "    }",
        "  } catch { }",
        "}",
        "$scheme = ([regex]'[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}').Match((powercfg /getactivescheme) -join ' ').Value",
        "if ($scheme) {",
        "  $changed = $false",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    for r in &POWER_RULES {
        let PowerRule {
            name,
            sub,
            setting,
            target,
            when,
            needs_hibernation,
        } = *r;
        let condition = if needs_hibernation { "HibOn" } else { "$true" };
        lines.extend([
            format!("  # {name}"),
            // A bare { } would only be a script block value; `if` runs it in this scope.
            format!("  if ({condition}) {{"),
            format!("    {}", read_values("$scheme", sub, setting)),
            "    if ($vals.Count -eq 2) {".to_string(),
            format!("      $c = [ordered]@{{ scheme = $scheme; sub = '{sub}'; setting = '{setting}'; target = {target}; ac = $null; dc = $null }}"),
            format!("      $v = $vals[0]; if ({when}) {{ powercfg /setacvalueindex $scheme {sub} {setting} {target}; if ($LASTEXITCODE -eq 0) {{ $c.ac = [int64]$v }} }}"),
            format!("      $v = $vals[1]; if ({when}) {{ powercfg /setdcvalueindex $scheme {sub} {setting} {target}; if ($LASTEXITCODE -eq 0) {{ $c.dc = [int64]$v }} }}"),
            "      if ($c.ac -ne $null -or $c.dc -ne $null) { $ledger.power += ,$c; $changed = $true; Save }".to_string(),
            "    }".to_string(),
            "  }".to_string(),
        ]);
    }
    lines.extend(
        [
            "  if ($changed) { powercfg /setactive $scheme | Out-Null }",
            "}",
            // Without a written record nothing could be undone: a failure, tried again.
            "try { Save } catch { exit 3 }",
            "exit 0",
        ]
        .map(str::to_string),
    );
    lines.join("\n")
}

/// The elevated revert step: wake back on for the devices PlayOut disarmed, and each setting back where it was, but
/// only while it is still PlayOut's value (one the user changed since stays). Built from the ledger PlayOut read, so
/// the elevated script never reads a file a user process could change.
pub fn revert_script(ledger: &WakeSourceLedger) -> String {
    let mut lines: Vec<String> = vec![
        "$ErrorActionPreference = 'Continue'".to_string(),
        "$failed = 0".to_string(),
    ];
    if !ledger.power.is_empty() {
        lines.push(r#"$plans = (powercfg /list) -join " ""#.to_string());
    }
    if !ledger.devices.is_empty() {
        // A device that is gone (unplugged, removed) has nothing to put back, and is no failure.
        lines.push("$present = @(powercfg -devicequery wake_programmable | Where-Object { $_ } | ForEach-Object { $_.Trim() })".to_string());
        // An unreadable list is a failure (tried again), never "every device is gone".
        lines.push(
            "if ($LASTEXITCODE -ne 0 -or $present.Count -eq 0) { $failed++; $present = @() }"
                .to_string(),
        );
    }
    for name in &ledger.devices {
        let name = ps_quote(name);
        lines.push(format!(
            "if ($present -contains {name}) {{ powercfg -deviceenablewake {name} | Out-Null; if ($LASTEXITCODE -ne 0) {{ $failed++ }} }}"
        ));
    }
    let mut schemes: IndexSet<&str> = IndexSet::new();
    for c in &ledger.power {
        // Every value is validated (GUIDs, integers) by parse_ledger; quoted all the same.
        let scheme = ps_quote(&c.scheme);
        let sub = ps_quote(&c.sub);
        let setting = ps_quote(&c.setting);
        let target = c.target;
        schemes.insert(&c.scheme);
        // `if` keeps $failed in this scope (a & { } block would count in a copy).
        lines.push("if ($true) {".to_string());
        lines.push(format!("  {}", read_values(&scheme, &sub, &setting)));
        lines.push("  if ($vals.Count -eq 2) {".to_string());
        if let Some(ac) = c.ac {
            lines.push(format!("    if ($vals[0] -eq {target}) {{ powercfg /setacvalueindex {scheme} {sub} {setting} {ac}; if ($LASTEXITCODE -ne 0) {{ $failed++ }} }}"));
        }
        if let Some(dc) = c.dc {
            lines.push(format!("    if ($vals[1] -eq {target}) {{ powercfg /setdcvalueindex {scheme} {sub} {setting} {dc}; if ($LASTEXITCODE -ne 0) {{ $failed++ }} }}"));
        }
        // Unreadable on a plan that still exists: a failure (tried again); a plan deleted since has nothing to put
        // back.
        lines.push(format!(
            "  }} elseif ($plans -match {scheme}) {{ $failed++ }}"
        ));
        lines.push("}".to_string());
    }
    if !schemes.is_empty() {
        let list = schemes
            .iter()
            .map(|s| ps_quote(s))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push("$active = ([regex]'[0-9a-fA-F-]{36}').Match((powercfg /getactivescheme) -join ' ').Value".to_string());
        lines.push(format!(
            "if (@({list}) -contains $active) {{ powercfg /setactive $active | Out-Null }}"
        ));
    }
    if let Some(wake) = ledger.maintenance_wake {
        lines.push(format!("$mkey = {}", ps_quote(MAINTENANCE_KEY)));
        // Put back only while it is still PlayOut's 0 (absent or changed since: left alone).
        lines.push("$m = Get-ItemProperty -Path $mkey -ErrorAction SilentlyContinue".to_string());
        lines.push(format!("if ($m -and $m.PSObject.Properties['WakeUp'] -and $m.WakeUp -eq 0) {{ try {{ Set-ItemProperty -Path $mkey -Name WakeUp -Value {wake} -Type DWord -ErrorAction Stop }} catch {{ $failed++ }} }}"));
    }
    if ledger.hibernation {
        // Only while still on (the user may have switched it off since).
        lines.push(r"$p = Get-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\Power' -ErrorAction SilentlyContinue".to_string());
        lines.push("if ($p -and $p.HibernateEnabled -eq 1) { powercfg /hibernate off | Out-Null; if ($LASTEXITCODE -ne 0) { $failed++ } }".to_string());
    }
    lines.push("exit $(if ($failed -gt 0) { 2 } else { 0 })".to_string());
    lines.join("\n")
}

/// The ledger at `path`; `None` when there is none or it cannot be read.
pub async fn read_ledger(path: &Path) -> Option<WakeSourceLedger> {
    let bytes = tokio::fs::read(path).await.ok()?;
    parse_ledger(&String::from_utf8_lossy(&bytes))
}

/// `fs.rm(path, { force: true })`: a file that is not there is no error.
pub(super) async fn remove_file(path: &Path) -> anyhow::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(err) if !crate::util::fs::is_missing(&err) => Err(err.into()),
        _ => Ok(()),
    }
}

/// Writes the ledger, or removes the file (`None`).
pub async fn write_ledger(path: &Path, ledger: Option<&WakeSourceLedger>) -> anyhow::Result<()> {
    let Some(ledger) = ledger else {
        return remove_file(path).await;
    };
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    tokio::fs::write(path, serde_json::to_string(ledger)?).await?;
    Ok(())
}
