//! What Compress games automatically (auto_compress.rs) asks of the rest of PlayOut before and while it compresses a
//! game: whether anything else is busy, whether the game's store is still writing it, and how its folder changes.
//! Built from injected parts so the wiring in main_process.rs can be tested.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use futures::FutureExt;
use playout_shared::types::{Game, SourceId};
use regex::Regex;

use super::anticheat::entry_is_link;
use super::auto_compress::FolderActivity;
use crate::i18n::t_main;
use crate::steam_dlc::acf::acf_shows_download;
use crate::util::fs::StatsExt;
use crate::util::paths::lexical_normalize;

/// `readFile(path)`: a file as text.
pub type ReadFileFn =
    Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>;

#[derive(Clone)]
pub struct AutoCompressCheckDeps {
    /// The game PlayOut runs now, if any (launcher.running()).
    pub running_game_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Game ids the install tracker watches or the install queue holds (installs.tracked_game_ids()).
    pub tracked_game_ids: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Game ids the install queue downloads now (its 'active' entries).
    pub downloading_game_ids: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// The Emulation folder moves (emulation_move.moving()).
    pub emulation_moving: Arc<dyn Fn() -> bool + Send + Sync>,
    /// An Upgrade menu action runs for any game (upgrades.any_busy()).
    pub upgrade_running: Arc<dyn Fn() -> bool + Send + Sync>,
    /// A Convert run (or Trim Games) is under way (convert.status().running).
    pub convert_running: Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
    /// The Steam app id of a Steam game, else None.
    pub steam_app_id: Arc<dyn Fn(&Game) -> Option<i64> + Send + Sync>,
    /// Default: the real file system.
    pub read_file: Option<ReadFileFn>,
}

/// The three questions, answered from [`AutoCompressCheckDeps`].
pub struct AutoCompressChecks {
    deps: AutoCompressCheckDeps,
    read_file: ReadFileFn,
}

/// The appmanifest of a Steam game's install folder: `<library>\steamapps\common\<game>` ->
/// `<library>\steamapps\appmanifest_<appid>.acf`.
pub fn steam_manifest_path(install_dir: impl AsRef<Path>, app_id: &str) -> PathBuf {
    // Node's dirname: a root is its own parent.
    let dirname = |path: &Path| path.parent().unwrap_or(path).to_path_buf();
    let steamapps = dirname(&dirname(install_dir.as_ref()));
    lexical_normalize(steamapps.join(format!("appmanifest_{app_id}.acf")))
}

/// StateFlags bits that leave a game alone: 4 fully installed, 2 an update waits (Steam may defer it for long).
const STEAM_IDLE_BITS: u32 = 2 | 4;

static STATE_FLAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i-u:"StateFlags")[\s\x{FEFF}]+"([0-9]+)""#).expect("static pattern")
});

/// Whether an appmanifest shows Steam busy with the game: downloading or updating it (acf_shows_download), an update
/// paused part way (its files half rewritten), validating, or any other state than installed (with an update maybe
/// waiting). A manifest without StateFlags tells nothing: not busy.
pub fn steam_manifest_busy(text: &str) -> bool {
    if acf_shows_download(text) {
        return true;
    }
    STATE_FLAGS
        .captures(text)
        .and_then(|flags| flags[1].parse::<f64>().ok())
        // JavaScript's bit operations see the low 32 bits.
        .is_some_and(|flags| ((flags % 4_294_967_296.0) as u32) & !STEAM_IDLE_BITS != 0)
}

pub fn create_auto_compress_checks(deps: AutoCompressCheckDeps) -> AutoCompressChecks {
    let read_file = deps.read_file.clone().unwrap_or_else(|| {
        Arc::new(|path: &Path| {
            let path = path.to_path_buf();
            async move {
                let bytes = tokio::fs::read(&path).await?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            }
            .boxed()
        })
    });
    AutoCompressChecks { deps, read_file }
}

fn wait_text(key: &str) -> Option<String> {
    Some(t_main(&format!("mainApp.autoCompressWait.{key}"), None))
}

