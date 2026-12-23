//! Epic Games Store provider (port of `src/main/providers/epic.ts`). Installed games come from the launcher's
//! on-disk install records (no sign-in); launches go through the com.epicgames.launcher:// protocol so the launcher
//! handles auth, updates and EOS. Recipes: docs/research/playnite-stores.md §4.2 and §6 (Epic).

use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::sync::{Arc, LazyLock};

use anyhow::anyhow;
use async_trait::async_trait;
use indexmap::IndexMap;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    ClientInfo, LaunchSpec, Platform, ScannedGame, SourceId, StoreSourceId, TrackingSpec,
};

use crate::convert::god::locale_compare;
use crate::logger::{create_logger, Logger};
use crate::system::registry::{
    read_registry_key, registry_value, ReadRegistryKeyOptions, RegistryHive, RegistryView,
};
use crate::util::fs::{is_directory, is_file, list_dir, read_text_if_exists};
use crate::util::paths::{known_folders, lexical_normalize, normalize_path};
use crate::util::text::{is_js_whitespace, js_trim};

use super::types::{GameProvider, ScanContext};

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("epic"));

const UNINSTALL_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall";
const UNINSTALL_HIVES: [(RegistryHive, RegistryView); 3] = [
    (RegistryHive::Hklm, RegistryView::X64),
    (RegistryHive::Hklm, RegistryView::X86),
    (RegistryHive::Hkcu, RegistryView::Default),
];
const PROTOCOL_COMMAND_KEY: &str =
    "SOFTWARE\\Classes\\com.epicgames.launcher\\shell\\open\\command";
const LAUNCHER_DISPLAY_NAME: &str = "Epic Games Launcher";

/// Node's `path.join`: the parts are appended (a part is never taken as a new root) and the whole normalized.
fn join(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(&MAIN_SEPARATOR.to_string());
    lexical_normalize(Path::new(&joined))
        .to_string_lossy()
        .into_owned()
}

/// Node's `path.basename`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `text.replace(/^\uFEFF/, '')`.
fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{FEFF}').unwrap_or(text)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpicPaths {
    /// Legacy launcher: one JSON `.item` manifest per installed app.
    pub manifests_dir: PathBuf,
    /// Legacy launcher: `{ InstallationList: [{ AppName, InstallLocation }] }`.
    pub launcher_installed_path: PathBuf,
    /// New ("V2") launcher executable; when it exists the V2 data files below are read as well.
    pub v2_exe: PathBuf,
    /// V2: JSON Lines of every installation, past and present; the first line is version info.
    pub v2_installations_path: PathBuf,
    /// V2: `{ items: { key: { item: { id, title, namespace, releaseInfo: [{ appId }] } } } }`.
    pub v2_catalog_cache_path: PathBuf,
}

pub fn default_epic_paths() -> EpicPaths {
    let folders = known_folders();
    let (program_data, local_app_data) = (folders.program_data, folders.local_app_data);
    EpicPaths {
        manifests_dir: program_data
            .join("Epic")
            .join("EpicGamesLauncher")
            .join("Data")
            .join("Manifests"),
        launcher_installed_path: program_data
            .join("Epic")
            .join("UnrealEngineLauncher")
            .join("LauncherInstalled.dat"),
        v2_exe: local_app_data
            .join("Epic Games")
            .join("Launcher")
            .join("EpicGamesLauncher.exe"),
        v2_installations_path: local_app_data
            .join("com.epicgames.eglv2")
            .join("installations.jsonl"),
        v2_catalog_cache_path: local_app_data
            .join("com.epicgames.eglv2")
            .join("cache")
            .join("prod")
            .join("catalog-cache.json"),
    }
}

fn default_launcher_roots() -> Vec<String> {
    let folders = known_folders();
    [folders.program_files_x86, folders.program_files]
        .iter()
        .map(|root| root.join("Epic Games").to_string_lossy().into_owned())
        .collect()
}

// ---------------------------------------------------------------------------
// Legacy launcher: %ProgramData%\Epic\EpicGamesLauncher\Data\Manifests\*.item
// ---------------------------------------------------------------------------

