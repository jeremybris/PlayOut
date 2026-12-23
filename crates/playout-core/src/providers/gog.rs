// GOG provider. Installed games come from the registry keys GOG's installers write (Galaxy installs and offline
// installers alike); launches go through GOG Galaxy when it is installed, else the game executable runs directly.
// Recipes: docs/research/playnite-stores.md §4.3 and §6 (GOG); docs/research/metadata-apis.md §7.4 (local keys).

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf, MAIN_SEPARATOR};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    ClientInfo, LaunchOption, LaunchOptionSource, LaunchSpec, MediaKind, Platform, ScannedGame,
    SourceId, StoreSourceId, TrackingSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::types::{GameProvider, ScanContext, ScanProgress};
use crate::logger::{create_logger, Logger};
use crate::system::registry::{
    read_registry_key, ReadRegistryKeyOptions, RegistryHive, RegistryKey, RegistryValue,
    RegistryView,
};
use crate::util::fs::{is_directory, is_file, StatsExt};
use crate::util::hash::sha1_hex;
use crate::util::paths::{known_folders, lexical_normalize, resolve};
use crate::util::text::js_trim;

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("gog"));

/// Read with view 'x86' these resolve to HKLM\SOFTWARE\WOW6432Node\GOG.com\...
const GALAXY_KEY: &str = "SOFTWARE\\GOG.com\\GalaxyClient";
const GAMES_KEY: &str = "SOFTWARE\\GOG.com\\Games";
const GALAXY_EXE: &str = "GalaxyClient.exe";
const CLIENT_CACHE_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalaxyClient {
    pub dir: String,
    pub exe: String,
    pub version: Option<String>,
}

/// TS `typeof readRegistryKey`.
pub type RegistryReader = Arc<
    dyn Fn(RegistryHive, String, ReadRegistryKeyOptions) -> BoxFuture<'static, Option<RegistryKey>>
        + Send
        + Sync,
>;

#[derive(Clone, Default)]
pub struct GogProviderOptions {
    pub read_key: Option<RegistryReader>,
    /// Where Galaxy lives when the registry does not say (default: Program Files (x86)\GOG Galaxy).
    pub galaxy_default_dir: Option<String>,
}

// --- JS and Node helpers ---------------------------------------------------------------------------------------------

/// JS `String(n)` for a JSON number.
fn js_number_string(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    match n.as_f64() {
        Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e21 => format!("{f:.0}"),
        Some(f) => f.to_string(),
        None => n.to_string(),
    }
}

/// JS `String(value)` for a JSON value.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js_number_string(n),
        Value::String(s) => s.clone(),
        Value::Array(items) => js_join(items, ","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// JS `array.join(separator)`: null gives nothing.
fn js_join(items: &[Value], separator: &str) -> String {
    items
        .iter()
        .map(|item| match item {
            Value::Null => String::new(),
            other => js_string(other),
        })
        .collect::<Vec<_>>()
        .join(separator)
}

fn is_separator(ch: char) -> bool {
    ch == '/' || (cfg!(windows) && ch == '\\')
}

/// Node's `path.isAbsolute` (on Windows a path that starts with a separator counts, drive or not).
fn is_absolute(path: &str) -> bool {
    let mut chars = path.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if is_separator(first) {
        return true;
    }
    if !cfg!(windows) {
        return false;
    }
    first.is_ascii_alphabetic()
        && chars.next() == Some(':')
        && chars.next().is_some_and(is_separator)
}

fn path_string(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// Node's `path.join(base, rest)`: the two put together, then normalized.
fn join(base: &str, rest: &str) -> String {
    let joined = match (base.is_empty(), rest.is_empty()) {
        (true, true) => return ".".to_string(),
        (true, false) => rest.to_string(),
        (false, true) => base.to_string(),
        (false, false) => format!("{base}{MAIN_SEPARATOR}{rest}"),
    };
    path_string(lexical_normalize(Path::new(&joined)))
}

/// Node's `path.dirname`.
fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => path_string(parent),
        Some(_) => ".".to_string(),
        // A root is its own parent.
        None => path.to_string(),
    }
}

