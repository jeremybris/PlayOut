//! The emulator find rules (resources/systems/find-rules.json) and the resolver that turns an `%EMULATOR_X%` name
//! into an executable (port of `src/main/emulation/find-rules.ts`).

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use futures::future::{BoxFuture, Shared};
use futures::{FutureExt, StreamExt};
use parking_lot::Mutex;
use playout_shared::types::{EmulatorStatus, EmulatorStatusFoundBy, Settings};
use regex::{NoExpand, Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::systems::zod::received;
use crate::logger::Logger;
use crate::system::registry::{registry_value, RegistryHive};
use crate::util::fs::{is_directory, is_file, list_dir};
use crate::util::paths::{known_folders, lexical_normalize};

pub use crate::util::install_move::Env;

/// The types of rule an emulator can be found by (the `type` of a find rule).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EmulatorRuleType {
    #[serde(rename = "winregistrypath")]
    WinRegistryPath,
    #[serde(rename = "winregistryvalue")]
    WinRegistryValue,
    #[serde(rename = "systempath")]
    SystemPath,
    #[serde(rename = "staticpath")]
    StaticPath,
}

impl EmulatorRuleType {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            EmulatorRuleType::WinRegistryPath => "winregistrypath",
            EmulatorRuleType::WinRegistryValue => "winregistryvalue",
            EmulatorRuleType::SystemPath => "systempath",
            EmulatorRuleType::StaticPath => "staticpath",
        }
    }
}

impl fmt::Display for EmulatorRuleType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EmulatorRuleType {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        EMULATOR_RULE_TYPES
            .iter()
            .copied()
            .find(|t| t.as_str() == s)
            .ok_or_else(|| anyhow::anyhow!("unknown find rule type '{s}'"))
    }
}

pub const EMULATOR_RULE_TYPES: &[EmulatorRuleType] = &[
    EmulatorRuleType::WinRegistryPath,
    EmulatorRuleType::WinRegistryValue,
    EmulatorRuleType::SystemPath,
    EmulatorRuleType::StaticPath,
];

/// Order in which rule types are tried. ES-DE tries registry rules, then PATH, then static paths; PlayOut puts the
/// PATH search last so that an explicit install location wins over whatever happens to be on PATH.
const RULE_ORDER: &[EmulatorRuleType] = &[
    EmulatorRuleType::WinRegistryPath,
    EmulatorRuleType::WinRegistryValue,
    EmulatorRuleType::StaticPath,
    EmulatorRuleType::SystemPath,
];

const APP_PATHS_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FindRule {
    pub r#type: EmulatorRuleType,
    pub entries: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmulatorRule {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub rules: Vec<FindRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
}

/// The one type a core rule has (`z.literal('corepath')`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CoreRuleType {
    #[default]
    #[serde(rename = "corepath")]
    CorePath,
}

impl CoreRuleType {
    pub const fn as_str(&self) -> &'static str {
        "corepath"
    }
}

/// One rule of a [`CoreRule`]: folders the cores of an emulator may be in.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CoreFindRule {
    pub r#type: CoreRuleType,
    pub entries: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CoreRule {
    pub id: String,
    pub rules: Vec<CoreFindRule>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FindRulesData {
    pub emulators: Vec<EmulatorRule>,
    pub cores: Vec<CoreRule>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FindRulesPaths {
    /// Directory of the PlayOut executable (portable layout: next to PlayOut.exe).
    pub exe_dir: PathBuf,
    /// The userData directory; emulators dropped into <userData>\Emulators are found through %ESPATH%.
    pub user_data_dir: PathBuf,
}

/// `RegistryHiveName`: the hives the find rules read.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegistryHiveName {
    #[serde(rename = "HKCU")]
    Hkcu,
    #[serde(rename = "HKLM")]
    Hklm,
}

impl RegistryHiveName {
    pub const fn as_str(&self) -> &'static str {
        match self {
            RegistryHiveName::Hkcu => "HKCU",
            RegistryHiveName::Hklm => "HKLM",
        }
    }
}

impl fmt::Display for RegistryHiveName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RegistryHiveName {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "HKCU" => Ok(RegistryHiveName::Hkcu),
            "HKLM" => Ok(RegistryHiveName::Hklm),
            other => Err(anyhow::anyhow!("unknown registry hive '{other}'")),
        }
    }
}

/// `(hive, key, valueName)` → the value's text, `None` when the key or value is missing.
pub type RegistryReader = Arc<
    dyn Fn(RegistryHiveName, &str, &str) -> BoxFuture<'static, anyhow::Result<Option<String>>>
        + Send
        + Sync,
>;

