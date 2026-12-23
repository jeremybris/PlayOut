//! Registry reads through PowerShell (port of `src/main/system/registry.ts`).

use std::fmt;
use std::str::FromStr;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::powershell::{ps_quote, run_power_shell_json, RunPowerShellJsonOptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RegistryHive {
    #[serde(rename = "HKLM")]
    Hklm,
    #[serde(rename = "HKCU")]
    Hkcu,
    #[serde(rename = "HKCR")]
    Hkcr,
    #[serde(rename = "HKU")]
    Hku,
}

impl RegistryHive {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            RegistryHive::Hklm => "HKLM",
            RegistryHive::Hkcu => "HKCU",
            RegistryHive::Hkcr => "HKCR",
            RegistryHive::Hku => "HKU",
        }
    }

    /// Its name in `Microsoft.Win32.RegistryHive`.
    const fn dot_net_name(&self) -> &'static str {
        match self {
            RegistryHive::Hklm => "LocalMachine",
            RegistryHive::Hkcu => "CurrentUser",
            RegistryHive::Hkcr => "ClassesRoot",
            RegistryHive::Hku => "Users",
        }
    }
}

impl fmt::Display for RegistryHive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RegistryHive {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "HKLM" => Ok(RegistryHive::Hklm),
            "HKCU" => Ok(RegistryHive::Hkcu),
            "HKCR" => Ok(RegistryHive::Hkcr),
            "HKU" => Ok(RegistryHive::Hku),
            other => Err(anyhow::anyhow!("unknown RegistryHive: {other}")),
        }
    }
}

/// Which view of the registry a 64-bit Windows shows: the 64-bit one, the 32-bit one (WOW6432Node), or the
/// process's own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RegistryView {
    #[default]
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "x64")]
    X64,
    #[serde(rename = "x86")]
    X86,
}

impl RegistryView {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            RegistryView::Default => "default",
            RegistryView::X64 => "x64",
            RegistryView::X86 => "x86",
        }
    }

    /// Its name in `Microsoft.Win32.RegistryView`.
    const fn dot_net_name(&self) -> &'static str {
        match self {
            RegistryView::Default => "Default",
            RegistryView::X64 => "Registry64",
            RegistryView::X86 => "Registry32",
        }
    }
}

impl fmt::Display for RegistryView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RegistryView {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "default" => Ok(RegistryView::Default),
            "x64" => Ok(RegistryView::X64),
            "x86" => Ok(RegistryView::X86),
            other => Err(anyhow::anyhow!("unknown RegistryView: {other}")),
        }
    }
}

/// A value as PowerShell's JSON gave it; its JSON form is the plain string, number, list or null.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RegistryValue {
    #[default]
    Null,
    /// REG_SZ, REG_EXPAND_SZ (expanded) and REG_BINARY (base64).
    String(String),
    /// REG_DWORD, REG_QWORD.
    Number(serde_json::Number),
    /// REG_MULTI_SZ.
    Strings(Vec<String>),
    /// Anything else PowerShell made of a value: kept, so that one odd value never costs the whole key.
    Other(Value),
}

impl From<&Value> for RegistryValue {
    fn from(value: &Value) -> Self {
        match value {
            Value::Null => RegistryValue::Null,
            Value::String(text) => RegistryValue::String(text.clone()),
            Value::Number(number) => RegistryValue::Number(number.clone()),
            Value::Array(items) => items
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect::<Option<Vec<String>>>()
                .map_or_else(
                    || RegistryValue::Other(value.clone()),
                    RegistryValue::Strings,
                ),
            Value::Bool(_) | Value::Object(_) => RegistryValue::Other(value.clone()),
        }
    }
}