/// The fields of a legacy `.item` manifest PlayOut reads (Playnite `Models/LauncherInstalled.cs`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct EpicManifest {
    pub app_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_location: Option<String>,
    /// Relative to InstallLocation, e.g. `Binaries\Win64\Game.exe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_item_id: Option<String>,
    /// AppName of the base game (equals AppName for base games).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_game_app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub technical_type: Option<String>,
    pub app_categories: Vec<String>,
    pub compatible_apps: Vec<String>,
    #[serde(rename = "bIsIncompleteInstall")]
    pub b_is_incomplete_install: bool,
    /// Bytes on disk once installed, as the launcher recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_size: Option<f64>,
}

fn optional_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A JS number as JSON writes it: a whole number without a fraction (`12345`, not `12345.0`).
fn json_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        Value::from(value as i64)
    } else {
        Value::from(value)
    }
}

/// Case-insensitive registry value lookup as a trimmed string (`None` when missing or empty).
///
/// PORT-NOTE: takes the key's values as JSON (a string, a number, a list of strings or null each, which is what
/// `RegistryValue` is), so that it does not depend on how system/registry.rs spells that union.
fn reg_string(values: &Value, name: &str) -> Option<String> {
    let wanted = name.to_lowercase();
    let (_, value) = values
        .as_object()?
        .iter()
        .find(|(key, _)| key.to_lowercase() == wanted)?;
    let text = match value {
        Value::Null => return None,
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    Some(js_trim(&text).to_string()).filter(|text| !text.is_empty())
}

/// Validate a parsed `.item` file; `None` when it is not a manifest (no AppName).
pub fn parse_epic_manifest(raw: &Value) -> Option<EpicManifest> {
    let r = raw.as_object()?;
    let app_name = optional_string(r.get("AppName"))?;
    Some(EpicManifest {
        app_name,
        display_name: optional_string(r.get("DisplayName")),
        install_location: optional_string(r.get("InstallLocation")),
        launch_executable: optional_string(r.get("LaunchExecutable")),
        catalog_namespace: optional_string(r.get("CatalogNamespace")),
        catalog_item_id: optional_string(r.get("CatalogItemId")),
        main_game_app_name: optional_string(r.get("MainGameAppName")),
        technical_type: optional_string(r.get("TechnicalType")),
        app_categories: string_array(r.get("AppCategories")),
        compatible_apps: string_array(r.get("CompatibleApps")),
        b_is_incomplete_install: r.get("bIsIncompleteInstall") == Some(&Value::Bool(true)),
        install_size: r
            .get("InstallSize")
            .filter(|size| size.is_number())
            .and_then(Value::as_f64)
            .filter(|size| size.is_finite() && *size > 0.0),
    })
}

/// Why a manifest is not a launchable, fully installed game (`None` when it is). The add-on and plugin rules are
/// Playnite's (EpicLibrary.cs); incomplete installs and Unreal Engine builds are skipped on top of that.
pub fn epic_skip_reason(manifest: &EpicManifest) -> Option<&'static str> {
    if manifest.b_is_incomplete_install {
        return Some("incomplete install");
    }
    let categories: Vec<String> = manifest
        .app_categories
        .iter()
        .map(|c| c.to_lowercase())
        .collect();
    let has = |category: &str| categories.iter().any(|c| c == category);
    if has("addons") && !has("addons/launchable") {
        return Some("add-on / DLC");
    }
    if has("plugins") || has("plugins/engine") {
        return Some("Unreal Engine plugin");
    }
    if manifest
        .compatible_apps
        .iter()
        .any(|app| app.to_uppercase().starts_with("UE_"))
    {
        return Some("Unreal Engine plugin");
    }
    if manifest
        .technical_type
        .as_deref()
        .is_some_and(|t| t.to_lowercase().contains("plugins/engine"))
    {
        return Some("Unreal Engine plugin");
    }
    if has("engines") {
        return Some("Unreal Engine build");
    }
    None
}

/// What `encodeURIComponent` leaves as it is: letters, digits and `- _ . ! ~ * ' ( )`.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

fn encode_uri_component(text: &str) -> String {
    utf8_percent_encode(text, URI_COMPONENT).to_string()
}

