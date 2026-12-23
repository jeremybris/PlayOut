// Epic Games and GOG on Linux. Neither store has a Linux client; Heroic Games Launcher is the client people use for
// both (it wraps `legendary` for Epic and `gogdl` for GOG and runs the games through Wine/Proton). Installed games
// are read from Heroic's own files, without sign-in, and launched through its `heroic://` protocol so Heroic applies
// the Wine prefix, the cloud saves and the game's settings.
//   Epic   <heroic>/legendaryConfig/legendary/installed.json        { [appName]: { title, install_path, executable, install_size, is_dlc } }
//          <heroic>/legendaryConfig/legendary/metadata/<app>.json   { metadata: { namespace, id } }   (for artwork)
//   GOG    <heroic>/gog_store/installed.json                        { installed: [{ appName, install_path, is_dlc, install_size }] }
//          <heroic>/store_cache/gog_library.json                    { games: [{ app_name, title }] }  (titles)
// <heroic> is ~/.config/heroic, or ~/.var/app/com.heroicgameslauncher.hgl/config/heroic for the Flatpak.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    ClientInfo, LaunchSpec, Platform, ScannedGame, SourceId, StoreSourceId, TrackingSpec,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::types::{GameProvider, ScanContext};
use crate::util::fs::{is_directory, is_file, read_json};
use crate::util::google_drive::encode_uri_component;
use crate::util::paths::lexical_normalize;
use crate::util::text::js_trim;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeroicRunner {
    #[serde(rename = "legendary")]
    Legendary,
    #[serde(rename = "gog")]
    Gog,
}

impl HeroicRunner {
    pub fn as_str(&self) -> &'static str {
        match self {
            HeroicRunner::Legendary => "legendary",
            HeroicRunner::Gog => "gog",
        }
    }
}

impl fmt::Display for HeroicRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HeroicRunner {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "legendary" => Ok(HeroicRunner::Legendary),
            "gog" => Ok(HeroicRunner::Gog),
            other => Err(anyhow::anyhow!("unknown Heroic runner: {other}")),
        }
    }
}

/// `os.homedir()`.
fn homedir() -> PathBuf {
    crate::util::paths::home_dir()
}

/// `home`: the user's home folder when `None`.
pub fn heroic_config_candidates(home: Option<&Path>) -> Vec<PathBuf> {
    let home = home.map(Path::to_path_buf).unwrap_or_else(homedir);
    let xdg = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty());
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(xdg) = xdg {
        candidates.push(PathBuf::from(xdg).join("heroic"));
    }
    candidates.push(home.join(".config").join("heroic"));
    candidates.push(
        home.join(".var")
            .join("app")
            .join("com.heroicgameslauncher.hgl")
            .join("config")
            .join("heroic"),
    );
    candidates
}

/// Every Heroic config folder that exists (a native install and a Flatpak can live side by side).
pub async fn find_heroic_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in heroic_config_candidates(home) {
        if !found.contains(&dir) && is_directory(&dir).await {
            found.push(dir);
        }
    }
    found
}

pub fn heroic_launch_uri(runner: HeroicRunner, app_name: &str) -> String {
    format!(
        "heroic://launch?appName={}&runner={runner}",
        encode_uri_component(app_name)
    )
}

static SIZE_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    // The letters' two cases are spelled out: `(?i)` would also take the Kelvin sign for a K, which JS does not.
    Regex::new(
        r"^[\s\x{FEFF}]*([0-9]+(?:[.,][0-9]+)?)[\s\x{FEFF}]*([KMGTkmgt]?)[iI]?[bB]?[\s\x{FEFF}]*$",
    )
    .expect("a valid pattern")
});

