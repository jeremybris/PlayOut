//! Xbox / Microsoft Store provider (port of `src/main/providers/xbox.ts`): the packaged games of this PC, listed by
//! one PowerShell process and mapped to UWP launches.

use std::collections::HashSet;
use std::path::MAIN_SEPARATOR;
use std::sync::{Arc, LazyLock};

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    ClientInfo, LaunchOption, LaunchOptionSource, LaunchSpec, MediaKind, Platform, ScannedGame,
    SourceId, StoreSourceId, TrackingSpec,
};
use quick_xml::escape::unescape;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::types::{GameProvider, ScanContext};
use crate::i18n::t_main;
use crate::system::powershell::{run_powershell_json, RunPowerShellJsonOptions};
use crate::util::fs::{is_file, read_text_if_exists};
use crate::util::paths::lexical_normalize;
use crate::util::text::{js_trim, remove_trademarks};

// PORT-NOTE: the TS module had a logger ('providers:xbox') used only when detectClient threw; the PowerShell runner
// answers None instead of failing, so there is no such line and no logger.

const XBOX_APP_NAME: &str = "Microsoft.GamingApp";
const STORE_APP_NAME: &str = "Microsoft.WindowsStore";

/// Packages that carry gaming markers but are platform components, not games.
const NOT_GAMES: &[&str] = &[
    "Microsoft.GamingApp",
    "Microsoft.GamingServices",
    "Microsoft.XboxApp",
    "Microsoft.XboxIdentityProvider",
    "Microsoft.XboxGamingOverlay",
    "Microsoft.XboxGameOverlay",
    "Microsoft.XboxGameCallableUI",
    "Microsoft.XboxSpeechToTextOverlay",
    "Microsoft.Xbox.TCUI",
    "Microsoft.WindowsStore",
    "Microsoft.StorePurchaseApp",
];

// ---------------------------------------------------------------------------
// PowerShell: list packages with the manifest facts PlayOut needs (one process for everything)
// ---------------------------------------------------------------------------

/// A value PowerShell 5.1 gives as a list, or as the bare item when the list had one (`T[] | T`); `as_array` in TS.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T: Clone> OneOrMany<T> {
    /// `asArray(value)`.
    pub fn to_vec(&self) -> Vec<T> {
        match self {
            OneOrMany::One(item) => vec![item.clone()],
            OneOrMany::Many(items) => items.clone(),
        }
    }
}

impl<T> From<Vec<T>> for OneOrMany<T> {
    fn from(items: Vec<T>) -> Self {
        OneOrMany::Many(items)
    }
}

/// `asArray(value)` of an optional list: nothing is the empty list.
fn as_array<T: Clone>(value: Option<&OneOrMany<T>>) -> Vec<T> {
    value.map(OneOrMany::to_vec).unwrap_or_default()
}

/// One <Application> of a package's manifest (`AppxPackageRecord.apps`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppxApplication {
    #[serde(default, deserialize_with = "lenient_string")]
    pub id: String,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub executable: Option<String>,
}

/// One row per package as produced by the enumeration script.
///
/// PORT-NOTE: the TS type was only a cast over whatever JSON PowerShell printed. Reading it is as forgiving here: a
/// missing or null text is '' (or None where the field is optional), and a value of another type is read as JS
/// would use it (truthiness for the flag, its text for a string).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppxPackageRecord {
    #[serde(default, deserialize_with = "lenient_string")]
    pub name: String,
    #[serde(default, deserialize_with = "lenient_string")]
    pub package_family_name: String,
    #[serde(default, deserialize_with = "lenient_string")]
    pub package_full_name: String,
    #[serde(default, deserialize_with = "lenient_string")]
    pub publisher: String,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub publisher_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub version: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub install_location: String,
    #[serde(default, deserialize_with = "lenient_string")]
    pub signature_kind: String,
    #[serde(default, deserialize_with = "lenient_bool")]
    pub has_game_config: bool,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub game_config_display_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub game_config_executable: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub title_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub store_id: Option<String>,
    /// Package DisplayName with ms-resource: strings resolved (None when unresolvable).
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub publisher_display_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub app_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub app_display_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_strings",
        skip_serializing_if = "Option::is_none"
    )]
    pub protocols: Option<OneOrMany<String>>,
    /// Existing logo files in priority order, each already the largest scale variant found.
    #[serde(
        default,
        deserialize_with = "lenient_strings",
        skip_serializing_if = "Option::is_none"
    )]
    pub logos: Option<OneOrMany<String>>,
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<String>,
    /// Every <Application> of the manifest that shows in the app list (AppListEntry not "none"), in manifest order:
    /// the first is the game's own launch; more are launch options (Halo: MCC's anti-cheat-free exe).
    #[serde(
        default,
        deserialize_with = "lenient_apps",
        skip_serializing_if = "Option::is_none"
    )]
    pub apps: Option<OneOrMany<AppxApplication>>,
    /// Filled by the provider: the install location with junctions resolved.
    #[serde(
        default,
        deserialize_with = "lenient_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub real_install_location: Option<String>,
}