impl RegistryValue {
    /// `Array.isArray(v) ? v.join(separator) : String(v)`; `None` for null.
    pub fn to_text(&self, separator: &str) -> Option<String> {
        match self {
            RegistryValue::Null => None,
            RegistryValue::String(text) => Some(text.clone()),
            RegistryValue::Number(number) => Some(number.to_string()),
            RegistryValue::Strings(items) => Some(items.join(separator)),
            RegistryValue::Other(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|item| RegistryValue::from(item).to_text(",").unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(separator),
            ),
            RegistryValue::Other(Value::Object(_)) => Some("[object Object]".to_string()),
            RegistryValue::Other(other) => Some(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RegistryKey {
    /// Full key name as reported by Windows, e.g. HKEY_LOCAL_MACHINE\SOFTWARE\Valve\Steam.
    pub name: String,
    /// Leaf name of the key.
    pub leaf: String,
    /// Values by name; the default value is stored under '(default)'. REG_BINARY is base64.
    pub values: IndexMap<String, RegistryValue>,
    /// Subkeys, populated to the requested depth (values empty beyond it).
    pub subkeys: Vec<RegistryKey>,
}

const SCRIPT: &str = r#"
function Read-RegKey($k, $depth) {
  $vals = @{}
  foreach ($n in $k.GetValueNames()) {
    $v = $k.GetValue($n)
    if ($v -is [byte[]]) { $v = [Convert]::ToBase64String($v) }
    $name = if ($n -eq '') { '(default)' } else { $n }
    $vals[$name] = $v
  }
  $subs = @()
  foreach ($s in $k.GetSubKeyNames()) {
    if ($depth -gt 0) {
      try {
        $sk = $k.OpenSubKey($s)
        if ($sk) { $subs += (Read-RegKey $sk ($depth - 1)); $sk.Close() }
      } catch {}
    } else {
      $subs += @{ name = ($k.Name + '\' + $s); leaf = $s; values = @{}; subkeys = @() }
    }
  }
  return @{ name = $k.Name; leaf = ($k.Name.Split('\')[-1]); values = $vals; subkeys = $subs }
}
"#;

/// The options of [`read_registry_key`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadRegistryKeyOptions {
    pub view: Option<RegistryView>,
    /// How many levels of subkeys are read with their values (default 1, at most 4).
    pub depth: Option<u32>,
    /// Default 20 s.
    pub timeout_ms: Option<u64>,
}

/// Read a registry key with its values and (optionally) subkeys in one PowerShell call.
/// `view` selects the 32-bit (WOW6432Node) or 64-bit view explicitly; 'default' follows the process (64-bit).
/// Returns `None` when the key does not exist (or PowerShell gave no answer).
pub async fn read_registry_key(
    hive: RegistryHive,
    path: &str,
    options: ReadRegistryKeyOptions,
) -> Option<RegistryKey> {
    let view = options.view.unwrap_or_default().dot_net_name();
    let depth = options.depth.unwrap_or(1).min(4);
    let script = format!(
        r#"{SCRIPT}
$base = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::{}, [Microsoft.Win32.RegistryView]::{view})
$k = $base.OpenSubKey({})
if ($null -eq $k) {{ $null }} else {{ $r = Read-RegKey $k {depth}; $k.Close(); $r }}
"#,
        hive.dot_net_name(),
        ps_quote(path.trim_matches('\\'))
    );
    let raw: Value = run_power_shell_json(
        &script,
        RunPowerShellJsonOptions {
            depth: Some(12),
            timeout_ms: Some(options.timeout_ms.unwrap_or(20_000)),
        },
    )
    .await?;
    if !raw.is_object() && !raw.is_array() {
        return None;
    }
    Some(normalize(&raw))
}

/// PowerShell unrolls a list of one: a single subkey arrives as the object itself.
fn normalize(raw: &Value) -> RegistryKey {
    let text = |name: &str| {
        raw.get(name)
            .and_then(|v| RegistryValue::from(v).to_text(","))
            .unwrap_or_default()
    };
    let subkeys = match raw.get("subkeys") {
        Some(Value::Array(items)) => items.iter().map(normalize).collect(),
        Some(single @ Value::Object(_)) => vec![normalize(single)],
        _ => Vec::new(),
    };
    RegistryKey {
        name: text("name"),
        leaf: text("leaf"),
        values: raw
            .get("values")
            .and_then(Value::as_object)
            .map(|values| {
                values
                    .iter()
                    .map(|(name, value)| (name.clone(), RegistryValue::from(value)))
                    .collect()
            })
            .unwrap_or_default(),
        subkeys,
    }
}

/// The options of [`registry_value`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegistryValueOptions {
    pub view: Option<RegistryView>,
}

/// Convenience: read one string value (`None` when the key or value is missing). An empty `value_name` is the key's
/// default value.
pub async fn registry_value(
    hive: RegistryHive,
    path: &str,
    value_name: &str,
    options: Option<RegistryValueOptions>,
) -> Option<String> {
    let key = read_registry_key(
        hive,
        path,
        ReadRegistryKeyOptions {
            view: options.unwrap_or_default().view,
            depth: Some(0),
            timeout_ms: None,
        },
    )
    .await?;
    let name = if value_name.is_empty() {
        "(default)"
    } else {
        value_name
    };
    key.values.get(name)?.to_text("\n")
}