/// Launch URI understood by both launcher generations. The namespace:item:app triple is separated by literal
/// `%3A` (Playnite's verified format); without catalog ids the older app-name-only form is used.
pub fn epic_launch_uri(
    app_name: &str,
    namespace: Option<&str>,
    catalog_item_id: Option<&str>,
) -> String {
    let namespace = namespace.filter(|ns| !ns.is_empty());
    let catalog_item_id = catalog_item_id.filter(|id| !id.is_empty());
    let target = match (namespace, catalog_item_id) {
        (Some(namespace), Some(catalog_item_id)) => [namespace, catalog_item_id, app_name]
            .map(encode_uri_component)
            .join("%3A"),
        _ => encode_uri_component(app_name),
    };
    format!("com.epicgames.launcher://apps/{target}?action=launch&silent=true")
}

async fn read_json_file(file: &Path) -> anyhow::Result<Value> {
    let text = read_text_if_exists(file)
        .await
        .ok_or_else(|| anyhow!("cannot read file"))?;
    let body = js_trim(without_bom(&text));
    if body.is_empty() {
        return Err(anyhow!("empty file"));
    }
    Ok(serde_json::from_str(body)?)
}

/// LauncherInstalled.dat: AppName (lower-case) -> InstallLocation.
async fn read_install_list(file: &Path, log: &Logger) -> IndexMap<String, String> {
    let mut map = IndexMap::new();
    let Some(text) = read_text_if_exists(file).await else {
        log.debug(format!("epic: no install list at {}", file.display()));
        return map;
    };
    let data: Value = match serde_json::from_str(without_bom(&text)) {
        Ok(data) => data,
        Err(err) => {
            log.warn(format!("epic: {}: {err}, ignored", file.display()));
            return map;
        }
    };
    let list = data.get("InstallationList").and_then(Value::as_array);
    for entry in list.into_iter().flatten() {
        let app_name = optional_string(entry.get("AppName"));
        let location = optional_string(entry.get("InstallLocation"));
        if let (Some(app_name), Some(location)) = (app_name, location) {
            map.insert(app_name.to_lowercase(), location);
        }
    }
    map
}

/// `path.replace(/[\\/]+$/, '') || path`.
fn trim_separators(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        path
    } else {
        trimmed
    }
}

fn same_path(a: &str, b: &str) -> bool {
    normalize_path(a) == normalize_path(b)
}

async fn first_existing_dir(candidates: &[Option<&str>]) -> Option<String> {
    for candidate in candidates.iter().flatten() {
        if candidate.is_empty() {
            continue;
        }
        let dir = trim_separators(candidate);
        if is_directory(dir).await {
            return Some(dir.to_string());
        }
    }
    None
}

/// Node's `path.isAbsolute` (on Windows a path that starts with a separator counts, a bare `C:x` does not).
fn is_absolute(path: &str) -> bool {
    Path::new(path).has_root()
}

async fn legacy_game(manifest: &EpicManifest, install_dir: &str, log: &Logger) -> ScannedGame {
    let title = manifest
        .display_name
        .clone()
        .unwrap_or_else(|| basename(install_dir));
    let mut exe_path: Option<String> = None;
    if let Some(launch_executable) = &manifest.launch_executable {
        let candidate = if is_absolute(launch_executable) {
            launch_executable.clone()
        } else {
            join(&[install_dir, launch_executable])
        };
        if is_file(&candidate).await {
            exe_path = Some(candidate);
        } else {
            log.debug(format!(
                "epic: {}: LaunchExecutable not found at {candidate}",
                manifest.app_name
            ));
        }
    }
    if manifest.catalog_namespace.is_none() || manifest.catalog_item_id.is_none() {
        log.warn(format!(
            "epic: {}: no CatalogNamespace/CatalogItemId, launch URI uses the app name only",
            manifest.app_name
        ));
    }
    let mut extra: IndexMap<String, Value> = IndexMap::new();
    extra.insert("epicAppName".into(), Value::from(manifest.app_name.clone()));
    if let Some(namespace) = &manifest.catalog_namespace {
        extra.insert("epicNamespace".into(), Value::from(namespace.clone()));
    }
    if let Some(item_id) = &manifest.catalog_item_id {
        extra.insert("epicCatalogItemId".into(), Value::from(item_id.clone()));
    }
    // Always written (0 = unknown): scans merge extra, so a stale size must be overwritten, not left behind.
    extra.insert(
        "epicInstallSize".into(),
        json_number(manifest.install_size.unwrap_or(0.0)),
    );
    ScannedGame {
        source: SourceId::Epic,
        external_id: manifest.app_name.clone(),
        platform_id: epic_platform_id(),
        title,
        install_dir: Some(install_dir.to_string()),
        exe_path,
        rom_path: None,
        launch: LaunchSpec::Uri {
            uri: epic_launch_uri(
                &manifest.app_name,
                manifest.catalog_namespace.as_deref(),
                manifest.catalog_item_id.as_deref(),
            ),
        },
        tracking: TrackingSpec::InstallDir {
            install_dir: install_dir.to_string(),
        },
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media: None,
        metadata: None,
        extra: Some(extra),
    }
}