pub struct EmulatorResolverDeps {
    pub rules: FindRulesData,
    pub paths: FindRulesPaths,
    pub get_settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    pub log: Logger,
    /// Environment used for %VAR% expansion and the PATH search (defaults to the process's).
    pub env: Option<Env>,
    /// Registry reader, injectable for tests (defaults to reg.exe/PowerShell through system/registry).
    pub read_registry: Option<RegistryReader>,
    /// The executable PlayOut installed for this id (emulator setup manifest), tried after a user override and
    /// before the find rules; used only when the file exists.
    // PORT-NOTE: the TS callback could throw (logged as "managed emulator lookup failed", then ignored); this one
    // cannot fail, so that branch has nothing to catch.
    pub managed: Option<Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>>,
    /// How long a resolution stays cached (default 60 s).
    pub cache_ms: Option<i64>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CoreResolution {
    pub path: Option<String>,
    pub core_file: String,
    pub searched_paths: Vec<String>,
}

// ---------------------------------------------------------------------------
// The rules file
// ---------------------------------------------------------------------------

/// zod's message for a value of the wrong type ("undefined" when it is missing).
fn wrong_type(expected: &str, value: Option<&Value>) -> String {
    format!(
        "Invalid input: expected {expected}, received {}",
        received(value)
    )
}

/// The issues of a rules file, as zod listed them (`path: message`).
struct Issues(Vec<String>);

impl Issues {
    fn add(&mut self, path: &str, message: String) {
        let path = if path.is_empty() { "<root>" } else { path };
        self.0.push(format!("{path}: {message}"));
    }

    fn at(path: &str, key: &str) -> String {
        if path.is_empty() {
            key.to_string()
        } else {
            format!("{path}.{key}")
        }
    }

    /// `z.string()` / `z.string().min(1)` / `.optional()`.
    fn string(
        &mut self,
        path: &str,
        value: Option<&Value>,
        min1: bool,
        optional: bool,
    ) -> Option<String> {
        match value {
            None if optional => None,
            Some(Value::String(s)) => {
                if min1 && s.is_empty() {
                    self.add(
                        path,
                        "Too small: expected string to have >=1 characters".to_string(),
                    );
                    None
                } else {
                    Some(s.clone())
                }
            }
            other => {
                self.add(path, wrong_type("string", other));
                None
            }
        }
    }

    /// `z.array(...)`: the items, or nothing (with an issue) when it is not an array.
    fn array<'a>(&mut self, path: &str, value: Option<&'a Value>) -> Option<&'a Vec<Value>> {
        match value {
            Some(Value::Array(items)) => Some(items),
            other => {
                self.add(path, wrong_type("array", other));
                None
            }
        }
    }

    /// `z.object(...)`: the object, or nothing (with an issue) when it is not one.
    fn object<'a>(
        &mut self,
        path: &str,
        value: &'a Value,
    ) -> Option<&'a serde_json::Map<String, Value>> {
        match value {
            Value::Object(map) => Some(map),
            other => {
                self.add(path, wrong_type("object", Some(other)));
                None
            }
        }
    }

    /// `z.array(z.string().min(1))`.
    fn entries(&mut self, path: &str, value: Option<&Value>) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(items) = self.array(path, value) {
            for (i, item) in items.iter().enumerate() {
                if let Some(entry) =
                    self.string(&Self::at(path, &i.to_string()), Some(item), true, false)
                {
                    out.push(entry);
                }
            }
        }
        out
    }
}

fn validate_find_rule(issues: &mut Issues, path: &str, value: &Value) -> Option<FindRule> {
    let map = issues.object(path, value)?;
    let type_path = Issues::at(path, "type");
    let rule_type = map
        .get("type")
        .and_then(Value::as_str)
        .and_then(|s| EmulatorRuleType::from_str(s).ok());
    if rule_type.is_none() {
        let expected: Vec<String> = EMULATOR_RULE_TYPES
            .iter()
            .map(|t| format!("\"{}\"", t.as_str()))
            .collect();
        issues.add(
            &type_path,
            format!("Invalid option: expected one of {}", expected.join("|")),
        );
    }
    let entries = issues.entries(&Issues::at(path, "entries"), map.get("entries"));
    Some(FindRule {
        r#type: rule_type?,
        entries,
    })
}

fn validate_emulator_rule(issues: &mut Issues, path: &str, value: &Value) -> Option<EmulatorRule> {
    let map = issues.object(path, value)?;
    let id = issues.string(&Issues::at(path, "id"), map.get("id"), true, false);
    let name = issues.string(&Issues::at(path, "name"), map.get("name"), true, false);
    let description = issues.string(
        &Issues::at(path, "description"),
        map.get("description"),
        false,
        true,
    );
    let rules_path = Issues::at(path, "rules");
    let mut rules = Vec::new();
    if let Some(items) = issues.array(&rules_path, map.get("rules")) {
        for (i, item) in items.iter().enumerate() {
            if let Some(rule) =
                validate_find_rule(issues, &Issues::at(&rules_path, &i.to_string()), item)
            {
                rules.push(rule);
            }
        }
    }
    let download_url = issues.string(
        &Issues::at(path, "downloadUrl"),
        map.get("downloadUrl"),
        false,
        true,
    );
    Some(EmulatorRule {
        id: id?,
        name: name?,
        description,
        rules,
        download_url,
    })
}