/// Node's `path.basename`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Node's `path.resolve(base, path)`.
fn resolve_in(base: &str, path: &str) -> PathBuf {
    resolve(Path::new(base).join(path))
}

// --- registry values -------------------------------------------------------------------------------------------------

/// Case-insensitive registry value lookup as a trimmed string (`None` when missing or empty).
///
/// PORT-NOTE: generic over the map so it takes `RegistryKey::values` whatever map type the registry module keeps
/// them in; a value is read through its JSON form (string, number, list of strings or null).
pub fn reg_string<'a, M>(values: Option<&'a M>, name: &str) -> Option<String>
where
    M: ?Sized,
    &'a M: IntoIterator<Item = (&'a String, &'a RegistryValue)>,
{
    let values = values?;
    let wanted = name.to_lowercase();
    let (_, value) = values
        .into_iter()
        .find(|(key, _)| key.to_lowercase() == wanted)?;
    let text = match serde_json::to_value(value).ok()? {
        Value::Null => return None,
        Value::Array(items) => js_join(&items, "\n"),
        other => js_string(&other),
    };
    let trimmed = js_trim(&text);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Split a Windows command line tail into argv the way CommandLineToArgvW does: whitespace separates, double
/// quotes group, backslashes are literal unless they precede a quote (2n -> n backslashes, 2n+1 -> n + a quote).
pub fn tokenize_args(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            let mut count = 0;
            while i < chars.len() && chars[i] == '\\' {
                count += 1;
                i += 1;
            }
            if i < chars.len() && chars[i] == '"' {
                current.push_str(&"\\".repeat(count / 2));
                if count % 2 == 1 {
                    current.push('"');
                    i += 1;
                }
            } else {
                current.push_str(&"\\".repeat(count));
            }
            has_token = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            has_token = true;
            i += 1;
            continue;
        }
        if !in_quotes && (ch == ' ' || ch == '\t') {
            if has_token {
                args.push(std::mem::take(&mut current));
                has_token = false;
            }
            i += 1;
            continue;
        }
        current.push(ch);
        has_token = true;
        i += 1;
    }
    if has_token {
        args.push(current);
    }
    args
}

fn trim_separators(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        path.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Locate GOG Galaxy: `GalaxyClient\paths\client` in the 32-bit view, then the 64-bit view, then the default folder.
pub async fn detect_galaxy(
    read_key: &RegistryReader,
    default_dir: &str,
    log: &Logger,
) -> Option<GalaxyClient> {
    for view in [RegistryView::X86, RegistryView::X64] {
        let key = read_key(
            RegistryHive::Hklm,
            GALAXY_KEY.to_string(),
            ReadRegistryKeyOptions {
                view: Some(view),
                depth: Some(1),
                ..Default::default()
            },
        )
        .await;
        let Some(key) = key else {
            continue;
        };
        let paths = key
            .subkeys
            .iter()
            .find(|sub| sub.leaf.to_lowercase() == "paths");
        let Some(dir) = reg_string(paths.map(|paths| &paths.values), "client") else {
            log.debug(format!("gog: {} has no paths\\client value", key.name));
            continue;
        };
        let client_dir = trim_separators(&dir);
        let exe = join(
            &client_dir,
            &reg_string(Some(&key.values), "clientExecutable")
                .unwrap_or_else(|| GALAXY_EXE.to_string()),
        );
        if is_file(&exe).await {
            return Some(GalaxyClient {
                dir: client_dir,
                exe,
                version: reg_string(Some(&key.values), "version"),
            });
        }
        log.warn(format!(
            "gog: registry says GOG Galaxy is in {client_dir} but {} is not there",
            basename(&exe)
        ));
    }
    let exe = join(default_dir, GALAXY_EXE);
    if is_file(&exe).await {
        return Some(GalaxyClient {
            dir: default_dir.to_string(),
            exe,
            version: None,
        });
    }
    None
}

fn resolve_exe(key: &RegistryKey, install_dir: &str) -> Option<String> {
    let values = Some(&key.values);
    if let Some(exe) = reg_string(values, "exe") {
        return Some(if is_absolute(&exe) {
            exe
        } else {
            join(install_dir, &exe)
        });
    }
    if let Some(exe_file) = reg_string(values, "exeFile") {
        return Some(join(install_dir, &exe_file));
    }
    let command = tokenize_args(&reg_string(values, "launchCommand").unwrap_or_default())
        .into_iter()
        .next()
        .filter(|command| !command.is_empty())?;
    Some(if is_absolute(&command) {
        command
    } else {
        join(install_dir, &command)
    })
}

/// One task of a `goggame-<id>.info` file (playTasks / supportTasks).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GogTask {
    pub is_primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_bitness: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GogInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub play_tasks: Vec<GogTask>,
    pub support_tasks: Vec<GogTask>,
}