/// JS truthiness of a JSON value.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// A JSON value where text is expected: the text, a number or flag as its text, nothing for the rest.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

fn lenient_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(text_of(&Value::deserialize(deserializer)?).unwrap_or_default())
}

fn lenient_opt_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(text_of(&Value::deserialize(deserializer)?))
}

fn lenient_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(js_truthy(&Value::deserialize(deserializer)?))
}

fn lenient_strings<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OneOrMany<String>>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Null => None,
        Value::Array(items) => Some(OneOrMany::Many(
            items
                .iter()
                .map(|item| text_of(item).unwrap_or_default())
                .collect(),
        )),
        other => Some(OneOrMany::One(text_of(&other).unwrap_or_default())),
    })
}

fn lenient_apps<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OneOrMany<AppxApplication>>, D::Error> {
    // An entry that is no object has no id: TS filters it out before using it, so it is dropped here.
    let app = |value: Value| -> Option<AppxApplication> {
        value
            .is_object()
            .then(|| serde_json::from_value(value).ok())
            .flatten()
    };
    Ok(match Value::deserialize(deserializer)? {
        Value::Null => None,
        Value::Array(items) => Some(OneOrMany::Many(items.into_iter().filter_map(app).collect())),
        other => Some(match app(other) {
            Some(one) => OneOrMany::One(one),
            None => OneOrMany::Many(Vec::new()),
        }),
    })
}

const SHLWAPI_TYPE: &str = r#"
if (-not ('PlayOut.Shlwapi' -as [type])) {
  Add-Type -Namespace PlayOut -Name Shlwapi -MemberDefinition '[DllImport("shlwapi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)] public static extern int SHLoadIndirectString(string pszSource, System.Text.StringBuilder pszOutBuf, int cchOutBuf, IntPtr ppvReserved);'
}
function Resolve-MsResource([string]$full, [string]$name, [string]$value) {
  if (-not $value) { return $null }
  if (-not $value.StartsWith('ms-resource', [StringComparison]::OrdinalIgnoreCase)) { return $value }
  $key = $value.Substring(12).TrimStart('/')
  $cands = @()
  if ($value.StartsWith('ms-resource://', [StringComparison]::OrdinalIgnoreCase)) { $cands += ('@{' + $full + '?' + $value + '}') }
  else {
    $cands += ('@{' + $full + '?ms-resource://' + $name + '/resources/' + $key + '}')
    $cands += ('@{' + $full + '?ms-resource://' + $name + '/' + $key + '}')
  }
  foreach ($c in $cands) {
    $sb = New-Object System.Text.StringBuilder 2048
    try { $hr = [PlayOut.Shlwapi]::SHLoadIndirectString($c, $sb, 2048, [IntPtr]::Zero) } catch { $hr = -1 }
    if ($hr -eq 0 -and $sb.Length -gt 0) { return $sb.ToString() }
  }
  return $null
}
"#;

