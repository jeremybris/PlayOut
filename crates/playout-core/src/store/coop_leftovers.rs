//! Nucleus Co-op's leftovers go to the Recycle Bin once (port of `src/main/store/coop-leftovers.ts`).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

use chrono::{SecondsFormat, Utc};
use regex::Regex;
use serde_json::json;

/// Nucleus Co-op support was removed (PeerParty replaces it). What it left on disk goes to the Recycle Bin once, on
/// the first start after the update:
/// - `<userData>\coop`: the downloaded handler pack (handler-*.nc archives, handlers-index.json, handlers.json) and
///   the engine folder (helper copy, Nucleus tools, instance folders, logs), often more than a gigabyte.
/// - `<drive>:\PlayOut Co-Op` on other drives: the instance folders of games installed off the user-data drive.
///   Only a folder that still has the layout PlayOut's Co-Op helper made there (`<handler GUID>\Instance<N>`
///   folders and nothing else) is moved; anything else in it means it is not (only) PlayOut's, and it stays.
///
/// The done flag `<userData>\coop-removed.json` is written once nothing is left to move; a move that fails (a file
/// in use) is tried again on the next start.
pub const COOP_LEFTOVERS_FLAG: &str = "coop-removed.json";
pub const COOP_INSTANCE_ROOT: &str = "PlayOut Co-Op";

static INSTANCE_FOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)^Instance[0-9]+$").expect("valid regex"));

/// Electron's shell.trashItem: moves a file or folder to the Recycle Bin (fails when it cannot).
pub type TrashItem =
    Arc<dyn Fn(PathBuf) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync>;

/// Where the cleanup reports what it did (`deps.log` in TS: `info` and `warn`).
#[derive(Clone)]
pub struct CoopLeftoversLog {
    pub info: Arc<dyn Fn(&str) + Send + Sync>,
    pub warn: Arc<dyn Fn(&str) + Send + Sync>,
}

impl Default for CoopLeftoversLog {
    /// The regular log.
    fn default() -> Self {
        CoopLeftoversLog {
            info: Arc::new(|text| tracing::info!("{text}")),
            warn: Arc::new(|text| tracing::warn!("{text}")),
        }
    }
}

#[derive(Clone)]
pub struct CoopLeftoversDeps {
    pub user_data: PathBuf,
    /// Electron's shell.trashItem: moves a file or folder to the Recycle Bin (fails when it cannot).
    pub trash_item: TrashItem,
    /// Drive roots to look for `PlayOut Co-Op` on (`D:\`); none outside Windows.
    pub drive_roots: Vec<PathBuf>,
    pub log: CoopLeftoversLog,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoopLeftoversResult {
    /// The folders moved to the Recycle Bin.
    pub trashed: Vec<PathBuf>,
    /// Folders that could not be moved (tried again on the next start).
    pub failed: Vec<PathBuf>,
    /// `PlayOut Co-Op` folders left alone because they hold something PlayOut did not put there.
    pub kept: Vec<PathBuf>,
    /// The flag already said the cleanup was done: nothing was looked at.
    pub already_done: bool,
}

async fn is_real_dir(path: &Path) -> bool {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => meta.is_dir() && !meta.file_type().is_symlink(),
        Err(_) => false,
    }
}

/// The entries of a folder as (name, is a real folder), or None when it cannot be listed.
async fn list_dir(dir: &Path) -> Option<Vec<(String, bool)>> {
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    let mut out = Vec::new();
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                // The entry's own type (a Dirent): a link is not a folder.
                let real_dir = match entry.file_type().await {
                    Ok(file_type) => file_type.is_dir() && !file_type.is_symlink(),
                    Err(_) => false,
                };
                out.push((entry.file_name().to_string_lossy().into_owned(), real_dir));
            }
            Ok(None) => break,
            Err(_) => return None,
        }
    }
    Some(out)
}

/// A `PlayOut Co-Op` folder holds only `<GUID>\Instance<N>` folders (none counts: an emptied one).
pub async fn is_play_out_coop_instance_root(root: &Path) -> bool {
    if !is_real_dir(root).await {
        return false;
    }
    let Some(games) = list_dir(root).await else {
        return false;
    };
    for (game, real_dir) in games {
        if !real_dir {
            return false;
        }
        let Some(instances) = list_dir(&root.join(&game)).await else {
            return false;
        };
        for (instance, real_dir) in instances {
            if !real_dir || !INSTANCE_FOLDER.is_match(&instance) {
                return false;
            }
        }
    }
    true
}

/// The drive roots C:\ to Z:\ that exist (Windows only; empty elsewhere). `platform` is Node's `process.platform`
/// name ('win32', 'linux', ...); None = the platform this runs on.
pub async fn windows_drive_roots(platform: Option<&str>) -> Vec<PathBuf> {
    let is_windows = match platform {
        Some(platform) => platform == "win32",
        None => cfg!(windows),
    };
    if !is_windows {
        return Vec::new();
    }
    let checks = "CDEFGHIJKLMNOPQRSTUVWXYZ".chars().map(|letter| async move {
        let root = PathBuf::from(format!("{letter}:\\"));
        tokio::fs::metadata(&root).await.ok().map(|_| root)
    });
    futures::future::join_all(checks)
        .await
        .into_iter()
        .flatten()
        .collect()
}

async fn move_to_bin(deps: &CoopLeftoversDeps, result: &mut CoopLeftoversResult, path: PathBuf) {
    match (deps.trash_item)(path.clone()).await {
        Ok(()) => {
            (deps.log.info)(&format!(
                "Nucleus Co-op removed: moved {} to the Recycle Bin",
                path.display()
            ));
            result.trashed.push(path);
        }
        Err(err) => {
            (deps.log.warn)(&format!(
                "Nucleus Co-op removed: could not move {} to the Recycle Bin {err:#}",
                path.display()
            ));
            result.failed.push(path);
        }
    }
}

pub async fn remove_coop_leftovers(deps: CoopLeftoversDeps) -> CoopLeftoversResult {
    let mut result = CoopLeftoversResult::default();
    let flag = deps.user_data.join(COOP_LEFTOVERS_FLAG);
    if tokio::fs::metadata(&flag).await.is_ok() {
        result.already_done = true;
        return result;
    }

    let coop_dir = deps.user_data.join("coop");
    if is_real_dir(&coop_dir).await {
        move_to_bin(&deps, &mut result, coop_dir).await;
    }

    for drive in &deps.drive_roots {
        let root = drive.join(COOP_INSTANCE_ROOT);
        if tokio::fs::symlink_metadata(&root).await.is_err() {
            continue;
        }
        if is_play_out_coop_instance_root(&root).await {
            move_to_bin(&deps, &mut result, root).await;
        } else {
            (deps.log.info)(&format!(
                "Nucleus Co-op removed: left {} alone (it holds files PlayOut did not put there)",
                root.display()
            ));
            result.kept.push(root);
        }
    }

    if result.failed.is_empty() {
        let as_text = |paths: &[PathBuf]| -> Vec<String> {
            paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect()
        };
        let done = json!({
            "doneAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            "trashed": as_text(&result.trashed),
            "kept": as_text(&result.kept),
        });
        if let Err(err) = tokio::fs::write(&flag, done.to_string()).await {
            (deps.log.warn)(&format!(
                "Nucleus Co-op removed: could not write the done flag {err}"
            ));
        }
    }
    result
}