fn validate_core_rule(issues: &mut Issues, path: &str, value: &Value) -> Option<CoreRule> {
    let map = issues.object(path, value)?;
    let id = issues.string(&Issues::at(path, "id"), map.get("id"), true, false);
    let rules_path = Issues::at(path, "rules");
    let mut rules = Vec::new();
    if let Some(items) = issues.array(&rules_path, map.get("rules")) {
        for (i, item) in items.iter().enumerate() {
            let rule_path = Issues::at(&rules_path, &i.to_string());
            let Some(rule) = issues.object(&rule_path, item) else {
                continue;
            };
            let type_path = Issues::at(&rule_path, "type");
            if rule.get("type").and_then(Value::as_str) != Some(CoreRuleType::CorePath.as_str()) {
                issues.add(
                    &type_path,
                    "Invalid input: expected \"corepath\"".to_string(),
                );
            }
            let entries = issues.entries(&Issues::at(&rule_path, "entries"), rule.get("entries"));
            rules.push(CoreFindRule {
                r#type: CoreRuleType::CorePath,
                entries,
            });
        }
    }
    Some(CoreRule { id: id?, rules })
}

/// Parse and validate the JSON text of find-rules.json. Fails with an error that names the problem.
pub fn parse_find_rules(text: &str, source: Option<&str>) -> anyhow::Result<FindRulesData> {
    let source = source.unwrap_or("find-rules.json");
    let raw: Value =
        serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(text)).map_err(|err| {
            let message = format!("{source} is not valid JSON: {err}");
            anyhow::Error::new(err).context(message)
        })?;

    let mut issues = Issues(Vec::new());
    let mut emulators = Vec::new();
    let mut cores = Vec::new();
    if let Some(map) = issues.object("", &raw) {
        issues.string("_license", map.get("_license"), false, true);
        match map.get("variables") {
            None => {}
            Some(Value::Object(variables)) => {
                for (name, value) in variables {
                    issues.string(&Issues::at("variables", name), Some(value), false, false);
                }
            }
            other => issues.add("variables", wrong_type("record", other)),
        }
        if let Some(items) = issues.array("emulators", map.get("emulators")) {
            for (i, item) in items.iter().enumerate() {
                if let Some(rule) =
                    validate_emulator_rule(&mut issues, &format!("emulators.{i}"), item)
                {
                    emulators.push(rule);
                }
            }
        }
        if let Some(items) = issues.array("cores", map.get("cores")) {
            for (i, item) in items.iter().enumerate() {
                if let Some(rule) = validate_core_rule(&mut issues, &format!("cores.{i}"), item) {
                    cores.push(rule);
                }
            }
        }
    }
    if !issues.0.is_empty() {
        let listed: Vec<String> = issues.0.into_iter().take(5).collect();
        anyhow::bail!("{source} is malformed: {}", listed.join("; "));
    }

    let mut ids: Vec<&str> = Vec::new();
    for e in &emulators {
        if ids.contains(&e.id.as_str()) {
            anyhow::bail!("{source} is malformed: duplicate emulator '{}'", e.id);
        }
        ids.push(&e.id);
    }
    Ok(FindRulesData { emulators, cores })
}

pub fn load_find_rules(file: impl AsRef<Path>) -> anyhow::Result<FindRulesData> {
    let file = file.as_ref();
    let bytes = std::fs::read(file).map_err(|err| {
        let message = format!(
            "Cannot read the emulator find rules at {}: {err}",
            file.display()
        );
        anyhow::Error::new(err).context(message)
    })?;
    let text = String::from_utf8_lossy(&bytes);
    parse_find_rules(&text, Some(&file.to_string_lossy()))
}

// ---------------------------------------------------------------------------
// Variable expansion and path helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpansionContext {
    pub exe_dir: PathBuf,
    pub user_data_dir: PathBuf,
    pub roms_root: Option<String>,
    /// Directory of the resolved emulator, for %EMUPATH% in core paths.
    pub emu_path: Option<PathBuf>,
    pub env: Env,
}