/// `STORE_PLATFORMS.epic.id`.
fn epic_platform_id() -> String {
    STORE_PLATFORMS
        .get(&StoreSourceId::Epic)
        .map(|platform| platform.id.clone())
        .unwrap_or_else(|| "epic".to_string())
}

struct ManifestCandidate {
    manifest: EpicManifest,
    install_dir: String,
    file: PathBuf,
}

/// Installed games of the legacy launcher: every `.item` manifest that passes the filters and whose install folder
/// (from the manifest, else from LauncherInstalled.dat) exists. Bad files are logged and skipped.
pub async fn scan_legacy_manifests(paths: &EpicPaths, log: &Logger) -> Vec<ScannedGame> {
    if !is_directory(&paths.manifests_dir).await {
        log.debug(format!(
            "epic: no manifests folder at {}",
            paths.manifests_dir.display()
        ));
        return Vec::new();
    }
    let install_list = read_install_list(&paths.launcher_installed_path, log).await;
    let mut entries: Vec<_> = list_dir(&paths.manifests_dir)
        .await
        .into_iter()
        .filter(|e| e.is_file() && e.name.to_lowercase().ends_with(".item"))
        .collect();
    entries.sort_by(|a, b| locale_compare(&a.name, &b.name));
    let mut chosen: IndexMap<String, ManifestCandidate> = IndexMap::new();
    for entry in &entries {
        let file = paths.manifests_dir.join(&entry.name);
        let raw = match read_json_file(&file).await {
            Ok(raw) => raw,
            Err(err) => {
                log.warn(format!("epic: {}: {err}, skipped", entry.name));
                continue;
            }
        };
        let Some(manifest) = parse_epic_manifest(&raw) else {
            log.warn(format!(
                "epic: {}: not an app manifest (no AppName), skipped",
                entry.name
            ));
            continue;
        };
        if let Some(reason) = epic_skip_reason(&manifest) {
            log.debug(format!(
                "epic: {} ({}): {reason}, skipped",
                manifest.app_name, entry.name
            ));
            continue;
        }
        let listed = install_list.get(&manifest.app_name.to_lowercase());
        let locations = [
            manifest.install_location.as_deref(),
            listed.map(String::as_str),
        ];
        let Some(install_dir) = first_existing_dir(&locations).await else {
            let tried = locations
                .iter()
                .flatten()
                .filter(|location| !location.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" | ");
            let tried = if tried.is_empty() {
                "no InstallLocation"
            } else {
                tried.as_str()
            };
            log.warn(format!(
                "epic: {}: install folder missing ({tried}), skipped",
                manifest.app_name
            ));
            continue;
        };
        let key = manifest.app_name.to_lowercase();
        // Duplicate manifests for one app: the one at the location LauncherInstalled.dat records wins.
        if let Some(previous) = chosen.get(&key) {
            let at_listed = listed.is_some_and(|listed| same_path(&install_dir, listed));
            if !at_listed {
                log.debug(format!(
                    "epic: {}: duplicate {} ignored, keeping {}",
                    manifest.app_name,
                    entry.name,
                    basename(&previous.file.to_string_lossy())
                ));
                continue;
            }
        }
        chosen.insert(
            key,
            ManifestCandidate {
                manifest,
                install_dir,
                file,
            },
        );
    }
    let mut games = Vec::new();
    for candidate in chosen.values() {
        games.push(legacy_game(&candidate.manifest, &candidate.install_dir, log).await);
    }
    games
}

// ---------------------------------------------------------------------------
// V2 launcher: %LOCALAPPDATA%\com.epicgames.eglv2\installations.jsonl + catalog-cache.json
// ---------------------------------------------------------------------------

struct V2Installation {
    installation_id: String,
    complete: bool,
    dir: String,
    item_id: Option<String>,
    /// The app name; same id space as the legacy AppName.
    artifact_id: String,
}

struct V2CatalogItem {
    id: String,
    title: Option<String>,
    namespace: Option<String>,
    app_ids: Vec<String>,
}