/// Read a `goggame-<id>.info` file's launch tasks (lenient: unknown fields ignored, bad entries dropped).
pub fn parse_gog_info(text: &str) -> Option<GogInfo> {
    let data: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(text)).ok()?;
    let obj = data.as_object()?;
    let str_of = |v: Option<&Value>| -> Option<String> { v?.as_str().map(str::to_string) };
    let tasks = |v: Option<&Value>| -> Vec<GogTask> {
        let Some(Value::Array(items)) = v else {
            return Vec::new();
        };
        items
            .iter()
            .filter_map(Value::as_object)
            .map(|t| GogTask {
                is_primary: t.get("isPrimary") == Some(&Value::Bool(true)),
                category: str_of(t.get("category")),
                type_: str_of(t.get("type")),
                path: str_of(t.get("path")),
                arguments: str_of(t.get("arguments")),
                working_dir: str_of(t.get("workingDir")),
                name: str_of(t.get("name")),
                os_bitness: t
                    .get("osBitness")
                    .and_then(Value::as_array)
                    .map(|bits| bits.iter().map(js_string).collect()),
            })
            .collect()
    };
    Some(GogInfo {
        name: str_of(obj.get("name")),
        play_tasks: tasks(obj.get("playTasks")),
        support_tasks: tasks(obj.get("supportTasks")),
    })
}

struct TaskTarget {
    file: String,
    rel: String,
    cwd: String,
    args: Vec<String>,
    raw_args: String,
}

/// `path.relative(installDir, p)` when `p` is the install folder or inside it (`""` for the folder itself), else
/// `None` (TS: the relative path starts with `..` or is absolute, as it is on another drive).
fn inside(install_dir: &str, target: &Path) -> Option<String> {
    let from = resolve(install_dir);
    let from_parts: Vec<Component<'_>> = from.components().collect();
    let to_parts: Vec<Component<'_>> = target.components().collect();
    if to_parts.len() < from_parts.len() {
        return None;
    }
    let same = |a: &Component<'_>, b: &Component<'_>| {
        if cfg!(windows) {
            // Windows paths compare without case, as Node's win32 `relative` does.
            a.as_os_str().to_string_lossy().to_lowercase()
                == b.as_os_str().to_string_lossy().to_lowercase()
        } else {
            a == b
        }
    };
    if !from_parts.iter().zip(&to_parts).all(|(a, b)| same(a, b)) {
        return None;
    }
    let rel: PathBuf = to_parts[from_parts.len()..].iter().collect();
    let rel = path_string(rel);
    // A folder whose own name starts with two dots reads as leaving, as it did in TS.
    if rel.starts_with("..") {
        None
    } else {
        Some(rel)
    }
}