/// JS `Math.round`: halves go up.
fn js_round(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

/// Heroic's GOG sizes are text ("1.21 GiB"); legendary's are bytes. 0 when unknown.
pub fn parse_heroic_size(value: &Value) -> i64 {
    if let Some(number) = value.as_f64() {
        return if number.is_finite() && number > 0.0 {
            js_round(number)
        } else {
            0
        };
    }
    let Some(text) = value.as_str() else {
        return 0;
    };
    let Some(m) = SIZE_TEXT.captures(text) else {
        return 0;
    };
    let scale: f64 = match m[2].to_uppercase().as_str() {
        "K" => 1024.0,
        "M" => 1024.0 * 1024.0,
        "G" => 1024.0 * 1024.0 * 1024.0,
        "T" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    let number: f64 = m[1].replacen(',', ".", 1).parse().unwrap_or(f64::NAN);
    if number.is_nan() {
        return 0;
    }
    js_round(number * scale)
}

/// Where JS lists an object's key: whole-number keys first, ascending, then the rest as written.
fn js_key_rank(key: &str) -> (bool, u32) {
    let canonical = key == "0"
        || (!key.starts_with('0') && !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()));
    match key.parse::<u32>() {
        Ok(n) if canonical && n != u32::MAX => (false, n),
        _ => (true, 0),
    }
}

/// A trimmed string, or `""` for anything that is not one.
fn text(v: Option<&Value>) -> String {
    match v.and_then(Value::as_str) {
        Some(s) => js_trim(s).to_string(),
        None => String::new(),
    }
}

/// Node's `path.isAbsolute`.
fn is_absolute(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    cfg!(windows) && (path.starts_with('\\') || Path::new(path).is_absolute())
}

fn path_string(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// Node's `path.basename`.
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn platform_id(store: StoreSourceId) -> String {
    STORE_PLATFORMS
        .get(&store)
        .map(|platform| platform.id.clone())
        .unwrap_or_else(|| store.as_str().to_string())
}

pub async fn scan_heroic_epic(heroic_dir: impl AsRef<Path>) -> Vec<ScannedGame> {
    let legendary = heroic_dir
        .as_ref()
        .join("legendaryConfig")
        .join("legendary");
    let installed: Option<Value> = read_json(legendary.join("installed.json")).await;
    // TS: `typeof installed !== 'object'` (an array went on; its indexes are the keys).
    let entries: Vec<(String, Value)> = match installed {
        Some(Value::Object(map)) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            // The order of `Object.entries` (the sort is stable).
            entries.sort_by_key(|(key, _)| js_key_rank(key));
            entries
        }
        Some(Value::Array(items)) => items
            .into_iter()
            .enumerate()
            .map(|(index, item)| (index.to_string(), item))
            .collect(),
        _ => return Vec::new(),
    };
    let mut games: Vec<ScannedGame> = Vec::new();
    for (key, entry) in entries {
        if !(entry.is_object() || entry.is_array()) || entry.get("is_dlc") == Some(&json!(true)) {
            continue;
        }
        let app_name = {
            let name = text(entry.get("app_name"));
            if name.is_empty() {
                key
            } else {
                name
            }
        };
        let install_dir = text(entry.get("install_path"));
        if app_name.is_empty() || install_dir.is_empty() || !is_directory(&install_dir).await {
            continue;
        }
        let mut extra: IndexMap<String, Value> = IndexMap::new();
        extra.insert("epicAppName".to_string(), json!(app_name));
        extra.insert(
            "epicInstallSize".to_string(),
            json!(parse_heroic_size(
                entry.get("install_size").unwrap_or(&Value::Null)
            )),
        );
        extra.insert("heroicRunner".to_string(), json!("legendary"));
        // Put together as text: `Path::join` would leave the folder for an app name that starts with a separator.
        let meta: Option<Value> =
            read_json(legendary.join(format!("metadata/{app_name}.json"))).await;
        let metadata = meta.as_ref().and_then(|meta| meta.get("metadata"));
        let namespace = text(metadata.and_then(|m| m.get("namespace")));
        if !namespace.is_empty() {
            extra.insert("epicNamespace".to_string(), json!(namespace));
        }
        let catalog_item_id = text(metadata.and_then(|m| m.get("id")));
        if !catalog_item_id.is_empty() {
            extra.insert("epicCatalogItemId".to_string(), json!(catalog_item_id));
        }
        let executable = text(entry.get("executable"));
        let exe_path: Option<String> = if executable.is_empty() {
            None
        } else if is_absolute(&executable) {
            Some(executable)
        } else {
            // `path.join`: put together, then normalized.
            Some(path_string(lexical_normalize(
                Path::new(&install_dir).join(&executable),
            )))
        };
        let exe_path = match exe_path {
            Some(path) if is_file(&path).await => Some(path),
            _ => None,
        };
        let title = {
            let title = text(entry.get("title"));
            if title.is_empty() {
                basename(&install_dir)
            } else {
                title
            }
        };
        games.push(ScannedGame {
            source: SourceId::Epic,
            external_id: app_name.clone(),
            platform_id: platform_id(StoreSourceId::Epic),
            title,
            install_dir: Some(install_dir.clone()),
            exe_path,
            rom_path: None,
            launch: LaunchSpec::Uri {
                uri: heroic_launch_uri(HeroicRunner::Legendary, &app_name),
            },
            tracking: TrackingSpec::InstallDir { install_dir },
            launch_options: None,
            launch_name: None,
            store_playtime_minutes: None,
            last_played: None,
            local_media: None,
            metadata: None,
            extra: Some(extra),
        });
    }
    games
}

pub async fn scan_heroic_gog(heroic_dir: impl AsRef<Path>) -> Vec<ScannedGame> {
    let heroic_dir = heroic_dir.as_ref();
    let file: Option<Value> = read_json(heroic_dir.join("gog_store").join("installed.json")).await;
    let installed: Vec<Value> = file
        .as_ref()
        .and_then(|file| file.get("installed"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if installed.is_empty() {
        return Vec::new();
    }
    let mut titles: HashMap<String, String> = HashMap::new();
    let library: Option<Value> =
        read_json(heroic_dir.join("store_cache").join("gog_library.json")).await;
    let listed = library
        .as_ref()
        .and_then(|library| library.get("games"))
        .and_then(Value::as_array);
    for g in listed.into_iter().flatten() {
        let (app_name, title) = (text(g.get("app_name")), text(g.get("title")));
        if !app_name.is_empty() && !title.is_empty() {
            titles.insert(app_name, title);
        }
    }
    let mut games: Vec<ScannedGame> = Vec::new();
    for entry in &installed {
        if !(entry.is_object() || entry.is_array()) || entry.get("is_dlc") == Some(&json!(true)) {
            continue;
        }
        let id = text(entry.get("appName"));
        let install_dir = text(entry.get("install_path"));
        if id.is_empty() || install_dir.is_empty() || !is_directory(&install_dir).await {
            continue;
        }
        let mut extra: IndexMap<String, Value> = IndexMap::new();
        extra.insert("gogProductId".to_string(), json!(id));
        extra.insert(
            "gogInstallSize".to_string(),
            json!(parse_heroic_size(
                entry.get("install_size").unwrap_or(&Value::Null)
            )),
        );
        extra.insert("heroicRunner".to_string(), json!("gog"));
        games.push(ScannedGame {
            source: SourceId::Gog,
            external_id: id.clone(),
            platform_id: platform_id(StoreSourceId::Gog),
            title: titles
                .get(&id)
                .cloned()
                .unwrap_or_else(|| basename(&install_dir)),
            install_dir: Some(install_dir.clone()),
            exe_path: None,
            rom_path: None,
            launch: LaunchSpec::Uri {
                uri: heroic_launch_uri(HeroicRunner::Gog, &id),
            },
            tracking: TrackingSpec::InstallDir { install_dir },
            launch_options: None,
            launch_name: None,
            store_playtime_minutes: None,
            last_played: None,
            local_media: None,
            metadata: None,
            extra: Some(extra),
        });
    }
    games
}

/// Reads one Heroic config folder's installed games of a store.
type HeroicScan = Arc<dyn Fn(PathBuf) -> BoxFuture<'static, Vec<ScannedGame>> + Send + Sync>;

/// A store's source on Linux, read from Heroic Games Launcher.
pub struct HeroicProvider {
    id: StoreSourceId,
    scan: HeroicScan,
}

#[async_trait]
impl GameProvider for HeroicProvider {
    fn id(&self) -> SourceId {
        self.id.into()
    }

    fn name(&self) -> String {
        STORE_PLATFORMS
            .get(&self.id)
            .map(|platform| platform.name.clone())
            .unwrap_or_else(|| self.id.as_str().to_string())
    }

    fn platforms(&self) -> Vec<Platform> {
        STORE_PLATFORMS.get(&self.id).cloned().into_iter().collect()
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(match find_heroic_dirs(None).await.into_iter().next() {
            Some(dir) => ClientInfo {
                installed: true,
                path: Some(path_string(dir)),
                version: None,
            },
            None => ClientInfo {
                installed: false,
                path: None,
                version: None,
            },
        })
    }

    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut games: Vec<ScannedGame> = Vec::new();
        for dir in find_heroic_dirs(None).await {
            for game in (self.scan)(dir).await {
                if !seen.insert(game.external_id.clone()) {
                    continue;
                }
                games.push(game);
            }
        }
        ctx.log.info(format!(
            "{} (Heroic): {} installed games",
            self.id.as_str(),
            games.len()
        ));
        (ctx.progress)(games.len(), None);
        Ok(games)
    }
}

fn create_heroic_provider(id: StoreSourceId, scan: HeroicScan) -> HeroicProvider {
    HeroicProvider { id, scan }
}

/// Linux: the Epic Games source, read from Heroic Games Launcher.
pub static HEROIC_EPIC_PROVIDER: LazyLock<Arc<HeroicProvider>> = LazyLock::new(|| {
    Arc::new(create_heroic_provider(
        StoreSourceId::Epic,
        Arc::new(|dir: PathBuf| async move { scan_heroic_epic(dir).await }.boxed()),
    ))
});

/// Linux: the GOG source, read from Heroic Games Launcher.
pub static HEROIC_GOG_PROVIDER: LazyLock<Arc<HeroicProvider>> = LazyLock::new(|| {
    Arc::new(create_heroic_provider(
        StoreSourceId::Gog,
        Arc::new(|dir: PathBuf| async move { scan_heroic_gog(dir).await }.boxed()),
    ))
});

/// [`HEROIC_EPIC_PROVIDER`] as the registry keeps its providers.
pub fn heroic_epic_provider() -> Arc<dyn GameProvider> {
    HEROIC_EPIC_PROVIDER.clone()
}

/// [`HEROIC_GOG_PROVIDER`] as the registry keeps its providers.
pub fn heroic_gog_provider() -> Arc<dyn GameProvider> {
    HEROIC_GOG_PROVIDER.clone()
}