/// The process's environment as an [`Env`] (`process.env`). Windows names its variables without regard to case, and
/// Node's `process.env` answered to any spelling there: each variable is also listed under its upper-cased name.
pub fn process_env() -> Env {
    let mut env = Env::new();
    for (name, value) in std::env::vars_os() {
        env.insert(
            name.to_string_lossy().into_owned(),
            value.to_string_lossy().into_owned(),
        );
    }
    if cfg!(windows) {
        let upper: Vec<(String, String)> = env
            .iter()
            .map(|(name, value)| (name.to_uppercase(), value.clone()))
            .collect();
        for (name, value) in upper {
            env.entry(name).or_insert(value);
        }
    }
    env
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Node's `path.normalize` on path text.
fn normalize(path: &str) -> String {
    text(&lexical_normalize(Path::new(path)))
}

/// Node's `path.join(dir, name)`: always below `dir`, where `Path::join` would let an absolute `name` replace it and
/// would read a bare drive ("D:") as that drive's current folder.
pub(super) fn join(dir: &Path, name: &str) -> PathBuf {
    if dir.as_os_str().is_empty() {
        return lexical_normalize(name);
    }
    let mut joined = dir.as_os_str().to_os_string();
    if !text(dir).ends_with(std::path::is_separator) {
        joined.push(std::path::MAIN_SEPARATOR_STR);
    }
    joined.push(name);
    lexical_normalize(PathBuf::from(joined))
}

/// `[...new Set(items)]`: the first of each, in order.
fn unique<T: PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// `value.replace(/^"|"$/g, '')`: one quote off each end.
fn strip_quotes(value: &str) -> &str {
    let value = value.strip_prefix('"').unwrap_or(value);
    value.strip_suffix('"').unwrap_or(value)
}

static VARIABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"%([^%]+)%").expect("static regex"));

/// Expand the variables of a find-rule entry. %ESPATH% yields two candidates (exe dir and userData), so the result
/// is a list; an entry whose variables cannot be resolved (unset %ROMPATH%, unknown name) expands to nothing.
pub fn expand_rule_entry(entry: &str, ctx: &ExpansionContext) -> Vec<PathBuf> {
    let folders = known_folders();
    let multi = |key: &str| -> Option<Vec<Option<String>>> {
        Some(match key {
            "ESPATH" => vec![Some(text(&ctx.exe_dir)), Some(text(&ctx.user_data_dir))],
            "EMUPATH" => vec![ctx.emu_path.as_deref().map(text)],
            "ROMPATH" => vec![ctx.roms_root.clone()],
            "USERPROFILE" => vec![Some(text(&folders.user_profile))],
            "APPDATA" => vec![Some(text(&folders.app_data))],
            "LOCALAPPDATA" => vec![Some(text(&folders.local_app_data))],
            "PROGRAMFILES" => vec![Some(text(&folders.program_files))],
            "PROGRAMFILES(X86)" => vec![Some(text(&folders.program_files_x86))],
            "PROGRAMDATA" => vec![Some(text(&folders.program_data))],
            _ => return None,
        })
    };
    let mut variants: Vec<String> = vec![match entry.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", text(&folders.user_profile)),
        None => entry.to_string(),
    }];
    for _guard in 0..16 {
        let Some(found) = VARIABLE.captures(&variants[0]) else {
            break;
        };
        let whole = found[0].to_string();
        let name = found[1].to_string();
        let key = name.to_uppercase();
        let values: Vec<String> = multi(&key)
            .unwrap_or_else(|| vec![ctx.env.get(&name).or_else(|| ctx.env.get(&key)).cloned()])
            .into_iter()
            .flatten()
            .filter(|v| !v.is_empty())
            .collect();
        if values.is_empty() {
            return Vec::new();
        }
        let Ok(pattern) = RegexBuilder::new(&regex::escape(&whole))
            .case_insensitive(true)
            .build()
        else {
            return Vec::new();
        };
        variants = variants
            .iter()
            .flat_map(|v| {
                values.iter().map(|value| {
                    let value = value.trim_end_matches(['\\', '/']);
                    pattern.replace_all(v, NoExpand(value)).into_owned()
                })
            })
            .collect();
    }
    unique(variants.iter().map(|v| lexical_normalize(Path::new(v))))
}

/// Directories listed in PATH (quotes stripped, empty entries dropped).
pub fn path_dirs(env: &Env) -> Vec<PathBuf> {
    let value = env
        .get("PATH")
        .or_else(|| env.get("Path"))
        .or_else(|| env.get("path"))
        .map(String::as_str)
        .unwrap_or("");
    unique(
        value
            .split(if cfg!(windows) { ';' } else { ':' })
            .map(|s| strip_quotes(s.trim()))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
    )
}

/// Node's `path.extname` of a file name or path.
fn extname(name: &str) -> &str {
    let base = name
        .rsplit(|c| c == '/' || (cfg!(windows) && c == '\\'))
        .next()
        .unwrap_or(name);
    if base == ".." {
        return "";
    }
    match base.rfind('.') {
        Some(dot) if dot > 0 => &base[dot..],
        _ => "",
    }
}