/// A task's program inside the install folder, or `None` (not an exe file task, or a path leaving the folder).
fn task_target(task: &GogTask, install_dir: &str) -> Option<TaskTarget> {
    if task.type_.as_deref() != Some("FileTask") {
        return None;
    }
    let path = task.path.as_deref().filter(|path| !path.is_empty())?;
    let is_exe = Path::new(path)
        .extension()
        .is_some_and(|ext| ext.to_string_lossy().to_lowercase() == "exe");
    if !is_exe {
        return None;
    }
    let file = resolve_in(install_dir, path);
    let rel = inside(install_dir, &file)?;
    if rel.is_empty() {
        return None;
    }
    let wd = task
        .working_dir
        .as_deref()
        .filter(|dir| !js_trim(dir).is_empty())
        .map(|dir| resolve_in(install_dir, dir));
    let file = path_string(&file);
    let cwd = match wd {
        Some(wd) if inside(install_dir, &wd).is_some() => path_string(&wd),
        _ => dirname(&file),
    };
    let raw_args = task.arguments.clone().unwrap_or_default();
    Some(TaskTarget {
        file,
        rel,
        cwd,
        args: tokenize_args(&raw_args),
        raw_args,
    })
}

fn gog_option_id(rel: &str, args: &str) -> String {
    let hash = sha1_hex(&format!("{}|{args}", rel.to_lowercase()));
    format!("gog:{}", &hash[..10.min(hash.len())])
}

const PLAY_CATEGORIES: [&str; 2] = ["game", "launcher"];

/// What `gog_launch_options` is told about the game's own launch.
#[derive(Debug, Clone, PartialEq)]
pub struct GogLaunchContext {
    pub galaxy: bool,
    pub registry_launch: LaunchSpec,
    /// Default: whether this program is a 64-bit one.
    pub arch64: Option<bool>,
}

/// What `gog_launch_options` found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GogLaunchOptions {
    pub launch_name: Option<String>,
    pub options: Vec<LaunchOption>,
}

fn has_64(task: &GogTask) -> bool {
    task.os_bitness
        .as_ref()
        .is_some_and(|bits| bits.iter().any(|bit| bit == "64"))
}

fn bitness_filter(tasks: &[GogTask], arch64: bool) -> Vec<&GogTask> {
    tasks
        .iter()
        .filter(|t| {
            if !arch64 || t.os_bitness.as_ref().is_none_or(Vec::is_empty) || has_64(t) {
                return true;
            }
            // A 32-bit-only task is dropped when the same kind of task exists for 64-bit.
            !tasks.iter().any(|o| {
                !std::ptr::eq(o, *t)
                    && has_64(o)
                    && o.category.as_deref().unwrap_or("") == t.category.as_deref().unwrap_or("")
            })
        })
        .collect()
}