const RESOLVE_LOGO: &str = r#"
function Resolve-Logo([string]$dir, [string]$rel) {
  if (-not $rel) { return $null }
  $p = Join-Path $dir ($rel -replace '/', '\')
  if (Test-Path -LiteralPath $p -PathType Leaf) { return $p }
  $d = Split-Path $p -Parent
  if (-not (Test-Path -LiteralPath $d)) { return $null }
  $leaf = Split-Path $p -Leaf
  $stem = [IO.Path]::GetFileNameWithoutExtension($leaf)
  $ext = [IO.Path]::GetExtension($leaf)
  $pattern = '^' + [regex]::Escape($stem) + '\.(scale|targetsize)-(\d+)(_[^.]*)?' + [regex]::Escape($ext) + '$'
  $best = $null; $bestScore = -1
  foreach ($f in Get-ChildItem -LiteralPath $d -File -ErrorAction SilentlyContinue) {
    if ($f.Name -match $pattern) {
      $score = [int]$matches[2]; if ($matches[1] -eq 'scale') { $score += 100000 }
      if ($score -gt $bestScore) { $bestScore = $score; $best = $f.FullName }
    }
  }
  return $best
}
"#;

const ENUMERATE_BODY: &str = r#"
$out = @()
foreach ($p in (Get-AppxPackage -PackageTypeFilter Main)) {
  if ($p.IsFramework -or $p.IsResourcePackage) { continue }
  if ([string]$p.SignatureKind -notin @('Store', 'Developer')) { continue }
  $loc = [string]$p.InstallLocation
  if (-not $loc -or -not (Test-Path -LiteralPath $loc)) { continue }
  $manifestPath = Join-Path $loc 'AppxManifest.xml'
  if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) { continue }
  $rec = [ordered]@{
    name = [string]$p.Name; packageFamilyName = [string]$p.PackageFamilyName; packageFullName = [string]$p.PackageFullName
    publisher = [string]$p.Publisher; publisherId = [string]$p.PublisherId; version = [string]$p.Version
    installLocation = $loc; signatureKind = [string]$p.SignatureKind
    hasGameConfig = $false; gameConfigDisplayName = $null; gameConfigExecutable = $null; titleId = $null; storeId = $null
    displayName = $null; publisherDisplayName = $null; appId = $null; appDisplayName = $null
    protocols = @(); logos = @(); apps = @(); error = $null
  }
  try {
    $x = New-Object System.Xml.XmlDocument
    $x.Load($manifestPath)
    $props = $x.Package.Properties
    $rec.displayName = Resolve-MsResource $p.PackageFullName $p.Name ([string]$props.DisplayName)
    $rec.publisherDisplayName = Resolve-MsResource $p.PackageFullName $p.Name ([string]$props.PublisherDisplayName)
    $logoRels = @()
    $apps = @($x.Package.Applications.Application | Where-Object { $_ })
    if ($apps.Count -gt 0) {
      $app = $apps[0]
      $rec.appId = [string]$app.GetAttribute('Id')
      $ve = $app.VisualElements
      if ($ve) {
        $rec.appDisplayName = Resolve-MsResource $p.PackageFullName $p.Name ([string]$ve.GetAttribute('DisplayName'))
        foreach ($a in 'Square150x150Logo', 'Square70x70Logo', 'Square44x44Logo') { $v = $ve.GetAttribute($a); if ($v) { $logoRels += $v } }
      }
      foreach ($ext in @($app.Extensions.Extension | Where-Object { $_ })) {
        if ($ext.GetAttribute('Category') -eq 'windows.protocol' -and $ext.Protocol) { $rec.protocols += [string]$ext.Protocol.GetAttribute('Name') }
      }
      $list = @()
      foreach ($a in $apps) {
        $av = $a.VisualElements
        if ($av -and ([string]$av.GetAttribute('AppListEntry')) -eq 'none') { continue }
        $adn = $null
        if ($av) { $adn = Resolve-MsResource $p.PackageFullName $p.Name ([string]$av.GetAttribute('DisplayName')) }
        $list += [pscustomobject]@{ id = [string]$a.GetAttribute('Id'); displayName = $adn; executable = [string]$a.GetAttribute('Executable') }
      }
      $rec.apps = $list
    }
    if ($props.Logo) { $logoRels += [string]$props.Logo }
    foreach ($r in $logoRels) { $f = Resolve-Logo $loc $r; if ($f -and $rec.logos -notcontains $f) { $rec.logos += $f } }
  } catch { $rec.error = $_.Exception.Message }
  $cfgPath = Join-Path $loc 'MicrosoftGame.config'
  if (Test-Path -LiteralPath $cfgPath -PathType Leaf) {
    $rec.hasGameConfig = $true
    try {
      $g = New-Object System.Xml.XmlDocument
      $g.Load($cfgPath)
      $sv = $g.Game.ShellVisuals
      if ($sv) { $rec.gameConfigDisplayName = [string]$sv.GetAttribute('DefaultDisplayName') }
      $exe = @($g.Game.ExecutableList.Executable | Where-Object { $_ })
      if ($exe.Count -gt 0) { $rec.gameConfigExecutable = [string]$exe[0].GetAttribute('Name') }
      $rec.titleId = [string]$g.Game.TitleId
      $rec.storeId = [string]$g.Game.StoreId
    } catch { if (-not $rec.error) { $rec.error = $_.Exception.Message } }
  }
  $out += [pscustomobject]$rec
}
$out
"#;

