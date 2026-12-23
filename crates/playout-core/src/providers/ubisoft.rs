//! Ubisoft Connect provider (port of `src/main/providers/ubisoft.ts`): the client and its installed games, both read
//! from the registry.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::platforms::STORE_PLATFORMS;
use playout_shared::types::{
    ClientInfo, LaunchSpec, MediaKind, Platform, ScannedGame, SourceId, StoreSourceId, TrackingSpec,
};
use regex::Regex;
use serde_json::Value;

use super::types::{GameProvider, ScanContext};
use crate::system::registry::{
    read_registry_key, ReadRegistryKeyOptions, RegistryHive, RegistryKey, RegistryView,
};
use crate::util::fs::{is_directory, is_file};
use crate::util::paths::{lexical_normalize, normalize_path};
use crate::util::text::{display_icon_path, js_trim, remove_trademarks};

// PORT-NOTE: the TS module had a logger ('providers:ubisoft') used only when detectClient threw; nothing in the
// Rust detection can fail, so there is no such line and no logger.

const LAUNCHER_KEY: &str = "SOFTWARE\\Ubisoft\\Launcher";
const INSTALLS_KEY: &str = "SOFTWARE\\Ubisoft\\Launcher\\Installs";
const UNINSTALL_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall";
const CLIENT_EXES: &[&str] = &["UbisoftConnect.exe", "upc.exe", "Uplay.exe"];

/// A value of the key as text: '' when it is missing or null, a list joined with spaces, else `String(value)`.
fn str(key: &RegistryKey, name: &str) -> String {
    key.values
        .get(name)
        .and_then(|value| value.to_text(" "))
        .unwrap_or_default()
}

fn clean_dir(path: &str) -> String {
    path.replace('/', "\\").trim_end_matches('\\').to_string()
}

// ---------------------------------------------------------------------------
// Client: HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher InstallDir
// ---------------------------------------------------------------------------

pub fn client_dir_from_key(key: Option<&RegistryKey>) -> Option<String> {
    let key = key?;
    let dir = str(key, "InstallDir");
    let dir = js_trim(&dir);
    (!dir.is_empty()).then(|| clean_dir(dir))
}

async fn find_client_exe() -> Option<String> {
    for view in [RegistryView::X86, RegistryView::Default] {
        let key = read_registry_key(
            RegistryHive::Hklm,
            LAUNCHER_KEY,
            ReadRegistryKeyOptions {
                view: Some(view),
                depth: Some(0),
                ..Default::default()
            },
        )
        .await;
        // An InstallDir of separators only cleans to '', which the TS passed over too.
        let Some(dir) = client_dir_from_key(key.as_ref()).filter(|dir| !dir.is_empty()) else {
            continue;
        };
        for exe in CLIENT_EXES {
            // Joined as text: `Path::join` on the "D:" clean_dir makes of a drive root gives the drive-relative "D:x".
            let candidate = lexical_normalize(format!("{dir}\\{exe}"));
            if is_file(&candidate).await {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Installed games: HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs\<id> InstallDir
// Titles: Uninstall\Uplay Install <id> DisplayName, else the folder name.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UbisoftInstall {
    pub id: String,
    pub install_dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UbisoftUninstallInfo {
    pub display_name: String,
    pub display_icon: String,
}

pub fn installs_from_key(key: Option<&RegistryKey>) -> Vec<UbisoftInstall> {
    let Some(key) = key else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for sub in &key.subkeys {
        let id = js_trim(&sub.leaf);
        let dir = str(sub, "InstallDir");
        let dir = js_trim(&dir);
        if id.is_empty() || dir.is_empty() {
            continue;
        }
        out.push(UbisoftInstall {
            id: id.to_string(),
            install_dir: clean_dir(dir),
        });
    }
    out
}

/// `/^Uplay Install (\S+)$/i`, with JS's `\S` and its ASCII-only case folding.
static UPLAY_INSTALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?i-u:Uplay Install )",
        r"([^\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]+)$"
    ))
    .expect("static regex")
});

/// `Uplay Install <id>` Uninstall rows by product id.
pub fn uplay_uninstall_info(
    uninstall_key: Option<&RegistryKey>,
) -> IndexMap<String, UbisoftUninstallInfo> {
    let mut map = IndexMap::new();
    let Some(uninstall_key) = uninstall_key else {
        return map;
    };
    for sub in &uninstall_key.subkeys {
        let Some(found) = UPLAY_INSTALL.captures(&sub.leaf) else {
            continue;
        };
        map.insert(
            found[1].to_string(),
            UbisoftUninstallInfo {
                display_name: js_trim(&str(sub, "DisplayName")).to_string(),
                display_icon: display_icon_path(&str(sub, "DisplayIcon")),
            },
        );
    }
    map
}

/// Node's `win32.basename`: the last part of a Windows path (either separator, a drive in front dropped).
///
/// PORT-NOTE: TS used the platform's `basename`; these are registry paths of a Windows-only store, so the Windows
/// rules apply wherever this runs.
fn win_basename(path: &str) -> &str {
    let bytes = path.as_bytes();
    let rest = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        &path[2..]
    } else {
        path
    };
    let rest = rest.trim_end_matches(['\\', '/']);
    match rest.rfind(['\\', '/']) {
        Some(at) => &rest[at + 1..],
        None => rest,
    }
}

/// Node's `win32.extname`: from the last dot of the file name, '' when there is none or the name starts with it.
fn win_extname(path: &str) -> &str {
    let base = win_basename(path);
    match base.rfind('.') {
        Some(at) if at > 0 => &base[at..],
        _ => "",
    }
}