/// Find an executable on PATH the way SearchPathW does (".exe" appended when the name has no extension). Every
/// candidate checked is appended to `searched`.
pub async fn search_path(
    name: &str,
    env: &Env,
    extra_dirs: Option<&[PathBuf]>,
    mut searched: Option<&mut Vec<String>>,
) -> Option<PathBuf> {
    // Linux: the name as it is (`org.libretro.RetroArch` has no extension to add), and the folders where Flatpak,
    // Snap and per-user installs put their launchers even when the desktop session did not add them to PATH.
    let windows = cfg!(windows);
    let file = if !windows || !extname(name).is_empty() {
        name.to_string()
    } else {
        format!("{name}.exe")
    };
    let mut dirs: Vec<PathBuf> = extra_dirs.unwrap_or(&[]).to_vec();
    dirs.extend(path_dirs(env));
    if !windows {
        dirs.extend(linux_program_dirs(env));
    }
    for dir in unique(dirs) {
        let candidate = join(&dir, &file);
        if let Some(searched) = searched.as_deref_mut() {
            searched.push(text(&candidate));
        }
        if is_file(&candidate).await {
            return Some(candidate);
        }
    }
    None
}

/// Where Linux launchers live besides PATH: Flatpak exports (system and user), Snap, and the user's own bin folders.
pub fn linux_program_dirs(env: &Env) -> Vec<PathBuf> {
    let home = env
        .get("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| known_folders().user_profile);
    vec![
        home.join(".local").join("bin"),
        home.join("bin"),
        home.join("Applications"),
        PathBuf::from("/var/lib/flatpak/exports/bin"),
        home.join(".local")
            .join("share")
            .join("flatpak")
            .join("exports")
            .join("bin"),
        PathBuf::from("/snap/bin"),
        PathBuf::from("/usr/games"),
        PathBuf::from("/usr/local/games"),
    ]
}

/// Check a static path; the file name may contain * and ? wildcards (first match in name order wins).
pub async fn match_static_path(
    candidate: impl AsRef<Path>,
    searched: &mut Vec<String>,
) -> Option<PathBuf> {
    let candidate = candidate.as_ref();
    let name = candidate
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    searched.push(text(candidate));
    if !name.contains(['*', '?']) {
        return is_file(candidate).await.then(|| candidate.to_path_buf());
    }
    let mut source = String::from("^");
    for c in name.chars() {
        match c {
            '*' => source.push_str(".*"),
            '?' => source.push('.'),
            other => source.push_str(&regex::escape(other.encode_utf8(&mut [0; 4]))),
        }
    }
    source.push('$');
    let pattern = RegexBuilder::new(&source)
        .case_insensitive(true)
        .build()
        .ok()?;
    // Node's dirname of a bare file name is '.', and join('.', name) is the name again.
    let dir = candidate
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let listed = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir.as_path()
    };
    let mut names: Vec<String> = list_dir(listed)
        .await
        .into_iter()
        .filter(|e| e.is_file() && pattern.is_match(&e.name))
        .map(|e| e.name)
        .collect();
    names.sort();
    names.first().map(|name| dir.join(name))
}

/// Join a registry value with the `|suffix` part of a winregistryvalue entry (Steam's SteamExe uses forward
/// slashes).
fn join_registry_suffix(value: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        return normalize(value);
    }
    if value.ends_with(['\\', '/']) || suffix.starts_with(['\\', '/']) {
        return normalize(&format!("{value}{suffix}"));
    }
    normalize(&format!("{value}\\{suffix}"))
}

/// The parts of a winregistryvalue entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistryValueEntry {
    pub key: String,
    pub value_name: String,
    pub suffix: String,
}

/// Split `KEY\PATH\ValueName|suffix` into its parts (forward slashes are accepted).
pub fn parse_registry_value_entry(entry: &str) -> Option<RegistryValueEntry> {
    let (spec, suffix) = match entry.find('|') {
        Some(pipe) => (&entry[..pipe], &entry[pipe + 1..]),
        None => (entry, ""),
    };
    let spec = spec.replace('/', "\\");
    let spec = spec.trim_start_matches('\\');
    let sep = spec.rfind('\\')?;
    if sep == 0 {
        return None;
    }
    Some(RegistryValueEntry {
        key: spec[..sep].to_string(),
        value_name: spec[sep + 1..].to_string(),
        suffix: suffix.to_string(),
    })
}

fn default_registry_reader() -> RegistryReader {
    Arc::new(
        |hive: RegistryHiveName,
         key: &str,
         value_name: &str|
         -> BoxFuture<'static, anyhow::Result<Option<String>>> {
            let (key, value_name) = (key.to_string(), value_name.to_string());
            async move {
                let hive = match hive {
                    RegistryHiveName::Hkcu => RegistryHive::Hkcu,
                    RegistryHiveName::Hklm => RegistryHive::Hklm,
                };
                Ok(registry_value(hive, &key, &value_name, None).await)
            }
            .boxed()
        },
    )
}