impl AutoCompressChecks {
    fn game_running(&self) -> bool {
        (self.deps.running_game_id)().is_some_and(|id| !id.is_empty())
    }

    /// A Steam game whose appmanifest shows Steam busy with it (downloading, updating, paused part way,
    /// validating...).
    async fn steam_writing(&self, game: &Game) -> bool {
        if game.source != SourceId::Steam {
            return false;
        }
        let Some(install_dir) = game.install_dir.as_deref().filter(|dir| !dir.is_empty()) else {
            return false;
        };
        let Some(app_id) = (self.deps.steam_app_id)(game).filter(|id| *id != 0) else {
            return false;
        };
        let manifest = steam_manifest_path(install_dir, &app_id.to_string());
        match (self.read_file)(&manifest).await {
            Ok(text) => steam_manifest_busy(&text),
            Err(_) => false,
        }
    }

    /// Why no game can be compressed now (the same for every game), else None.
    pub async fn busy_reason(&self) -> Option<String> {
        if self.game_running() {
            return wait_text("gameRunning");
        }
        if (self.deps.emulation_moving)() {
            return wait_text("emulationMoving");
        }
        if (self.deps.upgrade_running)() {
            return wait_text("upgradeRunning");
        }
        if (self.deps.convert_running)().await {
            return wait_text("convertRunning");
        }
        None
    }

    /// Why this game cannot be compressed yet (its install still tracked or downloading, Steam writing it), else
    /// None.
    pub async fn game_wait_reason(&self, game: &Game) -> Option<String> {
        if (self.deps.tracked_game_ids)().contains(&game.id) {
            return wait_text("installTracked");
        }
        if (self.deps.downloading_game_ids)().contains(&game.id) {
            return wait_text("downloading");
        }
        if self.steam_writing(game).await {
            return wait_text("steamWriting");
        }
        None
    }

    /// While the game is compressed: why to stop and try again later (a game started, Steam writes into it), else
    /// None.
    pub async fn stop_reason(&self, game: &Game) -> Option<String> {
        if self.game_running() {
            return wait_text("gameRunning");
        }
        if self.steam_writing(game).await {
            return wait_text("steamWriting");
        }
        None
    }
}

/// How many files the folder holds, their bytes and the newest change among them (a store still writing the game
/// changes these); None when the folder cannot be read. Reparse points (junctions, links) are not followed.
pub async fn folder_activity(dir: &Path) -> Option<FolderActivity> {
    let dir = dir.to_path_buf();
    // One blocking task for the whole walk: a game folder can hold a hundred thousand files.
    crate::main_process::spawn_blocking(move || {
        let mut result = FolderActivity::default();
        let mut folders = add_files(&dir, &mut result).ok()?;
        while let Some(folder) = folders.pop() {
            // A subfolder that cannot be read is passed over.
            if let Ok(more) = add_files(&folder, &mut result) {
                folders.extend(more);
            }
        }
        Some(result)
    })
    .await
    .ok()
    .flatten()
}

/// Adds the files of one folder to `result` and gives its subfolders; an error (and nothing added) when it cannot be
/// listed.
fn add_files(folder: &Path, result: &mut FolderActivity) -> io::Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(folder)?.collect::<io::Result<Vec<_>>>()?;
    let mut folders = Vec::new();
    for entry in entries {
        // An entry gone (or locked away) since the listing is passed over, as one whose stat fails.
        let (Ok(false), Ok(kind)) = (entry_is_link(&entry), entry.file_type()) else {
            continue;
        };
        if kind.is_dir() {
            folders.push(entry.path());
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        // Asked of the file itself: on Windows the listing's size and time lag behind for a file still being
        // written.
        let Ok(stat) = std::fs::metadata(entry.path()) else {
            continue;
        };
        result.files += 1;
        result.bytes += stat.len() as i64;
        result.newest = result.newest.max(stat.mtime_ms());
    }
    Ok(folders)
}

/// When the folder was made (ms since 1970), None when unknown.
pub async fn folder_created_at(dir: &Path) -> Option<i64> {
    let created = tokio::fs::metadata(dir).await.ok()?.created().ok()?;
    let ms = created
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    (ms > 0).then_some(ms)
}