/// The launch options of a GOG game from its `.info` tasks. The primary play task is the default entry (its name is
/// `launch_name`): with Galaxy, Galaxy runs it, so it is not added again; without Galaxy, the registry exe is the
/// default and an equal task is left out. Other play tasks of category game or launcher (or none) are play options
/// (Fallout: New Vegas's game exe beside its launcher); other categories and the support tasks are tools. Only exe
/// file tasks inside the install folder count; documents and links are left out.
pub fn gog_launch_options(
    info: &GogInfo,
    install_dir: &str,
    context: &GogLaunchContext,
) -> GogLaunchOptions {
    let arch64 = context
        .arch64
        .unwrap_or(cfg!(any(target_arch = "x86_64", target_arch = "aarch64")));
    let play = bitness_filter(&info.play_tasks, arch64);
    let primary: Option<&GogTask> = play
        .iter()
        .copied()
        .find(|t| t.is_primary && task_target(t, install_dir).is_some());
    let mut options: Vec<LaunchOption> = Vec::new();
    let mut ids: HashSet<String> = HashSet::new();
    let registry: Option<String> = match &context.registry_launch {
        LaunchSpec::Exec { file, args, .. } => {
            Some(format!("{}|{}", file.to_lowercase(), args.join(" ")))
        }
        _ => None,
    };
    let mut add = |task: &GogTask, is_play: bool| {
        let Some(target) = task_target(task, install_dir) else {
            return;
        };
        if !context.galaxy
            && registry.as_deref()
                == Some(
                    format!("{}|{}", target.file.to_lowercase(), target.args.join(" ")).as_str(),
                )
        {
            return;
        }
        let id = gog_option_id(&target.rel, &target.raw_args);
        if !ids.insert(id.clone()) {
            return;
        }
        let name = task
            .name
            .as_deref()
            .map(js_trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                Path::new(&target.file)
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        options.push(LaunchOption {
            id,
            name,
            spec: LaunchSpec::Exec {
                file: target.file.clone(),
                args: target.args,
                cwd: Some(target.cwd),
            },
            is_play,
            source: LaunchOptionSource::Store,
            exe_path: Some(target.file),
            suggested: None,
        });
    };
    for task in &play {
        let task: &GogTask = task;
        if primary.is_some_and(|primary| std::ptr::eq(primary, task)) {
            // Galaxy runs the primary task itself; without Galaxy it is added unless it is the registry's exe.
            if !context.galaxy {
                add(task, true);
            }
            continue;
        }
        let is_play = task.is_primary
            || match task.category.as_deref() {
                None | Some("") => true,
                Some(category) => PLAY_CATEGORIES.contains(&category),
            };
        add(task, is_play);
    }
    for task in bitness_filter(&info.support_tasks, arch64) {
        add(task, false);
    }
    let launch_name = primary
        .and_then(|primary| primary.name.as_deref())
        .map(js_trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    GogLaunchOptions {
        launch_name,
        options,
    }
}

struct InfoCacheEntry {
    key: String,
    info: Option<Arc<GogInfo>>,
}

/// Parsed `.info` files by path, kept while the file's time and size stay the same (scans run every 10 s).
static INFO_CACHE: LazyLock<Mutex<HashMap<PathBuf, InfoCacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// PORT-NOTE: the answer is shared (`Arc`), so a second read of an unchanged file gives the very same value, as
/// the TS cache gave the same object.
pub async fn read_gog_info(path: impl AsRef<Path>) -> Option<Arc<GogInfo>> {
    let path = path.as_ref();
    let st = tokio::fs::metadata(path).await.ok()?;
    if !st.is_file() {
        return None;
    }
    let key = format!("{}:{}", st.mtime_ms(), st.len());
    {
        let cache = INFO_CACHE.lock();
        if let Some(hit) = cache.get(path) {
            if hit.key == key {
                return hit.info.clone();
            }
        }
    }
    // `readFile(path, 'utf8')`: bytes that are not UTF-8 read as replacement characters, not as an error.
    let info = match tokio::fs::read(path).await {
        Ok(bytes) => parse_gog_info(&String::from_utf8_lossy(&bytes)).map(Arc::new),
        Err(_) => None,
    };
    INFO_CACHE.lock().insert(
        path.to_path_buf(),
        InfoCacheEntry {
            key,
            info: info.clone(),
        },
    );
    info
}

async fn game_from_key(
    sub: &RegistryKey,
    galaxy: Option<&GalaxyClient>,
    log: &Logger,
) -> Option<ScannedGame> {
    let id = js_trim(&sub.leaf).to_string();
    let values = Some(&sub.values);
    let name = reg_string(values, "gameName");
    let label = format!("{id} \"{}\"", name.as_deref().unwrap_or(""));
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        log.debug(format!("gog: {}: not a product id, skipped", sub.leaf));
        return None;
    }
    if let Some(depends_on) = reg_string(values, "dependsOn") {
        log.debug(format!("gog: {label}: DLC of {depends_on}, skipped"));
        return None;
    }
    let Some(path) = reg_string(values, "path") else {
        log.warn(format!(
            "gog: {label}: no install path in the registry, skipped"
        ));
        return None;
    };
    let install_dir = trim_separators(&path);
    if !is_directory(&install_dir).await {
        log.warn(format!(
            "gog: {label}: install folder missing ({install_dir}), skipped"
        ));
        return None;
    }
    let title = name.unwrap_or_else(|| basename(&install_dir));
    let exe_path = resolve_exe(sub, &install_dir);
    if let Some(exe_path) = &exe_path {
        if !is_file(exe_path).await {
            log.warn(format!("gog: {label}: executable not found at {exe_path}"));
        }
    }

    let launch = if let Some(galaxy) = galaxy {
        // Playnite's "start using Galaxy" command; /launchViaAutostart keeps the client in the tray.
        LaunchSpec::Exec {
            file: galaxy.exe.clone(),
            args: vec![
                "/launchViaAutostart".to_string(),
                format!("/gameId={id}"),
                "/command=runGame".to_string(),
                format!("/path={install_dir}"),
            ],
            cwd: Some(galaxy.dir.clone()),
        }
    } else if let Some(exe_path) = &exe_path {
        let working_dir = reg_string(values, "workingDir").map(|dir| trim_separators(&dir));
        let cwd = match working_dir {
            Some(dir) if is_directory(&dir).await => dir,
            _ => dirname(exe_path),
        };
        LaunchSpec::Exec {
            file: exe_path.clone(),
            args: tokenize_args(&reg_string(values, "launchParam").unwrap_or_default()),
            cwd: Some(cwd),
        }
    } else {
        log.warn(format!(
            "gog: {label}: no executable in the registry and GOG Galaxy is not installed, skipped"
        ));
        return None;
    };

    let platform_id = STORE_PLATFORMS
        .get(&StoreSourceId::Gog)
        .map(|platform| platform.id.clone())
        .unwrap_or_else(|| "gog".to_string());
    let mut game = ScannedGame {
        source: SourceId::Gog,
        external_id: id.clone(),
        platform_id,
        title,
        install_dir: Some(install_dir.clone()),
        exe_path,
        rom_path: None,
        launch: launch.clone(),
        tracking: TrackingSpec::InstallDir {
            install_dir: install_dir.clone(),
        },
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media: None,
        metadata: None,
        extra: Some(IndexMap::from([("gogProductId".to_string(), json!(id))])),
    };
    let icon = join(&install_dir, &format!("goggame-{id}.ico"));
    if is_file(&icon).await {
        game.local_media = Some(IndexMap::from([(MediaKind::Icon, icon)]));
    }
    let info = read_gog_info(join(&install_dir, &format!("goggame-{id}.info"))).await;
    if let Some(info) = info {
        let mut found = gog_launch_options(
            &info,
            &install_dir,
            &GogLaunchContext {
                galaxy: galaxy.is_some(),
                registry_launch: launch,
                arch64: None,
            },
        );
        // A task's working folder that is not there (Witcher 3's) falls back to the exe's own folder.
        for option in &mut found.options {
            if let LaunchSpec::Exec { file, cwd, .. } = &mut option.spec {
                let missing = match cwd.as_deref() {
                    Some(dir) if !dir.is_empty() => !is_directory(dir).await,
                    _ => false,
                };
                if missing {
                    *cwd = Some(dirname(file));
                }
            }
        }
        game.launch_options = Some(found.options);
        game.launch_name = Some(found.launch_name.unwrap_or_default());
    }
    Some(game)
}

#[derive(Clone)]
pub struct GogScanContext {
    pub log: Logger,
    /// `(found, message)`: how many games so far, and the one just found.
    pub progress: Option<ScanProgress>,
}

/// Map the `GOG.com\Games` key (read at depth 1) to games: one per numeric product subkey that is not DLC
/// (`dependsOn` set) and whose install folder still exists. Bad entries are logged and skipped.
///
/// PORT-NOTE: TS also caught anything thrown while one entry was mapped (`gog: <leaf>: <message>, skipped`). A
/// registry key is typed here and mapping one has no failing step, so there is nothing to catch.
pub async fn gog_games_from_registry(
    games: &RegistryKey,
    galaxy: Option<&GalaxyClient>,
    ctx: &GogScanContext,
) -> Vec<ScannedGame> {
    let mut found: Vec<ScannedGame> = Vec::new();
    for sub in &games.subkeys {
        let Some(game) = game_from_key(sub, galaxy, &ctx.log).await else {
            continue;
        };
        let title = game.title.clone();
        found.push(game);
        if let Some(progress) = &ctx.progress {
            progress(found.len(), Some(&title));
        }
    }
    found
}

struct CachedClient {
    at: Instant,
    client: Option<GalaxyClient>,
}

/// The GOG source: `create_gog_provider`'s provider.
pub struct GogProvider {
    read_key: RegistryReader,
    default_dir: String,
    cached: Mutex<Option<CachedClient>>,
}

impl GogProvider {
    async fn galaxy(&self, force: bool) -> Option<GalaxyClient> {
        if !force {
            let cached = self.cached.lock();
            if let Some(cached) = cached.as_ref() {
                if cached.at.elapsed() < Duration::from_millis(CLIENT_CACHE_MS) {
                    return cached.client.clone();
                }
            }
        }
        let client = detect_galaxy(&self.read_key, &self.default_dir, &LOG).await;
        *self.cached.lock() = Some(CachedClient {
            at: Instant::now(),
            client: client.clone(),
        });
        client
    }

    async fn read_games_key(&self) -> Option<RegistryKey> {
        for view in [RegistryView::X86, RegistryView::X64] {
            let key = (self.read_key)(
                RegistryHive::Hklm,
                GAMES_KEY.to_string(),
                ReadRegistryKeyOptions {
                    view: Some(view),
                    depth: Some(1),
                    ..Default::default()
                },
            )
            .await;
            if key.is_some() {
                return key;
            }
        }
        None
    }
}

#[async_trait]
impl GameProvider for GogProvider {
    fn id(&self) -> SourceId {
        SourceId::Gog
    }

    fn name(&self) -> String {
        "GOG".to_string()
    }

    fn platforms(&self) -> Vec<Platform> {
        STORE_PLATFORMS
            .get(&StoreSourceId::Gog)
            .cloned()
            .into_iter()
            .collect()
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(match self.galaxy(true).await {
            Some(client) => ClientInfo {
                installed: true,
                path: Some(client.exe),
                version: client.version,
            },
            None => ClientInfo {
                installed: false,
                path: None,
                version: None,
            },
        })
    }

    // Offline installers register games without Galaxy, so the scan runs regardless of the client.
    fn scans_without_client(&self) -> bool {
        true
    }

    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        let client = self.galaxy(false).await;
        let Some(key) = self.read_games_key().await else {
            ctx.log
                .info("gog: no GOG.com\\Games registry key, no installed games");
            return Ok(Vec::new());
        };
        let games = gog_games_from_registry(
            &key,
            client.as_ref(),
            &GogScanContext {
                log: ctx.log.clone(),
                progress: Some(ctx.progress.clone()),
            },
        )
        .await;
        let via = if client.is_some() {
            "launching via GOG Galaxy"
        } else {
            "GOG Galaxy not installed, launching executables directly"
        };
        ctx.log.info(format!(
            "gog: {} installed game(s) from {} registry entries ({via})",
            games.len(),
            key.subkeys.len()
        ));
        Ok(games)
    }
}

pub fn create_gog_provider(options: GogProviderOptions) -> GogProvider {
    let read_key: RegistryReader = options.read_key.unwrap_or_else(|| {
        Arc::new(
            |hive: RegistryHive, path: String, options: ReadRegistryKeyOptions| {
                async move { read_registry_key(hive, &path, options).await }.boxed()
            },
        )
    });
    let default_dir = options
        .galaxy_default_dir
        .unwrap_or_else(|| path_string(known_folders().program_files_x86.join("GOG Galaxy")));
    GogProvider {
        read_key,
        default_dir,
        cached: Mutex::new(None),
    }
}

/// TS `gogProvider`: the one GOG provider of the program.
pub static GOG_PROVIDER: LazyLock<Arc<GogProvider>> =
    LazyLock::new(|| Arc::new(create_gog_provider(GogProviderOptions::default())));

/// [`GOG_PROVIDER`] as the registry keeps its providers.
pub fn gog_provider() -> Arc<dyn GameProvider> {
    GOG_PROVIDER.clone()
}