fn parse_v2_installation(raw: &Value) -> Option<V2Installation> {
    let r = raw.as_object()?;
    let artifact_id = optional_string(r.get("artifactId"))?;
    Some(V2Installation {
        installation_id: optional_string(r.get("installationId")).unwrap_or_default(),
        complete: r.get("complete") == Some(&Value::Bool(true)),
        dir: optional_string(r.get("dir")).unwrap_or_default(),
        item_id: optional_string(r.get("itemId")),
        artifact_id,
    })
}

/// The index a JS object key is when it is one (`"0"`, `"17"`): such keys come first, in numeric order, when an
/// object's values are listed.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|index| *index != u32::MAX)
}

/// `Object.values(value)`: an object's values in JS property order, an array's items.
fn object_values(value: &Value) -> Vec<&Value> {
    match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => {
            let mut indexed: Vec<(u32, &Value)> = Vec::new();
            let mut named: Vec<&Value> = Vec::new();
            for (key, item) in map {
                match array_index(key) {
                    Some(index) => indexed.push((index, item)),
                    None => named.push(item),
                }
            }
            indexed.sort_by_key(|(index, _)| *index);
            indexed
                .into_iter()
                .map(|(_, item)| item)
                .chain(named)
                .collect()
        }
        _ => Vec::new(),
    }
}

async fn read_v2_catalog(file: &Path, log: &Logger) -> IndexMap<String, V2CatalogItem> {
    let mut by_id = IndexMap::new();
    let Some(text) = read_text_if_exists(file).await else {
        log.debug(format!(
            "epic: no catalog cache at {}; titles fall back to folder names",
            file.display()
        ));
        return by_id;
    };
    let data: Value = match serde_json::from_str(without_bom(&text)) {
        Ok(data) => data,
        Err(err) => {
            log.warn(format!("epic: {}: {err}, ignored", file.display()));
            return by_id;
        }
    };
    let Some(items) = data
        .get("items")
        .filter(|items| items.is_object() || items.is_array())
    else {
        return by_id;
    };
    for wrapper in object_values(items) {
        let Some(r) = wrapper.get("item").and_then(Value::as_object) else {
            continue;
        };
        let Some(id) = optional_string(r.get("id")) else {
            continue;
        };
        let app_ids: Vec<String> = r
            .get("releaseInfo")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|release| optional_string(release.get("appId")))
            .collect();
        by_id.insert(
            id.clone(),
            V2CatalogItem {
                id,
                title: optional_string(r.get("title")),
                namespace: optional_string(r.get("namespace")),
                app_ids,
            },
        );
    }
    by_id
}

fn v2_game(
    inst: &V2Installation,
    catalog: &IndexMap<String, V2CatalogItem>,
    log: &Logger,
) -> ScannedGame {
    let app_name = &inst.artifact_id;
    let mut item = inst
        .item_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .and_then(|id| catalog.get(id));
    if item.is_none() {
        let wanted = app_name.to_lowercase();
        item = catalog.values().find(|c| {
            c.app_ids
                .iter()
                .any(|app_id| app_id.to_lowercase() == wanted)
        });
    }
    let title = item
        .and_then(|item| item.title.clone())
        .unwrap_or_else(|| basename(&inst.dir));
    if item.is_none() {
        log.warn(format!(
            "epic: {app_name}: not in the catalog cache, using folder name \"{title}\""
        ));
    }
    // The V2 install list records no size: 0 replaces any size an older manifest left (install-size.ts walks the folder).
    let mut extra: IndexMap<String, Value> = IndexMap::new();
    extra.insert("epicAppName".into(), Value::from(app_name.clone()));
    extra.insert("epicInstallSize".into(), Value::from(0));
    let namespace = item
        .and_then(|item| item.namespace.as_deref())
        .filter(|namespace| !namespace.is_empty());
    if let Some(namespace) = namespace {
        extra.insert("epicNamespace".into(), Value::from(namespace));
    }
    if let Some(item) = item {
        extra.insert("epicCatalogItemId".into(), Value::from(item.id.clone()));
    }
    ScannedGame {
        source: SourceId::Epic,
        external_id: app_name.clone(),
        platform_id: epic_platform_id(),
        title,
        install_dir: Some(inst.dir.clone()),
        exe_path: None,
        rom_path: None,
        launch: LaunchSpec::Uri {
            uri: epic_launch_uri(
                app_name,
                item.and_then(|item| item.namespace.as_deref()),
                item.map(|item| item.id.as_str()),
            ),
        },
        tracking: TrackingSpec::InstallDir {
            install_dir: inst.dir.clone(),
        },
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media: None,
        metadata: None,
        extra: Some(extra),
    }
}