// ---------------------------------------------------------------------------
// Resolver
// ---------------------------------------------------------------------------

/// The text of a panic is the error: a panic that left a shared future would reach only one of its callers.
type SharedStatus = Shared<BoxFuture<'static, Result<EmulatorStatus, String>>>;
type SharedRegistryValue = Shared<BoxFuture<'static, Option<String>>>;

struct ResolverInner {
    rules: FindRulesData,
    paths: FindRulesPaths,
    get_settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    log: Logger,
    env: Env,
    read_registry: RegistryReader,
    managed: Option<Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>>,
    cache_ms: i64,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    rules_by_id: HashMap<String, EmulatorRule>,
    cores_by_id: HashMap<String, CoreRule>,
    cache: Mutex<HashMap<String, (EmulatorStatus, i64)>>,
    inflight: Mutex<HashMap<String, SharedStatus>>,
    registry_cache: Mutex<HashMap<String, (SharedRegistryValue, i64)>>,
}

impl ResolverInner {
    fn context(&self, emu_path: Option<PathBuf>) -> ExpansionContext {
        ExpansionContext {
            exe_dir: self.paths.exe_dir.clone(),
            user_data_dir: self.paths.user_data_dir.clone(),
            roms_root: (self.get_settings)().library.roms_root,
            emu_path,
            env: self.env.clone(),
        }
    }

    fn read_registry_cached(
        &self,
        hive: RegistryHiveName,
        key: &str,
        value_name: &str,
    ) -> SharedRegistryValue {
        let id = format!("{hive}\\{key}\\{value_name}").to_lowercase();
        let mut cache = self.registry_cache.lock();
        if let Some((value, at)) = cache.get(&id) {
            if (self.now)() - at < self.cache_ms {
                return value.clone();
            }
        }
        let read = (self.read_registry)(hive, key, value_name);
        let log = self.log.clone();
        let label = format!("{hive}\\{key}");
        let value: SharedRegistryValue = async move {
            match read.await {
                Ok(value) => value,
                Err(err) => {
                    log.warn(format!("registry read failed for {label}: {err}"));
                    None
                }
            }
        }
        .boxed()
        .shared();
        cache.insert(id, (value.clone(), (self.now)()));
        value
    }

    async fn check_registry_path(&self, entry: &str, searched: &mut Vec<String>) -> Option<String> {
        for hive in [RegistryHiveName::Hkcu, RegistryHiveName::Hklm] {
            let key = format!("{APP_PATHS_KEY}\\{entry}");
            searched.push(format!("{hive}\\{key}"));
            let pending = self.read_registry_cached(hive, &key, "");
            let Some(value) = pending.await.filter(|v| !v.is_empty()) else {
                continue;
            };
            let file = normalize(strip_quotes(value.trim()));
            searched.push(file.clone());
            if is_file(&file).await {
                return Some(file);
            }
        }
        None
    }

    async fn check_registry_value(
        &self,
        entry: &str,
        searched: &mut Vec<String>,
    ) -> Option<String> {
        let Some(parsed) = parse_registry_value_entry(entry) else {
            self.log
                .warn(format!("invalid winregistryvalue entry ignored: {entry}"));
            return None;
        };
        for hive in [RegistryHiveName::Hkcu, RegistryHiveName::Hklm] {
            searched.push(format!("{hive}\\{}\\{}", parsed.key, parsed.value_name));
            let pending = self.read_registry_cached(hive, &parsed.key, &parsed.value_name);
            let Some(value) = pending.await.filter(|v| !v.is_empty()) else {
                continue;
            };
            let file = join_registry_suffix(strip_quotes(value.trim()), &parsed.suffix);
            searched.push(file.clone());
            if is_file(&file).await {
                return Some(file);
            }
        }
        None
    }

    async fn check_static_path(&self, entry: &str, searched: &mut Vec<String>) -> Option<String> {
        // "path|command" entries (unused on Windows) would substitute a command once the file exists; PlayOut only
        // supports the path part, because launch commands are built as argv arrays.
        let path_part = match entry.find('|') {
            Some(pipe) => {
                self.log.warn(format!(
                    "staticpath entry with a command suffix is not supported, using the path only: {entry}"
                ));
                &entry[..pipe]
            }
            None => entry,
        };
        for candidate in expand_rule_entry(path_part, &self.context(None)) {
            if let Some(found) = match_static_path(&candidate, searched).await {
                return Some(text(&found));
            }
        }
        None
    }