static ENUMERATE_SCRIPT: LazyLock<String> =
    LazyLock::new(|| format!("{SHLWAPI_TYPE}{RESOLVE_LOGO}{ENUMERATE_BODY}"));

const CLIENT_SCRIPT_TEMPLATE: &str = r#"
$apps = @(Get-AppxPackage -Name '<XBOX_APP_NAME>' | Where-Object { $_ })
if ($apps.Count -eq 0) { $apps = @(Get-AppxPackage -Name '<STORE_APP_NAME>' | Where-Object { $_ }) }
if ($apps.Count -gt 0) { [pscustomobject]@{ name = [string]$apps[0].Name; path = [string]$apps[0].InstallLocation; version = [string]$apps[0].Version } }
"#;

static CLIENT_SCRIPT: LazyLock<String> = LazyLock::new(|| {
    CLIENT_SCRIPT_TEMPLATE
        .replace("<XBOX_APP_NAME>", XBOX_APP_NAME)
        .replace("<STORE_APP_NAME>", STORE_APP_NAME)
});

// ---------------------------------------------------------------------------
// Mapping (pure)
// ---------------------------------------------------------------------------

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

/// What JS `\s` matches, as a character class.
const JS_SPACE: &str = r"[\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

// `(?i-u)`: JS ignores case without Unicode folding here (no `u` flag) and its `\b` and `\w` are the ASCII ones.
static XBL_PROTOCOL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i-u)^ms-xbl-"));
static PLATFORM_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i-u)\((PC|Windows|Windows 10|Windows 10 \+ Xbox|Xbox)\)"));
static FOR_WINDOWS_10: LazyLock<Regex> = LazyLock::new(|| re(r"(?i-u)\bfor Windows 10\b"));
static DASH_WINDOWS_10: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"{JS_SPACE}+-{JS_SPACE}+(?i-u:Windows 10\b)")));
static WINDOWS_10_EDITION: LazyLock<Regex> = LazyLock::new(|| re(r"(?i-u)\bWindows 10 Edition\b"));
static SPACES: LazyLock<Regex> = LazyLock::new(|| re(&format!("{JS_SPACE}+")));
static APP_ID: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u)^[\w.-]{1,64}$"));

pub fn is_game_package(record: &AppxPackageRecord) -> bool {
    if NOT_GAMES.contains(&record.name.as_str()) {
        return false;
    }
    if record.has_game_config {
        return true;
    }
    as_array(record.protocols.as_ref())
        .iter()
        .any(|protocol| XBL_PROTOCOL.is_match(protocol))
}

/// Playnite's Xbox name clean-up plus trademark removal.
pub fn clean_title(name: &str) -> String {
    let cleaned = PLATFORM_SUFFIX.replace_all(name, "");
    let cleaned = FOR_WINDOWS_10.replace_all(&cleaned, "");
    let cleaned = DASH_WINDOWS_10.replace_all(&cleaned, "");
    let cleaned = WINDOWS_10_EDITION.replace_all(&cleaned, "");
    let cleaned = remove_trademarks(&cleaned);
    js_trim(&SPACES.replace_all(&cleaned, " ")).to_string()
}

fn usable(value: Option<&str>) -> Option<String> {
    let text = js_trim(value?);
    if text.is_empty() || text.to_lowercase().starts_with("ms-resource") {
        return None;
    }
    Some(text.to_string())
}

/// Title: package DisplayName, MicrosoftGame.config DefaultDisplayName, application DisplayName, then the package
/// name.
pub fn title_for(record: &AppxPackageRecord) -> String {
    let raw = usable(record.display_name.as_deref())
        .or_else(|| usable(record.game_config_display_name.as_deref()))
        .or_else(|| usable(record.app_display_name.as_deref()))
        // `split('.').pop()` always has a last part (the whole name when it has no dot).
        .unwrap_or_else(|| {
            record
                .name
                .rsplit('.')
                .next()
                .unwrap_or(&record.name)
                .to_string()
        });
    let cleaned = clean_title(&raw);
    if cleaned.is_empty() {
        raw
    } else {
        cleaned
    }
}

/// One <Executable> of a MicrosoftGame.config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicrosoftGameExecutable {
    pub name: String,
    pub id: String,
    pub override_display_name: Option<String>,
}