/// Installed games of the V2 launcher. installations.jsonl lists every installation ever made, so per artifactId
/// the first complete entry whose folder and `.egstore\<installationId>.manifest` still exist is taken.
pub async fn scan_v2_installations(paths: &EpicPaths, log: &Logger) -> Vec<ScannedGame> {
    let Some(text) = read_text_if_exists(&paths.v2_installations_path).await else {
        log.debug(format!(
            "epic: no V2 installation list at {}",
            paths.v2_installations_path.display()
        ));
        return Vec::new();
    };
    let catalog = read_v2_catalog(&paths.v2_catalog_cache_path, log).await;
    let mut chosen: IndexMap<String, V2Installation> = IndexMap::new();
    // `split(/\r?\n/)`: a line keeps nothing of its line break.
    let lines = without_bom(&text)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    for (index, line) in lines.enumerate().skip(1) {
        let line = js_trim(line);
        if line.is_empty() {
            continue;
        }
        let parsed = match serde_json::from_str::<Value>(line) {
            Ok(raw) => parse_v2_installation(&raw),
            Err(err) => {
                log.warn(format!(
                    "epic: installations.jsonl line {}: {err}, skipped",
                    index + 1
                ));
                continue;
            }
        };
        let Some(mut inst) = parsed else {
            log.debug(format!(
                "epic: installations.jsonl line {}: no artifactId, skipped",
                index + 1
            ));
            continue;
        };
        let key = inst.artifact_id.to_lowercase();
        if chosen.contains_key(&key)
            || !inst.complete
            || inst.dir.is_empty()
            || inst.installation_id.is_empty()
        {
            continue;
        }
        inst.dir = trim_separators(&inst.dir).to_string();
        if !is_directory(&inst.dir).await {
            continue;
        }
        let manifest = join(&[
            &inst.dir,
            ".egstore",
            &format!("{}.manifest", inst.installation_id),
        ]);
        if !is_file(&manifest).await {
            continue;
        }
        chosen.insert(key, inst);
    }
    chosen
        .values()
        .map(|inst| v2_game(inst, &catalog, log))
        .collect()
}

// ---------------------------------------------------------------------------
// Client detection
// ---------------------------------------------------------------------------

struct UninstallEntry {
    #[allow(dead_code)]
    key: String,
    display_name: Option<String>,
    install_location: Option<String>,
    display_version: Option<String>,
}

/// First Add/Remove Programs entry matching `matches`, from the 64-bit, 32-bit and per-user views in that order.
async fn find_uninstall_entry(matches: impl Fn(&UninstallEntry) -> bool) -> Option<UninstallEntry> {
    for (hive, view) in UNINSTALL_HIVES {
        let key = read_registry_key(
            hive,
            UNINSTALL_KEY,
            ReadRegistryKeyOptions {
                view: Some(view),
                depth: Some(1),
                ..Default::default()
            },
        )
        .await;
        for sub in key.iter().flat_map(|key| key.subkeys.iter()) {
            let values = serde_json::to_value(&sub.values).unwrap_or(Value::Null);
            let entry = UninstallEntry {
                key: sub.leaf.clone(),
                display_name: reg_string(&values, "DisplayName"),
                install_location: reg_string(&values, "InstallLocation"),
                display_version: reg_string(&values, "DisplayVersion"),
            };
            if matches(&entry) {
                return Some(entry);
            }
        }
    }
    None
}

static QUOTED_COMMAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^[\s\x{FEFF}]*"([^"]+)""#).expect("command regex"));

/// `"C:\...\EpicGamesLauncher.exe" %1` -> the executable.
fn exe_from_command(command: &str) -> Option<String> {
    if let Some(quoted) = QUOTED_COMMAND.captures(command).and_then(|c| c.get(1)) {
        return Some(quoted.as_str().to_string());
    }
    js_trim(command)
        .split(is_js_whitespace)
        .next()
        .filter(|first| !first.is_empty())
        .map(str::to_string)
}

