//! Xbox app install progress (grade: measured, approximate; docs/research/store-accounts.md §4.4): the game's
//! `<drive>:\XboxGames\<Title>\Content` folder appears when the download starts and grows until the package is
//! registered; the installed scan (Get-AppxPackage) confirms. The folder name is the display name with `:` turned
//! into `-`, so folders are matched on their letters and digits only.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use playout_shared::types::InstallState;
use tokio::sync::Mutex;

use super::probe_fs::{dir_size, DirSizeOptions};
use super::tracker::{InstallProbe, ProbeResult};
use crate::util::fs::{is_directory, list_dir};

/// `name.toLowerCase().replace(/[^a-z0-9]+/g, '')`.
pub fn folder_key(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

/// The XboxGames roots that exist on this machine (one per drive letter).
pub async fn find_xbox_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for letter in 'A'..='Z' {
        let root = PathBuf::from(format!("{letter}:\\XboxGames"));
        if is_directory(&root).await {
            roots.push(root);
        }
    }
    roots
}

pub fn progress_from_folder(bytes: i64, bytes_total: Option<i64>) -> ProbeResult {
    let mut result = ProbeResult {
        state: Some(InstallState::Downloading),
        bytes_done: Some(bytes),
        fingerprint: format!("bytes:{bytes}"),
        ..Default::default()
    };
    if let Some(bytes_total) = bytes_total.filter(|total| *total > 0) {
        result.bytes_total = Some(bytes_total);
        result.percent = Some(((bytes as f64 / bytes_total as f64) * 100.0).min(99.0));
    }
    result
}

/// TS `() => Promise<string[]>`.
pub type XboxRoots = Arc<dyn Fn() -> BoxFuture<'static, Vec<PathBuf>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct XboxProbeDeps {
    pub title: String,
    /// Catalog `MaxDownloadSizeInBytes` when known.
    pub bytes_total: Option<i64>,
    pub roots: Option<XboxRoots>,
}

#[derive(Default)]
struct XboxProbeState {
    known: Option<PathBuf>,
    seen: bool,
}

async fn find_folder(
    state: &mut XboxProbeState,
    roots: &XboxRoots,
    wanted: &str,
) -> Option<PathBuf> {
    if let Some(known) = state.known.clone() {
        if is_directory(&known).await {
            return Some(known);
        }
    }
    state.known = None;
    if wanted.is_empty() {
        return None;
    }
    for root in roots().await {
        for entry in list_dir(&root).await {
            if !entry.is_directory() || folder_key(&entry.name) != wanted {
                continue;
            }
            let content = root.join(&entry.name).join("Content");
            if is_directory(&content).await {
                state.known = Some(content.clone());
                return Some(content);
            }
        }
    }
    None
}

pub fn create_xbox_probe(deps: XboxProbeDeps) -> InstallProbe {
    let roots: XboxRoots = deps
        .roots
        .unwrap_or_else(|| Arc::new(|| find_xbox_roots().boxed()));
    let wanted: Arc<str> = Arc::from(folder_key(&deps.title).as_str());
    let bytes_total = deps.bytes_total;
    let state = Arc::new(Mutex::new(XboxProbeState::default()));
    Arc::new(move || {
        let roots = roots.clone();
        let wanted = wanted.clone();
        let state = state.clone();
        async move {
            let mut state = state.lock().await;
            let Some(folder) = find_folder(&mut state, &roots, &wanted).await else {
                return state.seen.then(|| ProbeResult {
                    cancelled: Some(true),
                    fingerprint: "gone".to_string(),
                    ..Default::default()
                });
            };
            state.seen = true;
            Some(progress_from_folder(
                dir_size(&folder, DirSizeOptions::default()).await,
                bytes_total,
            ))
        }
        .boxed()
    })
}