/// What PlayOut reads from a game's MicrosoftGame.config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MicrosoftGameConfig {
    pub executables: Vec<MicrosoftGameExecutable>,
    pub display_name: Option<String>,
}

/// The text of an attribute with its entities replaced, one by one as fast-xml-parser does: an unknown one
/// (`&reg;`) and a bare `&` stay as written, and do not keep the others from being read.
///
/// PORT-NOTE: numeric references (`&#174;`) are read here; the TS left them as written (fast-xml-parser reads them
/// only with `htmlEntities`), so such a name was shown with its code and such an exe was never found.
fn decode_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest
            .find(';')
            .filter(|end| !rest[1..*end].contains('&'))
            .and_then(|end| {
                let text = unescape(&rest[..=end]).ok()?.into_owned();
                Some((text, end + 1))
            });
        match decoded {
            Some((text, len)) => {
                out.push_str(&text);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The attributes of an element, values trimmed (fast-xml-parser's `trimValues`), the last of a name kept (as the
/// TS object did).
fn attributes(element: &BytesStart<'_>) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    let mut attributes = element.attributes();
    // The check would drop the later one of a repeated name.
    attributes.with_checks(false);
    for attribute in attributes.flatten() {
        let key = String::from_utf8_lossy(attribute.key.as_ref()).into_owned();
        let value = decode_entities(&String::from_utf8_lossy(&attribute.value));
        out.insert(key, js_trim(&value).to_string());
    }
    out
}

/// The executables of a MicrosoftGame.config (GDK games), in file order; None when it cannot be read.
///
/// PORT-NOTE: TS read the file with fast-xml-parser, here it is quick-xml. The same things are read: the root must
/// be a `<Game>` that has attributes or child elements, the executables are the `<Executable>` children of its one
/// `<ExecutableList>`, the name comes from its one `<ShellVisuals>` (fast-xml-parser turns a repeated element into a
/// list, which the TS then read nothing from; a repeated `<Game>` is such a list too, a config with nothing in it).
/// A wrong, extra or missing closing tag does not make the file unreadable: as in fast-xml-parser, any closing tag
/// closes the element that is open. Entities a DOCTYPE declares are not read (no such file has one).
pub fn parse_microsoft_game_config(xml: &str) -> Option<MicrosoftGameConfig> {
    let xml = xml.strip_prefix('\u{FEFF}').unwrap_or(xml);
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;
    let mut stack: Vec<String> = Vec::new();
    let mut games = 0usize;
    let mut game_is_object = false;
    let mut lists = 0usize;
    let mut visuals = 0usize;
    let mut display_name: Option<String> = None;
    let mut executables: Vec<MicrosoftGameExecutable> = Vec::new();

    let mut open = |element: &BytesStart<'_>, stack: &[String]| {
        let name = String::from_utf8_lossy(element.name().as_ref()).into_owned();
        match stack {
            [] if name == "Game" => {
                games += 1;
                if element.attributes().flatten().next().is_some() {
                    game_is_object = true;
                }
            }
            [game] if game == "Game" => {
                game_is_object = true;
                match name.as_str() {
                    "ExecutableList" => lists += 1,
                    "ShellVisuals" => {
                        visuals += 1;
                        display_name = attributes(element)
                            .get("DefaultDisplayName")
                            .and_then(|value| usable(Some(value.as_str())));
                    }
                    _ => {}
                }
            }
            [game, list] if game == "Game" && list == "ExecutableList" && name == "Executable" => {
                let attrs = attributes(element);
                let text = |key: &str| attrs.get(key).cloned().unwrap_or_default();
                let (exe_name, id) = (text("Name"), text("Id"));
                if !exe_name.is_empty() && !id.is_empty() {
                    let override_display_name = attrs
                        .get("OverrideDisplayName")
                        .and_then(|value| usable(Some(value.as_str())));
                    executables.push(MicrosoftGameExecutable {
                        name: exe_name,
                        id,
                        override_display_name,
                    });
                }
            }
            _ => {}
        }
        name
    };

    loop {
        match reader.read_event() {
            Err(_) => return None,
            Ok(Event::Eof) => break,
            Ok(Event::Start(element)) => {
                let name = open(&element, &stack);
                stack.push(name);
            }
            Ok(Event::Empty(element)) => {
                open(&element, &stack);
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(_) => {}
        }
    }
    if games > 1 {
        return Some(MicrosoftGameConfig::default());
    }
    if games == 0 || !game_is_object {
        return None;
    }
    Some(MicrosoftGameConfig {
        executables: if lists == 1 { executables } else { Vec::new() },
        display_name: if visuals == 1 { display_name } else { None },
    })
}

/// `xbox_launch_options`' answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct XboxLaunchOptions {
    pub launch_name: Option<String>,
    pub options: Vec<LaunchOption>,
}

/// Node's `win32.basename` of a path, without its extension (`basename(exe, extname(exe))`).
fn win_stem(path: &str) -> &str {
    let rest = path.trim_end_matches(['\\', '/']);
    let base = match rest.rfind(['\\', '/']) {
        Some(at) => &rest[at + 1..],
        None => rest,
    };
    match base.rfind('.') {
        Some(at) if at > 0 => &base[..at],
        _ => base,
    }
}

/// `join(installDir, rel.replace(/\//g, '\\'))`: joined as text, since Node's `join` keeps a part that starts with a
/// separator under the folder (`Path::join` would take it as a new root).
fn under_install_dir(install_dir: &str, rel: &str) -> String {
    let rel = rel.replace('/', "\\");
    let joined = if install_dir.is_empty() {
        rel
    } else {
        format!("{install_dir}{MAIN_SEPARATOR}{rel}")
    };
    lexical_normalize(joined).to_string_lossy().into_owned()
}

/// The launch options of a Microsoft Store / Xbox package: every further <Application> of its manifest (each starts
/// through its AppsFolder id, which is all that can be launched), named from the manifest, the config's
/// OverrideDisplayName or the exe. The game's own launch (record.app_id, the first Application) is not repeated; its
/// name is `launch_name`. A config <Executable> with no Application of its own cannot be started and is left out.
pub fn xbox_launch_options(
    record: &AppxPackageRecord,
    config: Option<&MicrosoftGameConfig>,
) -> XboxLaunchOptions {
    let apps: Vec<AppxApplication> = as_array(record.apps.as_ref())
        .into_iter()
        .filter(|app| usable(Some(app.id.as_str())).is_some() && APP_ID.is_match(&app.id))
        .collect();
    // The game's own launch starts record.app_id (the manifest's first Application, listed or not): every other
    // listed Application is an option, and the default's name is that Application's.
    let default_id = usable(record.app_id.as_deref()).unwrap_or_else(|| "App".to_string());
    let others: Vec<&AppxApplication> = apps.iter().filter(|app| app.id != default_id).collect();
    if others.is_empty() {
        return XboxLaunchOptions::default();
    }
    let install_dir = record
        .real_install_location
        .as_deref()
        .unwrap_or(&record.install_location);
    let from_config = |app: &AppxApplication| {
        config.and_then(|config| config.executables.iter().find(|exe| exe.id == app.id))
    };
    let exe_of = |app: &AppxApplication| -> Option<String> {
        let rel = from_config(app)
            .map(|exe| exe.name.clone())
            .or_else(|| usable(app.executable.as_deref()))
            .filter(|rel| !rel.is_empty())?;
        Some(under_install_dir(install_dir, &rel))
    };
    let name_of = |app: &AppxApplication| -> Option<String> {
        usable(app.display_name.as_deref())
            .or_else(|| from_config(app).and_then(|exe| exe.override_display_name.clone()))
            .or_else(|| exe_of(app).map(|exe| win_stem(&exe).to_string()))
    };
    let mut options: Vec<LaunchOption> = Vec::new();
    for &app in &others {
        options.push(LaunchOption {
            id: format!("xbox:{}", app.id),
            name: name_of(app).unwrap_or_else(|| app.id.clone()),
            spec: LaunchSpec::Uwp {
                aumid: format!("{}!{}", record.package_family_name, app.id),
            },
            is_play: true,
            source: LaunchOptionSource::Store,
            exe_path: exe_of(app),
            suggested: None,
        });
    }
    let launch_name = match apps.iter().find(|app| app.id == default_id) {
        Some(app) => name_of(app),
        None => name_of(&AppxApplication {
            id: default_id.clone(),
            display_name: record.app_display_name.clone(),
            executable: None,
        }),
    }
    .filter(|name| !name.is_empty());
    XboxLaunchOptions {
        launch_name,
        options,
    }
}

fn xbox_platform() -> Platform {
    STORE_PLATFORMS
        .get(&StoreSourceId::Xbox)
        .cloned()
        .expect("the Xbox platform row")
}

pub fn build_scanned_game(record: &AppxPackageRecord, exe_path: Option<&str>) -> ScannedGame {
    let install_dir = record
        .real_install_location
        .clone()
        .unwrap_or_else(|| record.install_location.clone());
    let app_id = usable(record.app_id.as_deref()).unwrap_or_else(|| "App".to_string());
    let mut extra: IndexMap<String, Value> = IndexMap::new();
    extra.insert(
        "packageFullName".to_string(),
        Value::from(record.package_full_name.clone()),
    );
    extra.insert("appId".to_string(), Value::from(app_id.clone()));
    if let Some(title_id) = usable(record.title_id.as_deref()) {
        extra.insert("titleId".to_string(), Value::from(title_id));
    }
    if let Some(store_id) = usable(record.store_id.as_deref()) {
        extra.insert("storeId".to_string(), Value::from(store_id));
    }
    if let Some(publisher) = usable(record.publisher_display_name.as_deref()) {
        extra.insert("publisherDisplayName".to_string(), Value::from(publisher));
    }
    let mut game = ScannedGame {
        source: SourceId::Xbox,
        external_id: record.package_family_name.clone(),
        platform_id: xbox_platform().id,
        title: title_for(record),
        install_dir: Some(install_dir),
        exe_path: exe_path.map(str::to_string),
        rom_path: None,
        launch: LaunchSpec::Uwp {
            aumid: format!("{}!{app_id}", record.package_family_name),
        },
        tracking: TrackingSpec::Uwp {
            package_family_name: record.package_family_name.clone(),
        },
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media: None,
        metadata: None,
        extra: Some(extra),
    };
    let logo = as_array(record.logos.as_ref())
        .into_iter()
        .find(|logo| !logo.is_empty());
    if let Some(logo) = logo {
        game.local_media = Some(IndexMap::from([(MediaKind::Icon, logo)]));
    }
    game
}

/// build_scanned_game plus the package's launch options (when the scan listed its applications).
///
/// As in TS, `record.apps` is rewritten as a list (PowerShell unrolls a list of one).
pub fn build_scanned_game_with_options(
    record: &mut AppxPackageRecord,
    exe_path: Option<&str>,
    config: Option<&MicrosoftGameConfig>,
) -> ScannedGame {
    let mut game = build_scanned_game(record, exe_path);
    let Some(apps) = record.apps.as_ref().map(OneOrMany::to_vec) else {
        return game;
    };
    record.apps = Some(OneOrMany::Many(apps));
    let found = xbox_launch_options(record, config);
    game.launch_name = Some(if found.options.is_empty() {
        String::new()
    } else {
        found.launch_name.unwrap_or_default()
    });
    game.launch_options = Some(found.options);
    game
}

pub fn map_packages(records: &[AppxPackageRecord]) -> Vec<ScannedGame> {
    let mut games = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for record in records {
        if record.package_family_name.is_empty()
            || !is_game_package(record)
            || seen.contains(record.package_family_name.as_str())
        {
            continue;
        }
        seen.insert(&record.package_family_name);
        games.push(build_scanned_game(record, None));
    }
    games
}

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------

/// `fs.realpath`, the path itself when it cannot be resolved. (`canonicalize` puts a `\\?\` prefix on Windows
/// paths, which `realpath` does not.)
async fn real_path(path: &str) -> String {
    let Ok(real) = tokio::fs::canonicalize(path).await else {
        return path.to_string();
    };
    let text = real.to_string_lossy();
    if let Some(unc) = text.strip_prefix("\\\\?\\UNC\\") {
        return format!("\\\\{unc}");
    }
    match text.strip_prefix("\\\\?\\") {
        Some(plain) => plain.to_string(),
        None => text.to_string(),
    }
}

/// `runPowerShellJson(script, options)`: the seam the tests replace.
pub type RunPowerShellJson = Arc<
    dyn Fn(String, RunPowerShellJsonOptions) -> BoxFuture<'static, Option<Value>> + Send + Sync,
>;

fn real_run_powershell_json() -> RunPowerShellJson {
    Arc::new(|script: String, options: RunPowerShellJsonOptions| {
        async move {
            let answer: Option<Value> = run_powershell_json(&script, options).await;
            answer
        }
        .boxed()
    })
}

// PORT-NOTE: the TS loop skipped a package whose handling threw ("xbox: skipping <family name>"); nothing in the
// loop can fail in Rust, so that branch is gone.
async fn scan(run: &RunPowerShellJson, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
    let raw = run(
        ENUMERATE_SCRIPT.clone(),
        RunPowerShellJsonOptions {
            timeout_ms: Some(120_000),
            depth: Some(4),
            ..Default::default()
        },
    )
    .await;
    // No output means PowerShell failed or timed out, not "no games": every Windows install lists some packages,
    // and an empty answer would mark all the source's games uninstalled.
    let Some(raw) = raw.filter(|raw| !raw.is_null()) else {
        return Err(anyhow!(t_main("mainApp.scan.xboxPackages", None)));
    };
    let rows: Vec<Value> = match raw {
        Value::Array(rows) => rows,
        one => vec![one],
    };
    let mut records: Vec<AppxPackageRecord> = rows
        .into_iter()
        .filter(Value::is_object)
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect();
    ctx.log
        .debug(format!("xbox: {} package(s) enumerated", records.len()));
    for record in &records {
        if let Some(error) = record.error.as_deref().filter(|error| !error.is_empty()) {
            ctx.log.warn(format!("xbox: {}: {error}", record.name));
        }
    }

    let total = records.len();
    let mut games: Vec<ScannedGame> = Vec::new();
    for record in records.iter_mut().filter(|record| is_game_package(record)) {
        // Store packages under WindowsApps are junctions to <drive>:\XboxGames\<game>\Content; track the real
        // folder.
        let real = real_path(&record.install_location).await;
        record.real_install_location = Some(real.clone());
        let mut exe_path: Option<String> = None;
        if let Some(exe_rel) = usable(record.game_config_executable.as_deref()) {
            let candidate = under_install_dir(&real, &exe_rel);
            if is_file(&candidate).await {
                exe_path = Some(candidate);
            }
        }
        let mut config: Option<MicrosoftGameConfig> = None;
        if record.has_game_config {
            let file = under_install_dir(&record.install_location, "MicrosoftGame.config");
            config = read_text_if_exists(&file)
                .await
                .and_then(|xml| parse_microsoft_game_config(&xml));
        }
        let game = build_scanned_game_with_options(record, exe_path.as_deref(), config.as_ref());
        if games.iter().any(|g| g.external_id == game.external_id) {
            continue;
        }
        let title = game.title.clone();
        games.push(game);
        ctx.progress(games.len(), Some(&title));
    }
    ctx.log.info(format!(
        "xbox: {} game(s) among {total} package(s)",
        games.len()
    ));
    Ok(games)
}

/// The Xbox provider (TS `xboxProvider`).
#[derive(Clone)]
pub struct XboxProvider {
    run_powershell_json: RunPowerShellJson,
}

impl XboxProvider {
    pub fn new() -> Self {
        XboxProvider {
            run_powershell_json: real_run_powershell_json(),
        }
    }

    /// A provider that asks `run` instead of PowerShell (tests).
    pub fn with_powershell(run: RunPowerShellJson) -> Self {
        XboxProvider {
            run_powershell_json: run,
        }
    }
}

impl Default for XboxProvider {
    fn default() -> Self {
        XboxProvider::new()
    }
}

#[async_trait]
impl GameProvider for XboxProvider {
    fn id(&self) -> SourceId {
        SourceId::Xbox
    }

    fn name(&self) -> String {
        "Xbox".to_string()
    }

    fn platforms(&self) -> Vec<Platform> {
        vec![xbox_platform()]
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        let info = (self.run_powershell_json)(
            CLIENT_SCRIPT.clone(),
            RunPowerShellJsonOptions {
                timeout_ms: Some(60_000),
                ..Default::default()
            },
        )
        .await;
        let not_installed = ClientInfo {
            installed: false,
            path: None,
            version: None,
        };
        let Some(info) = info.filter(Value::is_object) else {
            return Ok(not_installed);
        };
        if !info.get("name").is_some_and(js_truthy) {
            return Ok(not_installed);
        }
        let text = |key: &str| {
            info.get(key)
                .filter(|value| js_truthy(value))
                .and_then(text_of)
        };
        Ok(ClientInfo {
            installed: true,
            path: text("path"),
            version: text("version"),
        })
    }

    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        scan(&self.run_powershell_json, ctx).await
    }
}

/// TS `xboxProvider`: the one Xbox provider of the app.
pub fn xbox_provider() -> Arc<dyn GameProvider> {
    Arc::new(XboxProvider::new())
}