    async fn check_rule(&self, rule: &FindRule, searched: &mut Vec<String>) -> Option<String> {
        for entry in &rule.entries {
            let found = match rule.r#type {
                EmulatorRuleType::WinRegistryPath => {
                    self.check_registry_path(entry, searched).await
                }
                EmulatorRuleType::WinRegistryValue => {
                    self.check_registry_value(entry, searched).await
                }
                EmulatorRuleType::StaticPath => self.check_static_path(entry, searched).await,
                EmulatorRuleType::SystemPath => search_path(
                    entry,
                    &self.env,
                    Some(std::slice::from_ref(&self.paths.exe_dir)),
                    Some(&mut *searched),
                )
                .await
                .map(|found| text(&found)),
            };
            if found.is_some() {
                return found;
            }
        }
        None
    }

    fn cores_dir_candidates(&self, core_id: &str, emulator_path: Option<&str>) -> Vec<String> {
        let mut dirs: Vec<String> = Vec::new();
        if let Some(dir) = (self.get_settings)()
            .emulators
            .cores_dir
            .filter(|dir| !dir.is_empty())
        {
            dirs.push(normalize(&dir));
        }
        if let Some(core) = self.cores_by_id.get(core_id) {
            // dirname of the resolved emulator, for %EMUPATH%.
            let emu_dir = emulator_path.map(|path| {
                Path::new(path)
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default()
            });
            for rule in &core.rules {
                for entry in &rule.entries {
                    for dir in expand_rule_entry(entry, &self.context(emu_dir.clone())) {
                        let dir = text(&dir);
                        if !dirs.contains(&dir) {
                            dirs.push(dir);
                        }
                    }
                }
            }
        }
        dirs
    }

    async fn resolve_uncached(&self, id: &str) -> EmulatorStatus {
        let rule = self.rules_by_id.get(id);
        let settings = (self.get_settings)();
        let mut status = EmulatorStatus {
            id: id.to_string(),
            name: rule.map_or_else(|| id.to_string(), |rule| rule.name.clone()),
            path: None,
            found_by: None,
            searched_paths: Vec::new(),
            cores_dir: None,
            download_url: rule
                .and_then(|rule| rule.download_url.clone())
                .filter(|url| !url.is_empty()),
            installable: None,
        };

        if let Some(wanted) = settings
            .emulators
            .overrides
            .get(id)
            .filter(|path| !path.is_empty())
        {
            let candidate = normalize(wanted);
            status.searched_paths.push(candidate.clone());
            if is_file(&candidate).await {
                status.path = Some(candidate);
                status.found_by = Some(EmulatorStatusFoundBy::Override);
            } else {
                self.log.warn(format!(
                    "emulator override for {id} does not exist, falling back to the find rules: {candidate}"
                ));
            }
        }

        if status.path.is_none() {
            if let Some(managed) = &self.managed {
                if let Some(managed) = managed(id).filter(|path| !path.as_os_str().is_empty()) {
                    let candidate = text(&lexical_normalize(&managed));
                    status.searched_paths.push(candidate.clone());
                    if is_file(&candidate).await {
                        status.path = Some(candidate);
                        status.found_by = Some(EmulatorStatusFoundBy::Playout);
                    }
                }
            }
        }

        if status.path.is_none() {
            if let Some(rule) = rule {
                'outer: for rule_type in RULE_ORDER {
                    for r in &rule.rules {
                        if r.r#type != *rule_type {
                            continue;
                        }
                        if let Some(found) = self.check_rule(r, &mut status.searched_paths).await {
                            status.path = Some(found);
                            status.found_by = Some(EmulatorStatusFoundBy::Rule);
                            break 'outer;
                        }
                    }
                }
            }
        }

        if self.cores_by_id.contains_key(id) {
            // PORT-NOTE: TS set `coresDir: null` here (an emulator with cores whose folder was not found) and left
            // it out for emulators without cores; `EmulatorStatus::cores_dir` is `None` for both.
            status.cores_dir = None;
            for dir in self.cores_dir_candidates(id, status.path.as_deref()) {
                if is_directory(&dir).await {
                    status.cores_dir = Some(dir);
                    break;
                }
            }
        }
        if let Some(path) = &status.path {
            let found_by = status.found_by.map_or("null", |by| by.as_str());
            self.log
                .debug(format!("emulator {id} -> {path} ({found_by})"));
        }
        status
    }
}

/// Finds emulators and RetroArch cores (TS: the object of closures `createEmulatorResolver` returns). Cloning gives
/// another handle to the same resolver and its caches.
#[derive(Clone)]
pub struct EmulatorResolver {
    inner: Arc<ResolverInner>,
}