pub fn build_scanned_game(
    install: &UbisoftInstall,
    info: Option<&UbisoftUninstallInfo>,
    icon_path: Option<&str>,
) -> ScannedGame {
    let display_name = info
        .map(|info| info.display_name.as_str())
        .filter(|name| !name.is_empty());
    let title =
        remove_trademarks(display_name.unwrap_or_else(|| win_basename(&install.install_dir)));
    let mut extra: IndexMap<String, Value> = IndexMap::new();
    extra.insert("ubisoftId".to_string(), Value::from(install.id.clone()));
    let mut game = ScannedGame {
        source: SourceId::Ubisoft,
        external_id: install.id.clone(),
        platform_id: "ubisoft".to_string(),
        title,
        install_dir: Some(install.install_dir.clone()),
        exe_path: None,
        rom_path: None,
        launch: LaunchSpec::Uri {
            uri: format!("uplay://launch/{}/0", install.id),
        },
        tracking: TrackingSpec::InstallDir {
            install_dir: install.install_dir.clone(),
        },
        launch_options: None,
        launch_name: None,
        store_playtime_minutes: None,
        last_played: None,
        local_media: None,
        metadata: None,
        extra: Some(extra),
    };
    if let Some(icon_path) = icon_path.filter(|path| !path.is_empty()) {
        game.local_media = Some(IndexMap::from([(MediaKind::Icon, icon_path.to_string())]));
    }
    game
}

/// Merge the 32-bit and 64-bit Installs trees (32-bit first, like Playnite), one entry per id.
pub fn merge_installs(lists: &[Vec<UbisoftInstall>]) -> Vec<UbisoftInstall> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for list in lists {
        for install in list {
            if !seen.insert(install.id.as_str()) {
                continue;
            }
            out.push(install.clone());
        }
    }
    out
}

async fn installs_tree(view: RegistryView) -> Option<RegistryKey> {
    read_registry_key(
        RegistryHive::Hklm,
        INSTALLS_KEY,
        ReadRegistryKeyOptions {
            view: Some(view),
            depth: Some(1),
            ..Default::default()
        },
    )
    .await
}

// PORT-NOTE: the TS loop skipped a game whose handling threw ("ubisoft: skipping <id>"), and the provider answered
// no games when the whole scan threw ("ubisoft: scan failed"). Nothing in here can fail in Rust (the registry and
// file checks answer None / false), so both branches are gone.
async fn scan(ctx: &ScanContext) -> Vec<ScannedGame> {
    let (installs32, installs64, uninstall) = tokio::join!(
        installs_tree(RegistryView::X86),
        installs_tree(RegistryView::X64),
        read_registry_key(
            RegistryHive::Hklm,
            UNINSTALL_KEY,
            ReadRegistryKeyOptions {
                view: Some(RegistryView::X86),
                depth: Some(1),
                timeout_ms: Some(30_000),
                ..Default::default()
            },
        ),
    );
    let installs = merge_installs(&[
        installs_from_key(installs32.as_ref()),
        installs_from_key(installs64.as_ref()),
    ]);
    let info = uplay_uninstall_info(uninstall.as_ref());
    ctx.log.debug(format!(
        "ubisoft: {} Installs entries, {} Uplay Install uninstall rows",
        installs.len(),
        info.len()
    ));

    let mut games: Vec<ScannedGame> = Vec::new();
    let mut seen_dirs: HashSet<String> = HashSet::new();
    for install in &installs {
        if !is_directory(&install.install_dir).await {
            ctx.log.debug(format!(
                "ubisoft: {} install dir missing: {}",
                install.id, install.install_dir
            ));
            continue;
        }
        let dir_key = normalize_path(&install.install_dir);
        if !seen_dirs.insert(dir_key) {
            // Several ids can point at one folder (editions, DLC registrations); the first one is the game.
            ctx.log.debug(format!(
                "ubisoft: {} shares {} with an earlier id, skipped",
                install.id, install.install_dir
            ));
            continue;
        }
        let row = info.get(&install.id);
        let mut icon_path: Option<&str> = None;
        if let Some(row) = row.filter(|row| !row.display_icon.is_empty()) {
            let extension = win_extname(&row.display_icon).to_lowercase();
            if [".ico", ".png"].contains(&extension.as_str()) && is_file(&row.display_icon).await {
                icon_path = Some(&row.display_icon);
            }
        }
        let game = build_scanned_game(install, row, icon_path);
        let title = game.title.clone();
        games.push(game);
        ctx.progress(games.len(), Some(&title));
    }
    ctx.log.info(format!("ubisoft: {} game(s)", games.len()));
    games
}

/// The Ubisoft Connect provider (TS `ubisoftProvider`).
#[derive(Debug, Clone, Copy, Default)]
pub struct UbisoftProvider;

#[async_trait]
impl GameProvider for UbisoftProvider {
    fn id(&self) -> SourceId {
        SourceId::Ubisoft
    }

    fn name(&self) -> String {
        "Ubisoft Connect".to_string()
    }

    fn platforms(&self) -> Vec<Platform> {
        STORE_PLATFORMS
            .get(&StoreSourceId::Ubisoft)
            .cloned()
            .into_iter()
            .collect()
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(match find_client_exe().await {
            Some(exe) => ClientInfo {
                installed: true,
                path: Some(exe),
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
        Ok(scan(ctx).await)
    }
}

/// TS `ubisoftProvider`: the one Ubisoft Connect provider of the app.
pub fn ubisoft_provider() -> Arc<dyn GameProvider> {
    Arc::new(UbisoftProvider)
}