/// The launcher exe under an install root; Win32 is preferred over Win64 as in Playnite (issue #1552).
async fn find_launcher_exe(roots: &[String]) -> Option<String> {
    for root in roots {
        for arch in ["Win32", "Win64"] {
            let exe = join(&[
                trim_separators(root),
                "Launcher",
                "Portal",
                "Binaries",
                arch,
                "EpicGamesLauncher.exe",
            ]);
            if is_file(&exe).await {
                return Some(exe);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct EpicProviderOptions {
    pub paths: Option<EpicPaths>,
    /// Launcher install roots tried after the registry (default: Program Files (x86) and Program Files\Epic Games).
    pub launcher_roots: Option<Vec<String>>,
    /// Set false to skip registry lookups (fixture tests).
    pub use_registry: Option<bool>,
}

/// The Epic Games provider [`create_epic_provider`] builds.
#[derive(Debug, Clone)]
pub struct EpicProvider {
    paths: EpicPaths,
    launcher_roots: Vec<String>,
    use_registry: bool,
}

pub fn create_epic_provider(options: EpicProviderOptions) -> EpicProvider {
    EpicProvider {
        paths: options.paths.unwrap_or_else(default_epic_paths),
        launcher_roots: options
            .launcher_roots
            .unwrap_or_else(default_launcher_roots),
        use_registry: options.use_registry.unwrap_or(true),
    }
}

fn installed_at(path: String, version: Option<String>) -> ClientInfo {
    ClientInfo {
        installed: true,
        path: Some(path),
        version,
    }
}

#[async_trait]
impl GameProvider for EpicProvider {
    fn id(&self) -> SourceId {
        SourceId::Epic
    }

    fn name(&self) -> String {
        "Epic Games".to_string()
    }

    fn platforms(&self) -> Vec<Platform> {
        STORE_PLATFORMS
            .get(&StoreSourceId::Epic)
            .cloned()
            .into_iter()
            .collect()
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        if is_file(&self.paths.v2_exe).await {
            return Ok(installed_at(
                self.paths.v2_exe.to_string_lossy().into_owned(),
                None,
            ));
        }
        if self.use_registry {
            let entry =
                find_uninstall_entry(|e| e.display_name.as_deref() == Some(LAUNCHER_DISPLAY_NAME))
                    .await;
            if let Some(entry) = entry {
                if let Some(install_location) = entry.install_location {
                    if let Some(exe) = find_launcher_exe(&[install_location.clone()]).await {
                        return Ok(installed_at(exe, entry.display_version));
                    }
                    LOG.warn(format!(
                        "epic: uninstall entry points to {install_location} but no launcher exe is there"
                    ));
                }
            }
            let command = registry_value(RegistryHive::Hklm, PROTOCOL_COMMAND_KEY, "", None).await;
            let from_protocol = command
                .filter(|command| !command.is_empty())
                .and_then(|command| exe_from_command(&command));
            if let Some(from_protocol) = from_protocol {
                if is_file(&from_protocol).await {
                    return Ok(installed_at(from_protocol, None));
                }
            }
        }
        Ok(match find_launcher_exe(&self.launcher_roots).await {
            Some(exe) => installed_at(exe, None),
            None => ClientInfo::default(),
        })
    }

    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        let mut games: IndexMap<String, ScannedGame> = IndexMap::new();
        let mut add = |game: ScannedGame| {
            let key = game.external_id.to_lowercase();
            if games.contains_key(&key) {
                return;
            }
            let title = game.title.clone();
            games.insert(key, game);
            (ctx.progress)(games.len(), Some(&title));
        };
        for game in scan_legacy_manifests(&self.paths, &ctx.log).await {
            add(game);
        }
        if is_file(&self.paths.v2_exe).await {
            for game in scan_v2_installations(&self.paths, &ctx.log).await {
                add(game);
            }
        }
        ctx.log
            .info(format!("epic: {} installed game(s)", games.len()));
        Ok(games.into_values().collect())
    }
}

/// The one Epic provider of the app (the TS `epicProvider` constant), with the default paths. Built on first use.
pub fn epic_provider() -> Arc<dyn GameProvider> {
    static PROVIDER: LazyLock<Arc<EpicProvider>> =
        LazyLock::new(|| Arc::new(create_epic_provider(EpicProviderOptions::default())));
    PROVIDER.clone()
}