impl EmulatorResolver {
    /// Resolve one emulator by its %EMULATOR_X% name (cached). Unknown ids resolve through overrides only.
    pub async fn resolve_emulator(&self, id: &str) -> EmulatorStatus {
        let inner = &self.inner;
        let cached = inner.cache.lock().get(id).cloned();
        if let Some((status, at)) = cached {
            if (inner.now)() - at < inner.cache_ms {
                return status;
            }
        }
        // One resolution per id at a time: callers that come while it runs wait for the same one.
        let task: SharedStatus = {
            let mut inflight = inner.inflight.lock();
            match inflight.get(id) {
                Some(pending) => pending.clone(),
                None => {
                    let this = inner.clone();
                    let key = id.to_string();
                    let task: SharedStatus = async move {
                        let resolved =
                            crate::main_process::catch_panic_async(this.resolve_uncached(&key))
                                .await;
                        let status = match resolved {
                            Ok(status) => status,
                            Err(panic) => {
                                // Not kept: the next question resolves again. Whoever waits gets the failure.
                                this.inflight.lock().remove(&key);
                                return Err(playout_shared::panics::panic_text(&*panic));
                            }
                        };
                        this.cache
                            .lock()
                            .insert(key.clone(), (status.clone(), (this.now)()));
                        this.inflight.lock().remove(&key);
                        Ok(status)
                    }
                    .boxed()
                    .shared();
                    inflight.insert(id.to_string(), task.clone());
                    // A promise ran on when nobody waited for it any more; a future stops. Left half-way it would
                    // stay in `inflight` and be finished by a later caller with settings read long before.
                    crate::main_process::spawn_awaited(task.clone());
                    task
                }
            }
        };
        match task.await {
            Ok(status) => status,
            Err(panic) => crate::main_process::rethrow(Box::new(panic)),
        }
    }

    /// Every emulator in the rules file plus override-only ids, in file order.
    pub async fn resolve_all(&self) -> Vec<EmulatorStatus> {
        let inner = &self.inner;
        let mut ids: Vec<String> = inner.rules.emulators.iter().map(|e| e.id.clone()).collect();
        for id in (inner.get_settings)().emulators.overrides.keys() {
            if !inner.rules_by_id.contains_key(id) {
                ids.push(id.clone());
            }
        }
        // Six at a time, results in the ids' order.
        futures::stream::iter(ids)
            .map(|id| async move { self.resolve_emulator(&id).await })
            .buffered(6)
            .collect()
            .await
    }

    /// Locate `%CORE_X%\file`: settings.emulators.coresDir first, then the core rules (%EMUPATH%\cores).
    pub async fn resolve_core(&self, core_id: &str, file: &str) -> CoreResolution {
        let inner = &self.inner;
        let core_file = file.trim_start_matches(['\\', '/']).to_string();
        let mut searched_paths: Vec<String> = Vec::new();
        let emulator = self.resolve_emulator(core_id).await;
        for dir in inner.cores_dir_candidates(core_id, emulator.path.as_deref()) {
            let candidate = text(&join(Path::new(&dir), &core_file));
            searched_paths.push(candidate.clone());
            if is_file(&candidate).await {
                return CoreResolution {
                    path: Some(candidate),
                    core_file,
                    searched_paths,
                };
            }
        }
        if !inner.cores_by_id.contains_key(core_id) {
            inner.log.warn(format!(
                "no core rule for {core_id}; only settings.emulators.coresDir was searched"
            ));
        }
        CoreResolution {
            path: None,
            core_file,
            searched_paths,
        }
    }

    /// Ids that have find rules.
    pub fn known_ids(&self) -> Vec<String> {
        self.inner
            .rules
            .emulators
            .iter()
            .map(|e| e.id.clone())
            .collect()
    }

    /// Drop every cached result (called when settings change).
    pub fn invalidate(&self) {
        self.inner.cache.lock().clear();
        self.inner.registry_cache.lock().clear();
    }
}

pub fn create_emulator_resolver(deps: EmulatorResolverDeps) -> EmulatorResolver {
    let rules_by_id = deps
        .rules
        .emulators
        .iter()
        .map(|e| (e.id.clone(), e.clone()))
        .collect();
    let cores_by_id = deps
        .rules
        .cores
        .iter()
        .map(|c| (c.id.clone(), c.clone()))
        .collect();
    EmulatorResolver {
        inner: Arc::new(ResolverInner {
            rules: deps.rules,
            paths: deps.paths,
            get_settings: deps.get_settings,
            log: deps.log,
            env: deps.env.unwrap_or_else(process_env),
            read_registry: deps.read_registry.unwrap_or_else(default_registry_reader),
            managed: deps.managed,
            cache_ms: deps.cache_ms.unwrap_or(60_000),
            now: deps
                .now
                .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
            rules_by_id,
            cores_by_id,
            cache: Mutex::new(HashMap::new()),
            inflight: Mutex::new(HashMap::new()),
            registry_cache: Mutex::new(HashMap::new()),
        }),
    }
}

/// True for a Windows-absolute path (drive letter or UNC).
pub fn is_absolute_windows_path(p: &str) -> bool {
    // Node's isAbsolute is the platform's: neither form is absolute anywhere but on Windows.
    static DRIVE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Z]:[\\/]").expect("static regex"));
    cfg!(windows) && (DRIVE.is_match(p) || p.starts_with("\\\\"))
}
